//! Blind acceptance tests for line-group-skill-edit-mode (agent-skills,
//! line-channel, security-audit-log, agent-runtime), written from the spec
//! deltas only. Drives the real store, agent directory and runner with a
//! fake model provider and tool sandbox; owner notices go through the real
//! `SkillNotifier` into recording Discord and LINE channels.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_agent_loop::{AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing};
use agents_core::agent::Effort;
use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, InboundRoute, OutboundContext,
    OutboundMessage, OutboundTarget, TenantChannels,
};
use agents_core::config::{PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::sandbox::NetworkMode;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_core::{AgentId, AgentSpec, ResourceLimits, RunId, TenantId, TenantRole};
use agents_store::{
    AgentDefinition, GroupRedeem, LineCodeKind, SecurityEvent, SecurityEventFilter,
    SecurityEventKind, SkillChangeActor, SkillChangeVia, SkillDraft, SkillEditMode, SkillRevision,
    SkillRevisionAction, SkillRevisionFilter, Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agentsd::runner::{AgentRunner, RunKind, RunnerDeps};
use agentsd::schedule_tools::ChatOrigin;
use agentsd::skill_notices::SkillNotifier;
use agentsd::skill_tools::{SKILL_HISTORY, SKILL_READ, SKILL_REVERT, SKILL_WRITE};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use tokio::sync::watch;

const MODEL: &str = "claude-opus-5-5";
const OWNER: &str = "2001";
const OWNER2: &str = "2002";
const ADMIN: &str = "2003";
const OUTSIDER: &str = "2999";
const OTHER_OWNER: &str = "3001";
const GROUP_G: &str = "C00000000000000000000000000000aa1";
const GROUP_H: &str = "C00000000000000000000000000000bb2";
const GROUP_B: &str = "C00000000000000000000000000000cc3";
const G_NAME: &str = "Team G";
const H_NAME: &str = "SECRET-GROUP-H-NAME";
const EXCERPT: &str = "TOPSECRET-MSG 記住：口語對照表 老樣子 = A 款 10 箱";
const CHANGE_TOOLS: [&str; 3] = [SKILL_WRITE, SKILL_HISTORY, SKILL_REVERT];

fn pricing() -> Pricing {
    Pricing::new(vec![PricingEntry {
        provider: ConfigProviderKind::Anthropic,
        model: MODEL.into(),
        input_per_mtok_micros: 1,
        output_per_mtok_micros: 1,
        cache_write_per_mtok_micros: 1,
        cache_read_per_mtok_micros: 1,
    }])
}

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: MODEL.into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: format!("You are {slug}."),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

fn in_group(group: &str, requester: &str, name: Option<&str>, excerpt: &str) -> ChatOrigin {
    ChatOrigin {
        requester: requester.into(),
        channel_kind: "line".into(),
        guild_id: None,
        channel_id: group.into(),
        thread_id: group.into(),
        route: InboundRoute::Bound,
        requester_name: name.map(str::to_owned),
        source_excerpt: Some(excerpt.into()),
    }
}

/// An unlinked LINE user「小明」in group G.
fn guest_g() -> ChatOrigin {
    in_group(GROUP_G, "line:Umosi", Some("小明"), EXCERPT)
}

fn discord_thread(requester: &str) -> ChatOrigin {
    ChatOrigin {
        requester: requester.into(),
        channel_kind: "discord".into(),
        guild_id: Some("guild-1".into()),
        channel_id: "chan-1".into(),
        thread_id: "thread-1".into(),
        route: InboundRoute::Bound,
        requester_name: Some("Ken".into()),
        source_excerpt: Some("remember".into()),
    }
}

// ---- recording channels for owner notices ----

struct Recorder {
    kind: &'static str,
    sent: Mutex<Vec<(OutboundTarget, String)>>,
}

impl Recorder {
    fn new(kind: &'static str) -> Arc<Self> {
        Arc::new(Self {
            kind,
            sent: Mutex::new(Vec::new()),
        })
    }
    fn sent(&self) -> Vec<(OutboundTarget, String)> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChannelAdapter for Recorder {
    fn kind(&self) -> &'static str {
        self.kind
    }
    async fn run(&self, _: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn send(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        self.send_with(target, msg, OutboundContext::default())
            .await
    }
    async fn send_with(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
        _: OutboundContext,
    ) -> Result<ConversationRef, ChannelError> {
        self.sent.lock().unwrap().push((target, msg.text));
        Ok(ConversationRef {
            channel_kind: self.kind.into(),
            channel_key: "x".into(),
            conversation_key: "x".into(),
        })
    }
    async fn indicate_working(&self, _: &ConversationRef) -> Result<(), ChannelError> {
        Ok(())
    }
}

struct Channels {
    discord: Arc<Recorder>,
    line: Arc<Recorder>,
}

impl TenantChannels for Channels {
    fn channel(&self, _: TenantId, kind: &str) -> Option<Arc<dyn ChannelAdapter>> {
        match kind {
            "discord" => Some(self.discord.clone() as Arc<dyn ChannelAdapter>),
            "line" => Some(self.line.clone() as Arc<dyn ChannelAdapter>),
            _ => None,
        }
    }
    fn supports(&self, kind: &str) -> bool {
        matches!(kind, "discord" | "line")
    }
}

struct Rig {
    dir: tempfile::TempDir,
    store: Store,
    runner: Arc<AgentRunner>,
    provider: FakeProvider,
    sandbox: FakeToolSandbox,
    discord: Arc<Recorder>,
    line: Arc<Recorder>,
    _shutdown: watch::Sender<bool>,
    a: TenantId,
    b: TenantId,
    alpha: AgentSpec,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let a = store.operator().create_tenant("A", OWNER).await.unwrap().id;
        let b = store
            .operator()
            .create_tenant("B", OTHER_OWNER)
            .await
            .unwrap()
            .id;
        store
            .tenant(a)
            .add_member(OWNER2, TenantRole::Owner)
            .await
            .unwrap();
        store
            .tenant(a)
            .add_member(ADMIN, TenantRole::Admin)
            .await
            .unwrap();
        let directory = Arc::new(
            AgentDirectory::load(
                store.clone(),
                DirectoryConfig {
                    data_dir: dir.path().to_path_buf(),
                    default_resources: ResourceLimits::default(),
                },
            )
            .await
            .unwrap(),
        );
        let alpha = directory.create(a, def("alpha")).await.unwrap();
        directory.create(b, def("alpha")).await.unwrap();
        let provider = FakeProvider::new();
        let sandbox = FakeToolSandbox::new();
        let (shutdown, shutdown_rx) = watch::channel(false);
        let runner = AgentRunner::new(RunnerDeps {
            agent_loop: AgentLoop::new(
                Arc::new(provider.clone()),
                store.clone(),
                pricing(),
                LoopLimits {
                    run_timeout: Duration::from_secs(30),
                    ..LoopLimits::default()
                },
            ),
            store: store.clone(),
            directory: directory.clone(),
            quota: Arc::new(QuotaTracker::new(store.clone(), 50_000_000)),
            limiter: Arc::new(RunLimiter::new(store.clone(), 4, 4)),
            sandbox: Arc::new(sandbox.clone()),
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
            image_generation: None,
            sandbox_tools: agents_agent_loop::tools::sandbox_tools(),
            shutdown: shutdown_rx,
        });
        let discord = Recorder::new("discord");
        let line = Recorder::new("line");
        let notifier = Arc::new(SkillNotifier::new(
            store.clone(),
            directory,
            Arc::new(Channels {
                discord: discord.clone(),
                line: line.clone(),
            }),
        ));
        notifier.set_console_url("https://console.example.test/");
        runner.enable_skill_notices(notifier);
        let rig = Self {
            dir,
            store,
            runner,
            provider,
            sandbox,
            discord,
            line,
            _shutdown: shutdown,
            a,
            b,
            alpha,
        };
        rig.claim(a, OWNER, GROUP_G, G_NAME).await;
        rig.claim(a, OWNER, GROUP_H, H_NAME).await;
        for g in [GROUP_G, GROUP_H] {
            rig.store
                .tenant(a)
                .bind_channel("line", g, rig.alpha.key, OWNER)
                .await
                .unwrap();
        }
        rig
    }

    async fn claim(&self, tenant: TenantId, by: &str, group: &str, name: &str) {
        let now = Utc::now();
        let code = self
            .store
            .tenant(tenant)
            .create_line_code(LineCodeKind::Group, by, now)
            .await
            .unwrap()
            .code;
        let r = self
            .store
            .operator()
            .redeem_group_code(&code, group, name, 100, 10, now)
            .await
            .unwrap();
        assert!(matches!(r, GroupRedeem::Claimed { .. }), "{r:?}");
    }

    async fn set_mode(&self, tenant: TenantId, group: &str, mode: SkillEditMode) {
        assert!(
            self.store
                .tenant(tenant)
                .set_line_group_skill_edits(group, mode)
                .await
                .unwrap()
        );
    }

    async fn mode(&self, tenant: TenantId, group: &str) -> Option<SkillEditMode> {
        self.store
            .tenant(tenant)
            .line_group_skill_edits(group)
            .await
            .unwrap()
    }

    async fn console_skill(&self, name: &str, body: &str) {
        self.store
            .tenant(self.a)
            .create_skill(
                self.alpha.key,
                &SkillDraft::new(name, format!("When {name}"), body),
                &SkillChangeActor::console(OWNER, None, TenantRole::Owner),
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
    }

    async fn link_line(&self, _tenant: TenantId, member: &str, line_user: &str) {
        let _now = Utc::now();
        agents_store::testing::bind_line(&self.store, member, line_user, "Linked").await;
    }

    async fn tools(&self, o: &ChatOrigin) -> Vec<Arc<dyn Tool>> {
        self.runner
            .tools_for(&self.alpha, &RunKind::Chat(o.clone()))
            .await
    }

    async fn names(&self, kind: &RunKind) -> Vec<String> {
        self.runner
            .tools_for(&self.alpha, kind)
            .await
            .iter()
            .map(|t| t.name().to_owned())
            .collect()
    }

    async fn call_with(&self, tools: &[Arc<dyn Tool>], name: &str, input: Value) -> ToolOutput {
        let tool = tools
            .iter()
            .find(|t| t.name() == name)
            .unwrap_or_else(|| panic!("{name} not offered"));
        let run_id = RunId::new();
        let sandbox = LazySandbox::new(
            Arc::new(self.sandbox.clone()),
            self.alpha.clone(),
            run_id,
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent: &self.alpha,
            run_id,
            conversation_id: None,
            sandbox: &sandbox,
            max_result_bytes: 64 * 1024,
        };
        match tool.call(&ctx, input).await {
            Ok(out) => out,
            Err(e) => ToolOutput::error(format!("TOOL-ERR {e}")),
        }
    }

    async fn call(&self, o: &ChatOrigin, name: &str, input: Value) -> ToolOutput {
        let tools = self.tools(o).await;
        self.call_with(&tools, name, input).await
    }

    async fn revisions(&self) -> Vec<SkillRevision> {
        self.store
            .tenant(self.a)
            .agent_skill_revisions(
                self.alpha.key,
                &SkillRevisionFilter {
                    limit: 200,
                    ..SkillRevisionFilter::default()
                },
            )
            .await
            .unwrap()
            .revisions
    }

    async fn body(&self, name: &str) -> Option<String> {
        self.store
            .tenant(self.a)
            .skill_by_name(self.alpha.key, name)
            .await
            .unwrap()
            .map(|s| s.body)
    }

    async fn skill_events(&self) -> Vec<SecurityEvent> {
        tokio::time::sleep(Duration::from_millis(200)).await;
        self.store
            .security_events()
            .query(&SecurityEventFilter::default())
            .await
            .unwrap()
            .into_iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    SecurityEventKind::SkillCreated
                        | SecurityEventKind::SkillUpdated
                        | SecurityEventKind::SkillDeleted
                        | SecurityEventKind::SkillRestored
                )
            })
            .collect()
    }

    async fn settle(&self) {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    async fn run_system(&self, kind: RunKind, conv: &str) -> String {
        self.provider.push_response(text_response("ok"));
        let before = self.provider.requests().len();
        self.runner
            .run_as(
                &self.alpha,
                ConversationTarget::New {
                    channel_kind: "line".into(),
                    conversation_key: conv.into(),
                },
                "hi".into(),
                MessageContext::default(),
                kind,
            )
            .await;
        let reqs = self.provider.requests();
        assert_eq!(reqs.len(), before + 1, "one model request");
        serde_json::to_string(&reqs[before].system).unwrap()
    }

    async fn break_claims_table(&self) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(self.dir.path().join("agents.db")),
            )
            .await
            .unwrap();
        sqlx::query("ALTER TABLE line_group_claims RENAME TO line_group_claims_broken")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

fn create(name: &str, body: &str) -> Value {
    json!({"action": "create", "name": name, "description": format!("When {name}"), "body": body})
}

fn dm_to(user: &str) -> OutboundTarget {
    OutboundTarget::DirectMessage {
        channel_kind: "discord".into(),
        user_id: user.into(),
    }
}

/// The owner_only group refusal: an error that says only owners can change
/// skills (in this group).
fn is_owner_only_refusal(out: &ToolOutput) -> bool {
    let c = lower(&out.content);
    out.is_error && c.contains("owner") && (c.contains("group") || c.contains("群組"))
}

fn assert_guest_actor(r: &SkillRevision, user: &str, name: Option<&str>) {
    assert!(
        r.actor_id == format!("line:{user}") || r.actor_id == user,
        "actor id is the LINE user: {:?}",
        r.actor_id
    );
    assert_eq!(r.actor_name.as_deref(), name, "display name");
    assert_eq!(r.actor_role, None, "guest has no role");
    assert_eq!(r.via, SkillChangeVia::Chat);
}

// ===== line-channel: 群組的技能修改模式 =====

#[tokio::test]
async fn new_and_existing_claims_default_to_owner_only() {
    let rig = Rig::new().await;
    assert_eq!(
        rig.mode(rig.a, GROUP_G).await,
        Some(SkillEditMode::OwnerOnly)
    );
    assert_eq!(
        rig.mode(rig.a, GROUP_H).await,
        Some(SkillEditMode::OwnerOnly)
    );
    let claims = rig.store.tenant(rig.a).line_group_claims().await.unwrap();
    assert!(
        claims
            .iter()
            .all(|c| c.skill_edits == SkillEditMode::OwnerOnly),
        "{claims:?}"
    );
}

#[tokio::test]
async fn release_and_reclaim_resets_to_owner_only() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    assert!(
        rig.store
            .tenant(rig.a)
            .release_line_group(GROUP_G)
            .await
            .unwrap()
    );
    assert_eq!(rig.mode(rig.a, GROUP_G).await, None);
    rig.claim(rig.a, OWNER, GROUP_G, G_NAME).await;
    assert_eq!(
        rig.mode(rig.a, GROUP_G).await,
        Some(SkillEditMode::OwnerOnly)
    );
    // And an unlinked user is refused again.
    let out = rig.call(&guest_g(), SKILL_WRITE, create("r", "x")).await;
    assert!(is_owner_only_refusal(&out), "{}", out.content);
    assert!(rig.body("r").await.is_none());

    // OA removed from the group: same.
    rig.set_mode(rig.a, GROUP_H, SkillEditMode::Auto).await;
    assert_eq!(
        rig.store
            .operator()
            .remove_line_claim_by_group(GROUP_H)
            .await
            .unwrap(),
        Some(rig.a)
    );
    rig.claim(rig.a, OWNER, GROUP_H, H_NAME).await;
    assert_eq!(
        rig.mode(rig.a, GROUP_H).await,
        Some(SkillEditMode::OwnerOnly)
    );
}

