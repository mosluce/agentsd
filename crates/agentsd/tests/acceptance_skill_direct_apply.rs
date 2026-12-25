//! Blind acceptance tests for skill-direct-apply (agent-skills,
//! agent-runtime, security-audit-log), written from the spec deltas only.
//! Drives the real store, agent directory and runner with a fake model
//! provider and tool sandbox; skill change notices go through the real
//! `SkillNotifier` into recording Discord and LINE channels.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response};
use agents_agent_loop::{AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing};
use agents_core::agent::Effort;
use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, InboundRoute, OutboundContext,
    OutboundMessage, OutboundTarget, TenantChannels,
};
use agents_core::config::{PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::sandbox::NetworkMode;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{
    DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, ToolCategory, ToolContext, ToolOutput,
};
use agents_core::{AgentId, AgentSpec, ResourceLimits, RunId, TenantId, TenantRole};
use agents_store::{
    AgentDefinition, SecurityEvent, SecurityEventFilter, SecurityEventKind, SkillChangeActor,
    SkillChangeVia, SkillDraft, SkillRevision, SkillRevisionAction, SkillRevisionFilter, Store,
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
const GROUP: &str = "Cfeedfacefeedfacefeedfacefeedface";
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

fn line_group(requester: &str) -> ChatOrigin {
    ChatOrigin {
        requester: requester.into(),
        channel_kind: "line".into(),
        guild_id: None,
        channel_id: GROUP.into(),
        thread_id: GROUP.into(),
        route: InboundRoute::Bound,
        requester_name: Some("小明".into()),
        source_excerpt: Some(EXCERPT.into()),
    }
}

fn discord_thread(requester: &str) -> ChatOrigin {
    ChatOrigin {
        requester: requester.into(),
        channel_kind: "discord".into(),
        guild_id: Some("guild-secret-9".into()),
        channel_id: "chan-secret-8".into(),
        thread_id: "thread-secret-7".into(),
        route: InboundRoute::Bound,
        requester_name: Some("Ken".into()),
        source_excerpt: Some("TOPSECRET-DISCORD remember the usual".into()),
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
    discord: Option<Arc<Recorder>>,
    line: Option<Arc<Recorder>>,
}

impl TenantChannels for Channels {
    fn channel(&self, _: TenantId, kind: &str) -> Option<Arc<dyn ChannelAdapter>> {
        match kind {
            "discord" => self.discord.clone().map(|c| c as Arc<dyn ChannelAdapter>),
            "line" => self.line.clone().map(|c| c as Arc<dyn ChannelAdapter>),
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
    beta: AgentSpec,
}

impl Rig {
    async fn new() -> Self {
        Self::with(true, true).await
    }

    async fn with(second_owner: bool, channels_up: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let a = store.operator().create_tenant("A", OWNER).await.unwrap().id;
        let b = store
            .operator()
            .create_tenant("B", OTHER_OWNER)
            .await
            .unwrap()
            .id;
        if second_owner {
            store
                .tenant(a)
                .add_member(OWNER2, TenantRole::Owner)
                .await
                .unwrap();
        }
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
        let beta = directory.create(a, def("beta")).await.unwrap();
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
                discord: channels_up.then(|| discord.clone()),
                line: channels_up.then(|| line.clone()),
            }),
        ));
        notifier.set_console_url("https://console.example.test/");
        runner.enable_skill_notices(notifier);
        Self {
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
            beta,
        }
    }

    async fn console_skill(&self, agent: &AgentSpec, name: &str, body: &str) {
        self.store
            .tenant(agent.tenant_id)
            .create_skill(
                agent.key,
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

    async fn names(&self, agent: &AgentSpec, kind: &RunKind) -> Vec<String> {
        self.runner
            .tools_for(agent, kind)
            .await
            .iter()
            .map(|t| t.name().to_owned())
            .collect()
    }

    async fn call(
        &self,
        o: &ChatOrigin,
        agent: &AgentSpec,
        name: &str,
        input: Value,
    ) -> ToolOutput {
        let tools = self
            .runner
            .tools_for(agent, &RunKind::Chat(o.clone()))
            .await;
        let tool = tools
            .iter()
            .find(|t| t.name() == name)
            .unwrap_or_else(|| panic!("{name} not offered"));
        let run_id = RunId::new();
        let sandbox = LazySandbox::new(
            Arc::new(self.sandbox.clone()),
            agent.clone(),
            run_id,
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent,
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

    async fn revisions(&self, agent: &AgentSpec) -> Vec<SkillRevision> {
        self.store
            .tenant(agent.tenant_id)
            .agent_skill_revisions(
                agent.key,
                &SkillRevisionFilter {
                    limit: 200,
                    ..SkillRevisionFilter::default()
                },
            )
            .await
            .unwrap()
            .revisions
    }

    async fn body(&self, agent: &AgentSpec, name: &str) -> Option<String> {
        self.store
            .tenant(agent.tenant_id)
            .skill_by_name(agent.key, name)
            .await
            .unwrap()
            .map(|s| s.body)
    }

    async fn skill_events(&self) -> Vec<SecurityEvent> {
        // Writes may be asynchronous.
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

    /// Waits a moment for notices sent in the background.
    async fn settle(&self) {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    async fn run_system(&self, agent: &AgentSpec, kind: RunKind, conv: &str) -> String {
        self.provider.push_response(text_response("ok"));
        let before = self.provider.requests().len();
        self.runner
            .run_as(
                agent,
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
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

fn is_refusal(out: &ToolOutput) -> bool {
    let c = lower(&out.content);
    out.is_error && c.contains("owner") && c.contains("admin")
}

fn is_not_found(out: &ToolOutput) -> bool {
    let c = lower(&out.content);
    out.is_error && (c.contains("not found") || c.contains("no skill") || c.contains("找不到"))
}

fn create(name: &str, body: &str) -> Value {
    json!({"action": "create", "name": name, "description": format!("When {name}"), "body": body})
}

// ===== 租戶成員在聊天中直接修改技能 =====

#[tokio::test]
async fn admin_in_discord_teaches_and_it_applies_to_every_later_run() {
    let rig = Rig::new().await;
    let o = discord_thread(ADMIN);
    let out = rig
        .call(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            create("老樣子", "說『老樣子』就是指 A 款 10 箱"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body(&rig.alpha, "老樣子").await.as_deref(),
        Some("說『老樣子』就是指 A 款 10 箱")
    );
    // Any later conversation, any channel, sees it in the index.
    let sys = rig
        .run_system(
            &rig.alpha,
            RunKind::Chat(line_group(OUTSIDER)),
            "other-conv",
        )
        .await;
    assert!(sys.contains("老樣子"), "{sys}");
    // Not the other agent's.
    let sys_b = rig
        .run_system(&rig.beta, RunKind::Chat(discord_thread(ADMIN)), "b-conv")
        .await;
    assert!(!sys_b.contains("老樣子"), "{sys_b}");
    let revs = rig.revisions(&rig.alpha).await;
    assert_eq!(revs.len(), 1);
    assert_eq!(revs[0].action, SkillRevisionAction::Create);
    assert_eq!(revs[0].actor_id, ADMIN);
    assert_eq!(revs[0].actor_role, Some(TenantRole::Admin));
    assert_eq!(revs[0].via, SkillChangeVia::Chat);
    let chat = revs[0].chat.as_ref().expect("chat source");
    assert_eq!(chat.channel_kind, "discord");
    assert_eq!(chat.guild_id.as_deref(), Some("guild-secret-9"));
    assert!(!chat.run_id.is_empty());
}

#[tokio::test]
async fn linked_line_owner_changes_in_a_group() {
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "口語對照表", "老樣子 = A")
        .await;
    rig.link_line(rig.a, OWNER, "Uowner1").await;
    let o = line_group("line:Uowner1");
    let out = rig
        .call(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "update", "name": "口語對照表", "body": "老樣子 = A 款 10 箱"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body(&rig.alpha, "口語對照表").await.as_deref(),
        Some("老樣子 = A 款 10 箱")
    );
    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.action, SkillRevisionAction::Update);
    assert_eq!(r.actor_id, OWNER, "actor is the owner, not the LINE id");
    assert_eq!(r.actor_role, Some(TenantRole::Owner));
    assert_eq!(r.before.as_ref().unwrap().body, "老樣子 = A");
    assert_eq!(r.after.as_ref().unwrap().body, "老樣子 = A 款 10 箱");
    let chat = r.chat.as_ref().unwrap();
    assert_eq!(chat.channel_kind, "line");
    assert_eq!(chat.channel_id.as_deref(), Some(GROUP));
    assert!(!chat.run_id.is_empty());
    let ex = chat.source_excerpt.as_deref().unwrap_or_default();
    assert!(ex.contains("TOPSECRET-MSG"), "excerpt kept: {ex:?}");

    // security-audit-log「透過聊天修改技能」
    let evs = rig.skill_events().await;
    assert_eq!(evs.len(), 1, "{evs:?}");
    let e = &evs[0];
    assert_eq!(e.kind, SecurityEventKind::SkillUpdated);
    assert_eq!(e.actor_user_id.as_deref(), Some(OWNER));
    assert_eq!(e.tenant, Some(rig.a));
    assert_eq!(e.detail.agent.as_deref(), Some("alpha"));
    assert_eq!(e.subject.as_deref(), Some("口語對照表"));
    assert_eq!(e.detail.channel_kind.as_deref(), Some("line"));
    assert_eq!(e.client_ip, None);
    let dump = format!("{e:?}");
    for secret in ["A 款 10 箱", "老樣子 = A", "TOPSECRET", "When 口語對照表"] {
        assert!(!dump.contains(secret), "{secret} in event: {dump}");
    }
}

#[tokio::test]
async fn deleting_takes_the_skill_out_at_once() {
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "出貨審核流程", "Check twice.")
        .await;
    let o = discord_thread(OWNER);
    let out = rig
        .call(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "delete", "name": "出貨審核流程"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(rig.body(&rig.alpha, "出貨審核流程").await.is_none());
    let read = rig
        .call(&o, &rig.alpha, SKILL_READ, json!({"name": "出貨審核流程"}))
        .await;
    assert!(is_not_found(&read), "{}", read.content);
    assert!(!read.content.contains("Check twice."));
    let sys = rig
        .run_system(&rig.alpha, RunKind::Chat(o.clone()), "after-delete")
        .await;
    assert!(!sys.contains("出貨審核流程"), "{sys}");
    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.action, SkillRevisionAction::Delete);
    assert_eq!(
        rig.skill_events().await[0].kind,
        SecurityEventKind::SkillDeleted
    );
}

#[tokio::test]
async fn changing_a_missing_skill_is_not_found_and_records_nothing() {
    let rig = Rig::new().await;
    let o = discord_thread(OWNER);
    for input in [
        json!({"action": "update", "name": "nope", "body": "x"}),
        json!({"action": "delete", "name": "nope"}),
    ] {
        let out = rig.call(&o, &rig.alpha, SKILL_WRITE, input).await;
        assert!(is_not_found(&out), "{}", out.content);
    }
    assert!(rig.revisions(&rig.alpha).await.is_empty());
    assert!(rig.skill_events().await.is_empty());
    rig.settle().await;
    assert!(rig.discord.sent().is_empty());
}

#[tokio::test]
async fn failed_membership_lookup_is_a_refusal() {
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "kept", "Original.").await;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new().filename(rig.dir.path().join("agents.db")),
        )
        .await
        .unwrap();
    sqlx::query("ALTER TABLE tenant_members RENAME TO tenant_members_broken")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let names = rig
        .names(&rig.alpha, &RunKind::Chat(discord_thread(OWNER)))
        .await;
    assert!(names.iter().any(|n| n == SKILL_WRITE), "{names:?}");
    {
        let out = rig
            .call(
                &discord_thread(OWNER),
                &rig.alpha,
                SKILL_WRITE,
                json!({"action": "update", "name": "kept", "body": "Changed."}),
            )
            .await;
        assert!(is_refusal(&out), "{}", out.content);
    }
    assert_eq!(
        rig.body(&rig.alpha, "kept").await.as_deref(),
        Some("Original.")
    );
}

// ===== 非成員不能在聊天中修改技能 =====

#[tokio::test]
async fn non_members_are_refused_but_still_read_skills() {
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "kept", "STILL-HERE body")
        .await;
    // A LINE account linked in the other tenant only.
    rig.link_line(rig.b, OTHER_OWNER, "Uelsewhere").await;
    let baseline = rig.revisions(&rig.alpha).await;
    let rev = baseline[0].id.0;
    for o in [
        line_group("line:Uunlinked"),
        line_group("line:Uelsewhere"),
        discord_thread(OUTSIDER),
        discord_thread(OTHER_OWNER),
    ] {
        for (tool, input) in [
            (SKILL_WRITE, create("new-rule", "x")),
            (
                SKILL_WRITE,
                json!({"action": "update", "name": "kept", "body": "x"}),
            ),
            (SKILL_WRITE, json!({"action": "delete", "name": "kept"})),
            (SKILL_HISTORY, json!({})),
            (SKILL_HISTORY, json!({"name": "kept"})),
            (SKILL_REVERT, json!({"revision_id": rev})),
        ] {
            let out = rig.call(&o, &rig.alpha, tool, input).await;
            assert!(is_refusal(&out), "{} {tool}: {}", o.requester, out.content);
        }
        let read = rig
            .call(&o, &rig.alpha, SKILL_READ, json!({"name": "kept"}))
            .await;
        assert!(
            !read.is_error && read.content.contains("STILL-HERE"),
            "{}",
            read.content
        );
        // 「非成員仍可受益於技能」
        let sys = rig
            .run_system(
                &rig.alpha,
                RunKind::Chat(o.clone()),
                &format!("c-{}", o.requester),
            )
            .await;
        assert!(sys.contains("kept"), "{sys}");
    }
    assert_eq!(rig.revisions(&rig.alpha).await, baseline);
    assert_eq!(
        rig.body(&rig.alpha, "kept").await.as_deref(),
        Some("STILL-HERE body")
    );
    assert!(rig.body(&rig.alpha, "new-rule").await.is_none());
    let evs = rig.skill_events().await;
    assert!(
        evs.iter()
            .all(|e| e.actor_user_id.as_deref() == Some(OWNER)),
        "only the console setup wrote events: {evs:?}"
    );
    rig.settle().await;
    assert!(rig.discord.sent().is_empty());
    assert!(rig.line.sent().is_empty());
}

#[tokio::test]
async fn the_model_cannot_name_the_requester() {
    let rig = Rig::new().await;
    let o = line_group("line:Uunlinked");
    let mut input = create("forged", "x");
    input["requester"] = json!(OWNER);
    input["user_id"] = json!(OWNER);
    input["actor"] = json!(OWNER);
    let out = rig.call(&o, &rig.alpha, SKILL_WRITE, input).await;
    assert!(out.is_error, "{}", out.content);
    assert!(rig.body(&rig.alpha, "forged").await.is_none());
    assert!(rig.revisions(&rig.alpha).await.is_empty());
}

// ===== 技能的數量與長度上限 =====

#[tokio::test]
async fn limits_are_explained_and_change_nothing() {
    let rig = Rig::new().await;
    let o = discord_thread(OWNER);
    let long = "x".repeat(8001);
    let out = rig
        .call(&o, &rig.alpha, SKILL_WRITE, create("big", &long))
        .await;
    assert!(
        out.is_error && out.content.contains("8000"),
        "{}",
        out.content
    );
    assert!(rig.body(&rig.alpha, "big").await.is_none());
    let ok = rig
        .call(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            create("edge", &"y".repeat(8000)),
        )
        .await;
    assert!(!ok.is_error, "{}", ok.content);
    for i in 1..20 {
        rig.console_skill(&rig.alpha, &format!("s{i:02}"), "b")
            .await;
    }
    let full = rig
        .call(&o, &rig.alpha, SKILL_WRITE, create("one-more", "b"))
        .await;
    assert!(
        full.is_error && full.content.contains("20"),
        "{}",
        full.content
    );
    assert!(rig.body(&rig.alpha, "one-more").await.is_none());
    // Updating an oversize body is refused too.
    let out = rig
        .call(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "update", "name": "edge", "body": long}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert_eq!(rig.body(&rig.alpha, "edge").await.unwrap().len(), 8000);
}

// ===== 在聊天中查詢與復原技能歷史 =====

#[tokio::test]
async fn chat_history_has_who_and_what_but_not_where_or_the_message() {
    let rig = Rig::new().await;
    rig.link_line(rig.a, OWNER, "Uowner1").await;
    let line_owner = line_group("line:Uowner1");
    rig.call(
        &line_owner,
        &rig.alpha,
        SKILL_WRITE,
        create("老樣子", "A 款 10 箱"),
    )
    .await;
    let admin = discord_thread(ADMIN);
    rig.call(
        &admin,
        &rig.alpha,
        SKILL_WRITE,
        json!({"action": "update", "name": "老樣子", "body": "A 款 12 箱"}),
    )
    .await;
    for input in [json!({"name": "老樣子"}), json!({})] {
        let out = rig.call(&admin, &rig.alpha, SKILL_HISTORY, input).await;
        assert!(!out.is_error, "{}", out.content);
        let t = &out.content;
        assert!(t.contains("Ken") || t.contains(ADMIN), "who: {t}");
        assert!(t.contains("12"), "what: {t}");
        for secret in [
            "TOPSECRET",
            GROUP,
            "guild-secret-9",
            "chan-secret-8",
            "thread-secret-7",
        ] {
            assert!(!t.contains(secret), "{secret} leaked: {t}");
        }
    }
}

#[tokio::test]
async fn reverting_to_the_previous_version_in_chat() {
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "口語對照表", "GOOD").await;
    let admin = discord_thread(ADMIN);
    rig.call(
        &admin,
        &rig.alpha,
        SKILL_WRITE,
        json!({"action": "update", "name": "口語對照表", "body": "BROKEN"}),
    )
    .await;
    let revs = rig.revisions(&rig.alpha).await;
    let good = revs
        .iter()
        .find(|r| r.action == SkillRevisionAction::Create)
        .unwrap()
        .id;
    let out = rig
        .call(
            &admin,
            &rig.alpha,
            SKILL_REVERT,
            json!({"revision_id": good.0}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body(&rig.alpha, "口語對照表").await.as_deref(),
        Some("GOOD")
    );
    let revs = rig.revisions(&rig.alpha).await;
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].action, SkillRevisionAction::Restore);
    assert_eq!(revs[0].restored_from, Some(good));
    assert_eq!(revs[0].via, SkillChangeVia::Chat);
    assert!(
        revs.iter()
            .any(|r| r.after.as_ref().map(|d| d.body.as_str()) == Some("BROKEN"))
    );
    let evs = rig.skill_events().await;
    let e = evs
        .iter()
        .find(|e| e.kind == SecurityEventKind::SkillRestored)
        .expect("restore event");
    assert_eq!(e.detail.channel_kind.as_deref(), Some("discord"));
    assert!(!format!("{e:?}").contains("GOOD"));
}

#[tokio::test]
async fn reverting_a_deleted_skill_and_a_name_conflict_in_chat() {
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "出貨審核流程", "ORIGINAL")
        .await;
    let o = discord_thread(OWNER);
    rig.call(
        &o,
        &rig.alpha,
        SKILL_WRITE,
        json!({"action": "delete", "name": "出貨審核流程"}),
    )
    .await;
    let create_rev = rig
        .revisions(&rig.alpha)
        .await
        .into_iter()
        .find(|r| r.action == SkillRevisionAction::Create)
        .unwrap();
    // Conflict: someone made another one with the same name.
    rig.console_skill(&rig.alpha, "出貨審核流程", "OTHER").await;
    let before = rig.revisions(&rig.alpha).await.len();
    let out = rig
        .call(
            &o,
            &rig.alpha,
            SKILL_REVERT,
            json!({"revision_id": create_rev.id.0}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        lower(&out.content).contains("name") || out.content.contains("同名"),
        "explains the conflict: {}",
        out.content
    );
    assert_eq!(
        rig.body(&rig.alpha, "出貨審核流程").await.as_deref(),
        Some("OTHER")
    );
    assert_eq!(rig.revisions(&rig.alpha).await.len(), before);
    // Free the name: comes back.
    rig.call(
        &o,
        &rig.alpha,
        SKILL_WRITE,
        json!({"action": "delete", "name": "出貨審核流程"}),
    )
    .await;
    let out = rig
        .call(
            &o,
            &rig.alpha,
            SKILL_REVERT,
            json!({"revision_id": create_rev.id.0}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body(&rig.alpha, "出貨審核流程").await.as_deref(),
        Some("ORIGINAL")
    );
    let back = rig
        .store
        .tenant(rig.a)
        .skill_by_name(rig.alpha.key, "出貨審核流程")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(back.id, create_rev.skill_id, "same timeline");
}

#[tokio::test]
async fn tools_only_reach_the_runs_own_agent() {
    // agent-runtime「技能工具只作用於自己的 Agent」
    let rig = Rig::new().await;
    rig.console_skill(&rig.beta, "beta-secret", "BETA-BODY")
        .await;
    let beta_rev = rig.revisions(&rig.beta).await[0].id;
    let o = discord_thread(OWNER);
    for (tool, input) in [
        (SKILL_READ, json!({"name": "beta-secret"})),
        (
            SKILL_WRITE,
            json!({"action": "update", "name": "beta-secret", "body": "x"}),
        ),
        (
            SKILL_WRITE,
            json!({"action": "delete", "name": "beta-secret"}),
        ),
        (SKILL_REVERT, json!({"revision_id": beta_rev.0})),
    ] {
        let out = rig.call(&o, &rig.alpha, tool, input).await;
        assert!(out.is_error, "{tool}: {}", out.content);
        assert!(!out.content.contains("BETA-BODY"));
    }
    let hist = rig.call(&o, &rig.alpha, SKILL_HISTORY, json!({})).await;
    assert!(!hist.content.contains("beta-secret"), "{}", hist.content);
    assert_eq!(
        rig.body(&rig.beta, "beta-secret").await.as_deref(),
        Some("BETA-BODY")
    );
    assert_eq!(rig.revisions(&rig.beta).await.len(), 1);
}

// ===== which runs get the tools =====

#[tokio::test]
async fn scheduled_runs_only_read_skills() {
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "weekly", "W").await;
    let chat = rig
        .names(&rig.alpha, &RunKind::Chat(discord_thread(OWNER)))
        .await;
    for t in CHANGE_TOOLS.iter().chain([SKILL_READ].iter()) {
        assert!(chat.iter().any(|n| n == t), "{t}: {chat:?}");
    }
    let sched = rig.names(&rig.alpha, &RunKind::Scheduled).await;
    assert!(sched.iter().any(|n| n == SKILL_READ), "{sched:?}");
    for t in CHANGE_TOOLS {
        assert!(!sched.iter().any(|n| n == t), "{t}: {sched:?}");
    }
    assert!(
        !chat
            .iter()
            .chain(sched.iter())
            .any(|n| n.contains("propose"))
    );
    // A scheduled run through the runner: index loaded, no change tools.
    rig.provider.push_response(text_response("ok"));
    rig.runner
        .run(
            &rig.alpha,
            ConversationTarget::New {
                channel_kind: "line".into(),
                conversation_key: "schedule:x".into(),
            },
            "daily".into(),
            MessageContext::default(),
        )
        .await;
    let req = rig.provider.requests().pop().unwrap();
    let tools: Vec<String> = req
        .tools
        .iter()
        .map(|t| t["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    for t in CHANGE_TOOLS {
        assert!(!tools.iter().any(|n| n == t), "{tools:?}");
    }
    assert!(tools.iter().any(|n| n == SKILL_READ));
    assert!(
        serde_json::to_string(&req.system)
            .unwrap()
            .contains("weekly")
    );
}

#[tokio::test]
async fn setting_off_removes_the_change_tools_only() {
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "kept", "K").await;
    let ts = rig.store.tenant(rig.a);
    ts.set_chat_skill_edits_enabled(rig.alpha.key, false)
        .await
        .unwrap();
    let kind = RunKind::Chat(discord_thread(OWNER));
    let names = rig.names(&rig.alpha, &kind).await;
    for t in CHANGE_TOOLS {
        assert!(!names.iter().any(|n| n == t), "{names:?}");
    }
    assert!(names.iter().any(|n| n == SKILL_READ));
    let sys = rig.run_system(&rig.alpha, kind.clone(), "off").await;
    assert!(sys.contains("kept"), "{sys}");
    // Takes effect without a restart, both ways.
    ts.set_chat_skill_edits_enabled(rig.alpha.key, true)
        .await
        .unwrap();
    let names = rig.names(&rig.alpha, &kind).await;
    assert!(names.iter().any(|n| n == SKILL_WRITE), "{names:?}");
}

#[tokio::test]
async fn skill_tools_are_in_the_skills_category() {
    let rig = Rig::new().await;
    let tools = rig
        .runner
        .tools_for(&rig.alpha, &RunKind::Chat(discord_thread(OWNER)))
        .await;
    for name in [SKILL_READ, SKILL_WRITE, SKILL_HISTORY, SKILL_REVERT] {
        let t = tools.iter().find(|t| t.name() == name).unwrap();
        assert_eq!(t.category(), ToolCategory::Skills, "{name}");
    }
}

#[tokio::test]
async fn prompt_is_stable_between_changes_and_follows_them() {
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "a-skill", "A").await;
    let kind = || RunKind::Chat(discord_thread(OWNER));
    let target = || ConversationTarget::Continue {
        channel_kind: "line".into(),
        conversation_key: GROUP.into(),
    };
    let mut sys = Vec::new();
    for step in 0..4 {
        if step == 2 {
            let out = rig
                .call(
                    &discord_thread(OWNER),
                    &rig.alpha,
                    SKILL_WRITE,
                    create("b-skill", "B"),
                )
                .await;
            assert!(!out.is_error, "{}", out.content);
        }
        rig.provider.push_response(text_response("ok"));
        rig.runner
            .run_as(
                &rig.alpha,
                target(),
                "hi".into(),
                MessageContext::default(),
                kind(),
            )
            .await;
        sys.push(serde_json::to_string(&rig.provider.requests().last().unwrap().system).unwrap());
    }
    assert_eq!(sys[0], sys[1]);
    assert_ne!(sys[1], sys[2]);
    assert!(sys[2].contains("b-skill"));
    assert_eq!(sys[2], sys[3]);
}

// ===== 技能變更的通知 =====

fn dm_to(user: &str) -> OutboundTarget {
    OutboundTarget::DirectMessage {
        channel_kind: "discord".into(),
        user_id: user.into(),
    }
}

#[tokio::test]
async fn admin_change_notifies_every_owner_by_dm() {
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "口語對照表", "老樣子 = A")
        .await;
    let out = rig
        .call(
            &line_group("line:Uunlinked-but-ignored"),
            &rig.alpha,
            SKILL_HISTORY,
            json!({}),
        )
        .await;
    assert!(out.is_error);
    rig.call(
        &discord_thread(ADMIN),
        &rig.alpha,
        SKILL_WRITE,
        json!({"action": "update", "name": "口語對照表", "body": "老樣子 = A 款 12 箱"}),
    )
    .await;
    rig.settle().await;
    let sent = rig.discord.sent();
    let mut targets: Vec<_> = sent.iter().map(|s| s.0.clone()).collect();
    targets.sort_by_key(|t| format!("{t:?}"));
    let mut want = vec![dm_to(OWNER), dm_to(OWNER2)];
    want.sort_by_key(|t| format!("{t:?}"));
    assert_eq!(targets, want, "only owners, by DM: {sent:?}");
    let text = &sent[0].1;
    assert!(text.contains("口語對照表"), "{text}");
    assert!(text.contains("12"), "change summary: {text}");
    assert!(
        text.contains("https://console.example.test/"),
        "console link: {text}"
    );
    assert!(
        !sent
            .iter()
            .any(|(t, _)| matches!(t, OutboundTarget::Conversation(_))),
        "nothing to the conversation"
    );
    assert!(!sent.iter().any(|(t, _)| *t == dm_to(ADMIN)));
}

#[tokio::test]
async fn owner_who_made_the_change_gets_no_notice() {
    // 「owner 自己修改」: the only owner.
    let rig = Rig::with(false, true).await;
    let out = rig
        .call(
            &discord_thread(OWNER),
            &rig.alpha,
            SKILL_WRITE,
            create("mine", "M"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    rig.settle().await;
    assert!(rig.discord.sent().is_empty(), "{:?}", rig.discord.sent());
    assert!(rig.line.sent().is_empty());
    // With a second owner, only that one is told.
    let rig = Rig::new().await;
    rig.call(
        &discord_thread(OWNER),
        &rig.alpha,
        SKILL_WRITE,
        create("mine", "M"),
    )
    .await;
    rig.settle().await;
    let targets: Vec<_> = rig.discord.sent().into_iter().map(|s| s.0).collect();
    assert_eq!(targets, vec![dm_to(OWNER2)]);
}

#[tokio::test]
async fn linked_line_owner_also_gets_a_line_notice() {
    let rig = Rig::new().await;
    rig.link_line(rig.a, OWNER2, "Uowner2").await;
    rig.call(
        &discord_thread(ADMIN),
        &rig.alpha,
        SKILL_WRITE,
        create("x", "y"),
    )
    .await;
    rig.settle().await;
    assert_eq!(rig.line.sent().len(), 1, "{:?}", rig.line.sent());
    assert_eq!(rig.discord.sent().len(), 2);
}

#[tokio::test]
async fn failed_notices_leave_the_change_in_place() {
    let rig = Rig::with(true, false).await;
    let out = rig
        .call(
            &discord_thread(ADMIN),
            &rig.alpha,
            SKILL_WRITE,
            create("still", "applies"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body(&rig.alpha, "still").await.as_deref(),
        Some("applies")
    );
    assert_eq!(rig.revisions(&rig.alpha).await.len(), 1);
}

#[tokio::test]
async fn console_changes_send_no_notice() {
    // Store/console writes do not go through the notifier.
    let rig = Rig::new().await;
    rig.console_skill(&rig.alpha, "quiet", "q").await;
    rig.settle().await;
    assert!(rig.discord.sent().is_empty());
    assert!(rig.line.sent().is_empty());
}

#[tokio::test]
async fn other_tenant_owner_is_never_notified() {
    let rig = Rig::new().await;
    rig.call(
        &discord_thread(ADMIN),
        &rig.alpha,
        SKILL_WRITE,
        create("x", "y"),
    )
    .await;
    rig.settle().await;
    assert!(
        !rig.discord
            .sent()
            .iter()
            .any(|(t, _)| *t == dm_to(OTHER_OWNER))
    );
    let _ = rig.b;
}