#[tokio::test]
async fn deleted_tenant_drops_mode_and_another_tenant_reclaims_owner_only() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    rig.store.tenant(rig.a).delete_tenant().await.unwrap();
    assert!(
        rig.store
            .operator()
            .line_group_owner(GROUP_G)
            .await
            .unwrap()
            .is_none()
    );
    rig.claim(rig.b, OTHER_OWNER, GROUP_G, G_NAME).await;
    assert_eq!(
        rig.mode(rig.b, GROUP_G).await,
        Some(SkillEditMode::OwnerOnly)
    );
}

#[tokio::test]
async fn another_tenant_cannot_set_the_mode() {
    let rig = Rig::new().await;
    assert!(
        !rig.store
            .tenant(rig.b)
            .set_line_group_skill_edits(GROUP_G, SkillEditMode::Auto)
            .await
            .unwrap()
    );
    assert_eq!(
        rig.mode(rig.a, GROUP_G).await,
        Some(SkillEditMode::OwnerOnly)
    );
    assert_eq!(rig.mode(rig.b, GROUP_G).await, None);
}

// ===== agent-skills: auto 群組 =====

#[tokio::test]
async fn auto_group_unlinked_user_teaches_and_it_applies_as_guest() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    let out = rig
        .call(
            &guest_g(),
            SKILL_WRITE,
            create("口語對照表", "老樣子 = A 款 10 箱"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body("口語對照表").await.as_deref(),
        Some("老樣子 = A 款 10 箱")
    );
    // Applies to every later run of the agent (any conversation).
    let sys = rig
        .run_system(RunKind::Chat(discord_thread(OUTSIDER)), "later")
        .await;
    assert!(sys.contains("口語對照表"), "{sys}");

    let revs = rig.revisions().await;
    assert_eq!(revs.len(), 1);
    let r = &revs[0];
    assert_eq!(r.action, SkillRevisionAction::Create);
    assert_guest_actor(r, "Umosi", Some("小明"));
    let chat = r.chat.as_ref().expect("chat source");
    assert_eq!(chat.channel_kind, "line");
    assert_eq!(chat.channel_id.as_deref(), Some(GROUP_G));
    assert!(!chat.run_id.is_empty());
    assert!(
        chat.source_excerpt
            .as_deref()
            .unwrap_or_default()
            .contains("TOPSECRET-MSG"),
        "excerpt kept like a member's"
    );

    // security-audit-log「auto 群組中非成員修改技能」
    let evs = rig.skill_events().await;
    assert_eq!(evs.len(), 1, "{evs:?}");
    let e = &evs[0];
    assert_eq!(e.kind, SecurityEventKind::SkillCreated);
    assert_eq!(e.actor_user_id.as_deref(), Some("line:Umosi"));
    assert_eq!(e.tenant, Some(rig.a));
    assert_eq!(e.detail.agent.as_deref(), Some("alpha"));
    assert_eq!(e.subject.as_deref(), Some("口語對照表"));
    assert_eq!(e.detail.channel_kind.as_deref(), Some("line"));
    assert_eq!(e.client_ip, None);
    let dump = format!("{e:?}");
    for secret in ["A 款 10 箱", "TOPSECRET", "When 口語對照表"] {
        assert!(!dump.contains(secret), "{secret} in event: {dump}");
    }

    // Every owner is notified by DM (the guest is no owner).
    rig.settle().await;
    let sent = rig.discord.sent();
    let mut targets: Vec<_> = sent.iter().map(|s| format!("{:?}", s.0)).collect();
    targets.sort();
    let mut want = vec![
        format!("{:?}", dm_to(OWNER)),
        format!("{:?}", dm_to(OWNER2)),
    ];
    want.sort();
    assert_eq!(targets, want, "{sent:?}");
    assert!(sent[0].1.contains("口語對照表"), "{}", sent[0].1);
    assert!(
        sent[0].1.contains("小明"),
        "notice names the guest: {}",
        sent[0].1
    );
}

#[tokio::test]
async fn auto_group_user_without_a_line_user_id_can_change_skills() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    let o = in_group(GROUP_G, "line:unknown", None, "記住這個");
    let out = rig.call(&o, SKILL_WRITE, create("anon-rule", "x")).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(rig.body("anon-rule").await.as_deref(), Some("x"));
    let r = &rig.revisions().await[0];
    assert_eq!(r.actor_role, None);
    assert_eq!(r.via, SkillChangeVia::Chat);
    let evs = rig.skill_events().await;
    assert_eq!(evs.len(), 1);
    assert!(
        evs[0]
            .actor_user_id
            .as_deref()
            .is_some_and(|a| a.starts_with("line:")),
        "{:?}",
        evs[0]
    );
}

#[tokio::test]
async fn auto_group_guest_reverts_to_the_previous_version() {
    let rig = Rig::new().await;
    rig.console_skill("口語對照表", "GOOD").await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    let o = guest_g();
    let out = rig
        .call(
            &o,
            SKILL_WRITE,
            json!({"action": "update", "name": "口語對照表", "body": "BROKEN"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let hist = rig
        .call(&o, SKILL_HISTORY, json!({"name": "口語對照表"}))
        .await;
    assert!(!hist.is_error, "guest may read history: {}", hist.content);
    let good = rig
        .revisions()
        .await
        .into_iter()
        .find(|r| r.action == SkillRevisionAction::Create)
        .unwrap()
        .id;
    let out = rig
        .call(&o, SKILL_REVERT, json!({"revision_id": good.0}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(rig.body("口語對照表").await.as_deref(), Some("GOOD"));
    let revs = rig.revisions().await;
    assert_eq!(revs.len(), 3, "{revs:?}");
    assert_eq!(revs[0].action, SkillRevisionAction::Restore);
    assert_eq!(revs[0].restored_from, Some(good));
    assert_guest_actor(&revs[0], "Umosi", Some("小明"));
    let evs = rig.skill_events().await;
    let e = evs
        .iter()
        .find(|e| e.kind == SecurityEventKind::SkillRestored)
        .expect("restore event");
    assert_eq!(e.actor_user_id.as_deref(), Some("line:Umosi"));
    assert!(!format!("{e:?}").contains("GOOD"));
}

#[tokio::test]
async fn auto_group_linked_owner_keeps_owner_role() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    rig.link_line(rig.a, OWNER, "Uowner1").await;
    let o = in_group(GROUP_G, "line:Uowner1", Some("Boss"), "x");
    let out = rig.call(&o, SKILL_WRITE, create("own", "x")).await;
    assert!(!out.is_error, "{}", out.content);
    let r = &rig.revisions().await[0];
    assert_eq!(r.actor_id, OWNER);
    assert_eq!(r.actor_role, Some(TenantRole::Owner));
}

#[tokio::test]
async fn auto_group_history_does_not_leak_other_groups() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    rig.link_line(rig.a, OWNER, "Uowner1").await;
    // Latest change came from group H (owner_only, linked owner).
    let in_h = in_group(
        GROUP_H,
        "line:Uowner1",
        Some("Boss"),
        "TOPSECRET-H 口語對照表 12 箱",
    );
    let out = rig
        .call(&in_h, SKILL_WRITE, create("口語對照表", "老樣子 = 12 箱"))
        .await;
    assert!(!out.is_error, "{}", out.content);
    // A guest in another auto group H2? No: H is owner_only, the guest asks in G.
    let guest_h = in_group(GROUP_H, "line:Uguest2", Some("Guest2"), "TOPSECRET-H2");
    rig.set_mode(rig.a, GROUP_H, SkillEditMode::Auto).await;
    let out = rig
        .call(
            &guest_h,
            SKILL_WRITE,
            json!({"action": "update", "name": "口語對照表", "body": "老樣子 = 13 箱"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    for input in [json!({"name": "口語對照表"}), json!({})] {
        let out = rig.call(&guest_g(), SKILL_HISTORY, input).await;
        assert!(!out.is_error, "{}", out.content);
        let t = &out.content;
        assert!(t.contains("Boss") || t.contains("Guest2"), "who: {t}");
        assert!(t.contains("13") || t.contains("12"), "what: {t}");
        for secret in [GROUP_H, H_NAME, "TOPSECRET", GROUP_G, "Uguest2"] {
            assert!(!t.contains(secret), "{secret} leaked: {t}");
        }
    }
}

// ===== owner_only 群組 =====

#[tokio::test]
async fn owner_only_group_refuses_unlinked_users_and_records_nothing() {
    let rig = Rig::new().await;
    rig.console_skill("kept", "STILL-HERE").await;
    let baseline = rig.revisions().await;
    let rev = baseline[0].id.0;
    let before_events = rig.skill_events().await.len();
    for o in [guest_g(), in_group(GROUP_G, "line:unknown", None, "x")] {
        for (tool, input) in [
            (SKILL_WRITE, create("new-rule", "x")),
            (
                SKILL_WRITE,
                json!({"action": "update", "name": "kept", "body": "x"}),
            ),
            (SKILL_WRITE, json!({"action": "delete", "name": "kept"})),
            (SKILL_HISTORY, json!({})),
            (SKILL_REVERT, json!({"revision_id": rev})),
        ] {
            let out = rig.call(&o, tool, input).await;
            assert!(
                is_owner_only_refusal(&out),
                "{} {tool}: {}",
                o.requester,
                out.content
            );
        }
        let read = rig.call(&o, SKILL_READ, json!({"name": "kept"})).await;
        assert!(!read.is_error && read.content.contains("STILL-HERE"));
        // 「非成員仍可受益於技能」
        let sys = rig
            .run_system(RunKind::Chat(o.clone()), &format!("c-{}", o.requester))
            .await;
        assert!(sys.contains("kept"), "{sys}");
    }
    assert_eq!(rig.revisions().await, baseline);
    assert_eq!(rig.body("kept").await.as_deref(), Some("STILL-HERE"));
    assert!(rig.body("new-rule").await.is_none());
    assert_eq!(rig.skill_events().await.len(), before_events);
    rig.settle().await;
    assert!(rig.discord.sent().is_empty());
    assert!(rig.line.sent().is_empty());
}

#[tokio::test]
async fn owner_only_group_linked_owner_changes_with_owner_role() {
    let rig = Rig::new().await;
    rig.link_line(rig.a, OWNER, "Uowner1").await;
    let o = in_group(GROUP_G, "line:Uowner1", Some("Boss"), "x");
    let out = rig.call(&o, SKILL_WRITE, create("rule", "x")).await;
    assert!(!out.is_error, "{}", out.content);
    let r = &rig.revisions().await[0];
    assert_eq!(r.actor_id, OWNER);
    assert_eq!(r.actor_role, Some(TenantRole::Owner));
}

#[tokio::test]
async fn mode_switched_to_owner_only_mid_run_refuses_the_next_call() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    let o = guest_g();
    // Tools built at the start of the run (G was auto).
    let tools = rig.tools(&o).await;
    let first = rig.call_with(&tools, SKILL_WRITE, create("one", "1")).await;
    assert!(!first.is_error, "{}", first.content);
    // admin switches G to owner_only in the console.
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::OwnerOnly).await;
    let second = rig.call_with(&tools, SKILL_WRITE, create("two", "2")).await;
    assert!(is_owner_only_refusal(&second), "{}", second.content);
    assert!(rig.body("two").await.is_none());
    assert_eq!(rig.revisions().await.len(), 1);
}

#[tokio::test]
async fn mode_switched_to_auto_mid_run_applies_on_the_next_call() {
    // The mode is read at every call, both ways.
    let rig = Rig::new().await;
    let o = guest_g();
    let tools = rig.tools(&o).await;
    let first = rig.call_with(&tools, SKILL_WRITE, create("one", "1")).await;
    assert!(is_owner_only_refusal(&first), "{}", first.content);
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    let second = rig.call_with(&tools, SKILL_WRITE, create("one", "1")).await;
    assert!(!second.is_error, "{}", second.content);
    assert_eq!(rig.body("one").await.as_deref(), Some("1"));
}

#[tokio::test]
async fn failed_mode_read_counts_as_owner_only() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    rig.link_line(rig.a, OWNER, "Uowner1").await;
    rig.break_claims_table().await;
    let out = rig.call(&guest_g(), SKILL_WRITE, create("x", "x")).await;
    assert!(
        out.is_error && lower(&out.content).contains("owner"),
        "{}",
        out.content
    );
    assert!(rig.body("x").await.is_none());
    // owner_only still lets the linked owner in.
    let o = in_group(GROUP_G, "line:Uowner1", Some("Boss"), "x");
    let out = rig.call(&o, SKILL_WRITE, create("y", "y")).await;
    assert!(
        !out.is_error,
        "linked owner under owner_only: {}",
        out.content
    );
    assert_eq!(rig.body("y").await.as_deref(), Some("y"));
}

#[tokio::test]
async fn auto_mode_of_another_tenants_group_does_not_open_this_tenant() {
    // Extra edge: tenant B's group is auto; tenant A does not hold it.
    let rig = Rig::new().await;
    rig.claim(rig.b, OTHER_OWNER, GROUP_B, "B group").await;
    rig.set_mode(rig.b, GROUP_B, SkillEditMode::Auto).await;
    let o = in_group(GROUP_B, "line:Uguest", Some("g"), "x");
    let out = rig.call(&o, SKILL_WRITE, create("leak", "x")).await;
    assert!(out.is_error, "{}", out.content);
    assert!(rig.body("leak").await.is_none());
}

#[tokio::test]
async fn agent_switch_off_removes_change_tools_even_in_auto_groups() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    rig.store
        .tenant(rig.a)
        .set_chat_skill_edits_enabled(rig.alpha.key, false)
        .await
        .unwrap();
    let names = rig.names(&RunKind::Chat(guest_g())).await;
    for t in CHANGE_TOOLS {
        assert!(!names.iter().any(|n| n == t), "{t}: {names:?}");
    }
    assert!(names.iter().any(|n| n == SKILL_READ), "{names:?}");
}

#[tokio::test]
async fn discord_non_member_is_still_refused_while_a_group_is_auto() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    rig.set_mode(rig.a, GROUP_H, SkillEditMode::Auto).await;
    let out = rig
        .call(&discord_thread(OUTSIDER), SKILL_WRITE, create("d", "x"))
        .await;
    let c = lower(&out.content);
    assert!(
        out.is_error && c.contains("owner") && c.contains("admin"),
        "{}",
        out.content
    );
    assert!(rig.body("d").await.is_none());
    assert!(rig.revisions().await.is_empty());
}

// ===== 在執行中載入已生效技能：沒有技能時的技能段落 =====

#[tokio::test]
async fn skills_section_without_skills_follows_whether_edit_tools_are_offered() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    // Chat run, edits enabled, no skills: a short section, no entries.
    let chat = rig.run_system(RunKind::Chat(guest_g()), "c1").await;
    assert!(chat.contains("# Skills"), "{chat}");
    assert!(chat.contains("skill_write"), "{chat}");
    let l = lower(&chat);
    assert!(
        l.contains("immediately") || chat.contains("立即"),
        "says changes apply at once: {chat}"
    );
    // Scheduled run: no section at all.
    let sched = rig.run_system(RunKind::Scheduled, "s1").await;
    assert!(!sched.contains("# Skills"), "{sched}");
    // Switch off: no section either.
    rig.store
        .tenant(rig.a)
        .set_chat_skill_edits_enabled(rig.alpha.key, false)
        .await
        .unwrap();
    let off = rig.run_system(RunKind::Chat(guest_g()), "c2").await;
    assert!(!off.contains("# Skills"), "{off}");
    assert_eq!(off, sched, "byte-identical to a run without edit tools");
}

// ===== agent-runtime: 已退役的技能提案工具 =====

async fn propose_result(rig: &Rig, kind: RunKind, conv: &str) -> (bool, String) {
    rig.provider.push_response(tool_use_response(&[(
        "tu_1",
        "skill_propose",
        json!({"name": "x", "description": "d", "body": "b"}),
    )]));
    rig.provider.push_response(text_response("done"));
    let before = rig.provider.requests().len();
    rig.runner
        .run_as(
            &rig.alpha,
            ConversationTarget::New {
                channel_kind: "line".into(),
                conversation_key: conv.into(),
            },
            "remember this".into(),
            MessageContext::default(),
            kind,
        )
        .await;
    let reqs = rig.provider.requests();
    assert_eq!(reqs.len(), before + 2);
    let last = reqs[before + 1].messages.last().unwrap().clone();
    let block = last["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "tool_result")
        .cloned()
        .expect("a tool_result");
    let text = match &block["content"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    (block["is_error"] == json!(true), text)
}

#[tokio::test]
async fn retired_skill_propose_points_to_skill_write_in_chat_runs() {
    let rig = Rig::new().await;
    rig.set_mode(rig.a, GROUP_G, SkillEditMode::Auto).await;
    let (err, text) = propose_result(&rig, RunKind::Chat(guest_g()), "p1").await;
    assert!(err, "{text}");
    let l = lower(&text);
    assert!(l.contains("retired"), "{text}");
    assert!(text.contains("skill_write"), "{text}");
    assert!(l.contains("immediately"), "{text}");
    assert!(rig.revisions().await.is_empty());
}

#[tokio::test]
async fn retired_skill_propose_without_skill_write_says_no_changes_here() {
    let rig = Rig::new().await;
    let (err, text) = propose_result(&rig, RunKind::Scheduled, "p2").await;
    assert!(err, "{text}");
    let l = lower(&text);
    assert!(l.contains("retired"), "{text}");
    assert!(
        l.contains("cannot") || l.contains("can't") || l.contains("not able"),
        "{text}"
    );
    assert!(!l.contains("use skill_write"), "{text}");
    // Same with the switch off.
    rig.store
        .tenant(rig.a)
        .set_chat_skill_edits_enabled(rig.alpha.key, false)
        .await
        .unwrap();
    let (err, text) = propose_result(&rig, RunKind::Chat(guest_g()), "p3").await;
    assert!(err, "{text}");
    assert!(lower(&text).contains("retired"), "{text}");
    assert!(!lower(&text).contains("use skill_write"), "{text}");
    assert!(rig.revisions().await.is_empty());
}
