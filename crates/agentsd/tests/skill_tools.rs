//! skill-direct-apply 2.1 – 2.4 / 2.6: the agents' skill tools and which
//! runs get them, over the real store, directory and runner (fake model
//! provider, fake tool sandbox): members change skills at once, everyone
//! else is refused, the chat history leaves out where changes were made,
//! and revisions can be restored.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::prompt::SKILL_WRITE_TOOL;
use agents_agent_loop::registry::RETIRED_TOOLS;
use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing, SkillEdits,
};
use agents_core::agent::Effort;
use agents_core::channel::InboundRoute;
use agents_core::config::{PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::sandbox::NetworkMode;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{
    DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, ToolCategory, ToolContext, ToolOutput,
};
use agents_core::{AgentId, AgentSpec, ResourceLimits, RunId, TenantId, TenantRole};
use agents_store::{
    AgentDefinition, GroupRedeem, LineCodeKind, SecurityEvent, SecurityEventFilter,
    SecurityEventKind, SkillChangeActor, SkillChangeVia, SkillDraft, SkillEditMode, SkillRevision,
    SkillRevisionAction, SkillRevisionFilter, Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agentsd::runner::{AgentRunner, RunKind, RunnerDeps};
use agentsd::schedule_tools::ChatOrigin;
use agentsd::skill_tools::{
    ChatActor, ChatMember, ChatRefusal, HISTORY_DIFF_CHARS, LINE_GROUP_OWNER_ONLY, NOT_A_MEMBER,
    SKILL_HISTORY, SKILL_READ, SKILL_REVERT, SKILL_WRITE, SkillChangeNotices, change_summary,
    resolve_chat_actor, resolve_member,
};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use tokio::sync::watch;

const MODEL: &str = "claude-opus-5-5";
const GROUP: &str = "Cgroup-x";
const OWNER: &str = "oa";
const ADMIN: &str = "adm";
const OUTSIDER: &str = "stranger";
/// A LINE group member who has not linked an account.
const UNLINKED: &str = "line:Umember";
/// The owner's linked LINE account.
const OWNER_LINE: &str = "Uowner";
const EXCERPT: &str = "@OA 記住：說「老樣子」就是指 A 款 10 箱 SECRET-EXCERPT";

fn pricing() -> Pricing {
    Pricing::new(vec![PricingEntry {
        provider: ConfigProviderKind::Anthropic,
        model: MODEL.into(),
        input_per_mtok_micros: 4_000_000,
        output_per_mtok_micros: 20_000_000,
        cache_write_per_mtok_micros: 5_000_000,
        cache_read_per_mtok_micros: 200_000,
    }])
}

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: MODEL.into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: format!("You are {slug}."),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

/// A message in the LINE group by `requester`.
fn line_origin(requester: &str) -> ChatOrigin {
    ChatOrigin {
        requester: requester.into(),
        channel_kind: "line".into(),
        guild_id: None,
        channel_id: GROUP.into(),
        thread_id: GROUP.into(),
        route: InboundRoute::Bound,
        requester_name: Some("阿明".into()),
        source_excerpt: Some(EXCERPT.into()),
    }
}

/// A message in a Discord thread by `requester`.
fn discord_origin(requester: &str) -> ChatOrigin {
    ChatOrigin {
        requester: requester.into(),
        channel_kind: "discord".into(),
        guild_id: Some("guild-77".into()),
        channel_id: "chan-55".into(),
        thread_id: "thread-66".into(),
        route: InboundRoute::Bound,
        requester_name: Some("Ada".into()),
        source_excerpt: Some("remember: invoices use ISO dates".into()),
    }
}

/// The run used by tests that do not care who asked: the unlinked LINE
/// group member.
fn origin() -> ChatOrigin {
    line_origin(UNLINKED)
}

/// Records the changes the tools announced.
#[derive(Default)]
struct RecordingNotices(Mutex<Vec<(SkillRevision, ChatOrigin)>>);

#[async_trait]
impl SkillChangeNotices for RecordingNotices {
    async fn skill_changed(&self, _: &AgentSpec, revision: &SkillRevision, origin: &ChatOrigin) {
        self.0
            .lock()
            .unwrap()
            .push((revision.clone(), origin.clone()));
    }
}

struct Rig {
    dir: tempfile::TempDir,
    store: Store,
    runner: Arc<AgentRunner>,
    provider: FakeProvider,
    sandbox: FakeToolSandbox,
    notices: Arc<RecordingNotices>,
    _shutdown: watch::Sender<bool>,
    a: TenantId,
    b: TenantId,
    alpha: AgentSpec,
    beta: AgentSpec,
    other_alpha: AgentSpec,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let a = store.operator().create_tenant("A", OWNER).await.unwrap().id;
        let b = store.operator().create_tenant("B", "ob").await.unwrap().id;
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
        let other_alpha = directory.create(b, def("alpha")).await.unwrap();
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
            directory,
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
        let notices = Arc::new(RecordingNotices::default());
        runner.enable_skill_notices(notices.clone());
        Self {
            dir,
            store,
            runner,
            provider,
            sandbox,
            notices,
            _shutdown: shutdown,
            a,
            b,
            alpha,
            beta,
            other_alpha,
        }
    }

    /// An active skill of `agent`, created by an owner in the console.
    async fn skill(&self, agent: &AgentSpec, name: &str, description: &str, body: &str) {
        self.store
            .tenant(agent.tenant_id)
            .create_skill(
                agent.key,
                &SkillDraft::new(name, description, body),
                &SkillChangeActor::console(OWNER, None, TenantRole::Owner),
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
    }

    /// Links `line_user` to `member` of `tenant`.
    async fn link_line(&self, _tenant: TenantId, member: &str, line_user: &str) {
        let _now = Utc::now();
        agents_store::testing::bind_line(&self.store, member, line_user, "Owner LINE").await;
    }

    async fn tool_names(&self, agent: &AgentSpec, kind: &RunKind) -> Vec<String> {
        self.runner
            .tools_for(agent, kind)
            .await
            .iter()
            .map(|t| t.name().to_owned())
            .collect()
    }

    /// Calls the tool `name` of a chat run of `agent` started by `origin`.
    async fn call_as(
        &self,
        origin: &ChatOrigin,
        agent: &AgentSpec,
        name: &str,
        input: Value,
    ) -> ToolOutput {
        let tools = self
            .runner
            .tools_for(agent, &RunKind::Chat(origin.clone()))
            .await;
        let tool = tools
            .iter()
            .find(|t| t.name() == name)
            .unwrap_or_else(|| panic!("{name} offered"));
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
        let out = tool.call(&ctx, input).await.unwrap();
        assert!(!sandbox.started(), "skill tools never start the sandbox");
        out
    }

    /// Calls the tool `name` of a chat run of `agent` started by the
    /// unlinked LINE group member.
    async fn call(&self, agent: &AgentSpec, name: &str, input: Value) -> ToolOutput {
        self.call_as(&origin(), agent, name, input).await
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

    async fn security_events(&self) -> Vec<SecurityEvent> {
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

    fn notices(&self) -> Vec<(SkillRevision, ChatOrigin)> {
        self.notices.0.lock().unwrap().clone()
    }

    async fn body_of(&self, agent: &AgentSpec, name: &str) -> Option<String> {
        self.store
            .tenant(agent.tenant_id)
            .skill_by_name(agent.key, name)
            .await
            .unwrap()
            .map(|s| s.body)
    }
}

fn request_tools(req: &agents_model::MessagesRequest) -> Vec<String> {
    req.tools
        .iter()
        .map(|t| t["name"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn create(name: &str, description: &str, body: &str) -> Value {
    json!({"action": "create", "name": name, "description": description, "body": body})
}

/// The revision ids printed in a tool result (`revision_id N`), in order.
fn revision_ids(text: &str) -> Vec<i64> {
    text.split("revision_id ")
        .skip(1)
        .filter_map(|rest| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|n| n.parse().ok())
        })
        .collect()
}

const CHAT_TOOLS: [&str; 3] = [SKILL_WRITE, SKILL_HISTORY, SKILL_REVERT];

// ---- 2.1 resolve_member ----

#[tokio::test]
async fn resolve_member_maps_discord_ids_and_linked_line_accounts() {
    let rig = Rig::new().await;
    assert_eq!(
        resolve_member(&rig.store, rig.a, OWNER).await,
        Some(ChatMember {
            user_id: OWNER.into(),
            role: TenantRole::Owner
        })
    );
    assert_eq!(
        resolve_member(&rig.store, rig.a, ADMIN).await.unwrap().role,
        TenantRole::Admin
    );
    // Discord user who is not a member, and a member of another tenant.
    assert_eq!(resolve_member(&rig.store, rig.a, OUTSIDER).await, None);
    assert_eq!(resolve_member(&rig.store, rig.a, "ob").await, None);
    // LINE: unlinked is never a member; linked maps to the Discord id.
    assert_eq!(resolve_member(&rig.store, rig.a, UNLINKED).await, None);
    rig.link_line(rig.a, OWNER, OWNER_LINE).await;
    assert_eq!(
        resolve_member(&rig.store, rig.a, &format!("line:{OWNER_LINE}")).await,
        Some(ChatMember {
            user_id: OWNER.into(),
            role: TenantRole::Owner
        })
    );
    // A LINE account linked in another tenant does not count here.
    rig.link_line(rig.b, "ob", "Uother").await;
    assert_eq!(resolve_member(&rig.store, rig.a, "line:Uother").await, None);
    assert_eq!(resolve_member(&rig.store, rig.a, "line:").await, None);
}

/// Breaks the membership table under the store (spec agent-skills
/// 「成員查詢失敗」).
async fn break_members(rig: &Rig) {
    let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(rig.dir.path().join("agents.db"));
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE tenant_members RENAME TO tenant_members_gone")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
async fn failed_member_lookup_fails_closed() {
    // spec agent-skills「成員查詢失敗」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "kept", "When asked", "Original.")
        .await;
    break_members(&rig).await;
    assert_eq!(resolve_member(&rig.store, rig.a, OWNER).await, None);
    let out = rig
        .call_as(
            &discord_origin(OWNER),
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "update", "name": "kept", "body": "Changed."}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.contains("owner or admin"), "{}", out.content);
    assert_eq!(rig.body_of(&rig.alpha, "kept").await.unwrap(), "Original.");
    assert!(rig.notices().is_empty());
}

// ---- 2.2 skill_write ----

#[tokio::test]
async fn admin_in_discord_creates_a_skill_that_applies_at_once() {
    // spec agent-skills「admin 在 Discord 教 Agent」「聊天中的修改留下紀錄」
    let rig = Rig::new().await;
    let o = discord_origin(ADMIN);
    let out = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            create(
                "老樣子",
                "When a customer says the usual",
                "老樣子 = A 款 10 箱",
            ),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("in effect"), "{}", out.content);
    assert!(out.content.contains("Tell the user"), "{}", out.content);
    // Active everywhere at once.
    let index = rig
        .store
        .tenant(rig.a)
        .skill_index(rig.alpha.key)
        .await
        .unwrap();
    assert_eq!(index.len(), 1);
    assert_eq!(index[0].name, "老樣子");

    let revs = rig.revisions(&rig.alpha).await;
    assert_eq!(revs.len(), 1);
    let r = &revs[0];
    assert_eq!(r.action, SkillRevisionAction::Create);
    assert_eq!(r.actor_id, ADMIN);
    assert_eq!(r.actor_name.as_deref(), Some("Ada"));
    assert_eq!(r.actor_role, Some(TenantRole::Admin));
    assert_eq!(r.via, SkillChangeVia::Chat);
    let chat = r.chat.as_ref().unwrap();
    assert_eq!(chat.channel_kind, "discord");
    assert_eq!(chat.guild_id.as_deref(), Some("guild-77"));
    assert_eq!(chat.channel_id.as_deref(), Some("chan-55"));
    assert_eq!(chat.thread_id.as_deref(), Some("thread-66"));
    assert!(!chat.run_id.is_empty());
    assert_eq!(
        chat.source_excerpt.as_deref(),
        Some("remember: invoices use ISO dates")
    );
    assert!(
        revision_ids(&out.content).contains(&r.id.0),
        "{}",
        out.content
    );

    // Announced once, with the run's origin.
    let notices = rig.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0.id, r.id);
    assert_eq!(notices[0].1, o);

    // spec security-audit-log: metadata only, channel kind instead of IP.
    let events = rig.security_events().await;
    assert_eq!(events.len(), 1, "{events:?}");
    let e = &events[0];
    assert_eq!(e.kind, SecurityEventKind::SkillCreated);
    assert_eq!(e.tenant, Some(rig.a));
    assert_eq!(e.actor_user_id.as_deref(), Some(ADMIN));
    assert_eq!(e.subject.as_deref(), Some("老樣子"));
    assert_eq!(e.client_ip, None);
    assert_eq!(e.detail.agent.as_deref(), Some("alpha"));
    assert_eq!(e.detail.skill_via, Some(SkillChangeVia::Chat));
    assert_eq!(e.detail.channel_kind.as_deref(), Some("discord"));
    let dump = format!("{e:?}");
    assert!(!dump.contains("A 款"), "{dump}");
    assert!(!dump.contains("invoices use ISO"), "{dump}");
}

#[tokio::test]
async fn linked_line_owner_in_a_group_changes_a_skill() {
    // spec agent-skills「已連結 LINE 帳號的成員在群組中教」,
    // security-audit-log「透過聊天修改技能」
    let rig = Rig::new().await;
    rig.skill(
        &rig.alpha,
        "口語對照表",
        "When a customer uses shorthand",
        "老樣子 = A",
    )
    .await;
    rig.link_line(rig.a, OWNER, OWNER_LINE).await;
    let o = line_origin(&format!("line:{OWNER_LINE}"));
    let out = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "update", "name": "口語對照表", "body": "老樣子 = A 款 10 箱"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.unwrap(),
        "老樣子 = A 款 10 箱"
    );
    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.action, SkillRevisionAction::Update);
    assert_eq!(r.actor_id, OWNER, "the linked Discord id, not the LINE id");
    assert_eq!(r.actor_role, Some(TenantRole::Owner));
    assert_eq!(r.before.as_ref().unwrap().body, "老樣子 = A");
    let chat = r.chat.as_ref().unwrap();
    assert_eq!(chat.channel_kind, "line");
    assert_eq!(chat.channel_id.as_deref(), Some(GROUP));
    assert_eq!(chat.source_excerpt.as_deref(), Some(EXCERPT));
    let e = &rig.security_events().await[0];
    assert_eq!(e.kind, SecurityEventKind::SkillUpdated);
    assert_eq!(e.actor_user_id.as_deref(), Some(OWNER));
    assert_eq!(e.detail.channel_kind.as_deref(), Some("line"));
    assert!(!format!("{e:?}").contains("老樣子 ="), "{e:?}");
}

#[tokio::test]
async fn non_members_cannot_change_view_or_restore_skills() {
    // spec agent-skills「群組中未連結帳號的成員要求記住規則」「非成員仍可受益於技能」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "kept", "When asked", "Still here.")
        .await;
    let baseline = rig.revisions(&rig.alpha).await;
    // The LINE group (not claimed here: no mode, so owner only) gets the
    // group refusal (line-group-skill-edit-mode D4), Discord the member one.
    for (o, refusal) in [
        (line_origin(UNLINKED), LINE_GROUP_OWNER_ONLY),
        (discord_origin(OUTSIDER), NOT_A_MEMBER),
    ] {
        let names = rig.tool_names(&rig.alpha, &RunKind::Chat(o.clone())).await;
        for t in CHAT_TOOLS {
            assert!(
                names.iter().any(|n| n == t),
                "{t} offered to everyone: {names:?}"
            );
        }
        for (tool, input) in [
            (SKILL_WRITE, create("new", "d", "b")),
            (
                SKILL_WRITE,
                json!({"action": "update", "name": "kept", "body": "x"}),
            ),
            (SKILL_WRITE, json!({"action": "delete", "name": "kept"})),
            (SKILL_HISTORY, json!({})),
            (SKILL_HISTORY, json!({"name": "kept"})),
            (SKILL_REVERT, json!({"revision_id": baseline[0].id.0})),
        ] {
            let out = rig.call_as(&o, &rig.alpha, tool, input).await;
            assert!(out.is_error, "{tool}: {}", out.content);
            assert_eq!(out.content, refusal);
        }
        // Reading is not affected.
        let read = rig
            .call_as(&o, &rig.alpha, SKILL_READ, json!({"name": "kept"}))
            .await;
        assert!(read.content.contains("Still here."), "{}", read.content);
    }
    assert_eq!(rig.revisions(&rig.alpha).await.len(), baseline.len());
    assert_eq!(
        rig.body_of(&rig.alpha, "kept").await.unwrap(),
        "Still here."
    );
    assert!(rig.body_of(&rig.alpha, "new").await.is_none());
    assert!(rig.notices().is_empty());
    assert!(rig.security_events().await.is_empty());
}

#[tokio::test]
async fn deleting_a_skill_takes_it_out_at_once() {
    // spec agent-skills「刪除技能」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "出貨審核流程", "When shipping", "Check twice.")
        .await;
    let out = rig
        .call_as(
            &discord_origin(OWNER),
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "delete", "name": "出貨審核流程"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("deleted"), "{}", out.content);
    assert!(
        rig.store
            .tenant(rig.a)
            .skill_index(rig.alpha.key)
            .await
            .unwrap()
            .is_empty()
    );
    let read = rig
        .call(&rig.alpha, SKILL_READ, json!({"name": "出貨審核流程"}))
        .await;
    assert!(
        read.is_error && read.content.contains("not found"),
        "{}",
        read.content
    );
    assert_eq!(
        rig.revisions(&rig.alpha).await[0].action,
        SkillRevisionAction::Delete
    );
    assert_eq!(
        rig.security_events().await[0].kind,
        SecurityEventKind::SkillDeleted
    );
}

#[tokio::test]
async fn updating_or_deleting_a_missing_skill_is_an_error() {
    // spec agent-skills「修改不存在的技能」
    let rig = Rig::new().await;
    let o = discord_origin(OWNER);
    for input in [
        json!({"action": "update", "name": "nope", "body": "x"}),
        json!({"action": "delete", "name": "nope"}),
    ] {
        let out = rig.call_as(&o, &rig.alpha, SKILL_WRITE, input).await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("not found"), "{}", out.content);
    }
    assert!(rig.revisions(&rig.alpha).await.is_empty());
    assert!(rig.notices().is_empty());
}

#[tokio::test]
async fn update_keeps_the_name_and_cannot_rename() {
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "greeting", "When greeting", "Say hello.")
        .await;
    let o = discord_origin(ADMIN);
    let out = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "update", "name": "GREETING", "body": "Say good morning."}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let skill = rig
        .store
        .tenant(rig.a)
        .skill_by_name(rig.alpha.key, "greeting")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(skill.name, "greeting");
    assert_eq!(skill.description, "When greeting");
    assert_eq!(skill.body, "Say good morning.");
    // No field to rename with; nothing else to change is an error.
    for input in [
        json!({"action": "update", "name": "greeting", "new_name": "hello"}),
        json!({"action": "update", "name": "greeting"}),
    ] {
        let out = rig.call_as(&o, &rig.alpha, SKILL_WRITE, input).await;
        assert!(out.is_error, "{}", out.content);
    }
    assert_eq!(rig.revisions(&rig.alpha).await.len(), 2);
}

#[tokio::test]
async fn limits_and_duplicates_are_explained() {
    // spec agent-skills「內容過長」「技能數量已滿」
    let rig = Rig::new().await;
    let o = discord_origin(OWNER);
    let long = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            create("big", "d", &"x".repeat(8001)),
        )
        .await;
    assert!(long.is_error);
    assert!(long.content.contains("8000"), "{}", long.content);
    let missing = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "create", "name": "x", "body": "y"}),
        )
        .await;
    assert!(missing.is_error, "{}", missing.content);

    // context-editing D5: creating under a taken name updates that skill.
    rig.skill(&rig.alpha, "Taken", "d", "b").await;
    let dup = rig
        .call_as(&o, &rig.alpha, SKILL_WRITE, create("taken", "d", "b2"))
        .await;
    assert!(!dup.is_error, "{}", dup.content);
    assert!(dup.content.contains("already existed"), "{}", dup.content);
    assert_eq!(
        rig.body_of(&rig.alpha, "Taken").await.as_deref(),
        Some("b2")
    );

    for i in 1..20 {
        let out = rig
            .call_as(
                &o,
                &rig.alpha,
                SKILL_WRITE,
                create(&format!("s{i}"), "d", "b"),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
    }
    let full = rig
        .call_as(&o, &rig.alpha, SKILL_WRITE, create("one-more", "d", "b"))
        .await;
    assert!(full.is_error);
    assert!(full.content.contains("20"), "{}", full.content);
    assert!(rig.body_of(&rig.alpha, "one-more").await.is_none());
}

#[tokio::test]
async fn model_cannot_name_the_requester() {
    let rig = Rig::new().await;
    let mut input = create("x", "d", "b");
    input["requester"] = json!(OWNER);
    let out = rig.call(&rig.alpha, SKILL_WRITE, input).await;
    assert!(out.is_error, "{}", out.content);
    assert!(rig.revisions(&rig.alpha).await.is_empty());
}

#[tokio::test]
async fn skill_tools_only_touch_the_runs_own_agent() {
    // spec agent-runtime「技能工具只作用於自己的 Agent」
    let rig = Rig::new().await;
    rig.skill(&rig.beta, "beta-only", "d", "BETA").await;
    rig.skill(&rig.other_alpha, "other", "d", "OTHER").await;
    let o = discord_origin(OWNER);
    for name in ["beta-only", "other"] {
        let out = rig
            .call_as(
                &o,
                &rig.alpha,
                SKILL_WRITE,
                json!({"action": "delete", "name": name}),
            )
            .await;
        assert!(
            out.is_error && out.content.contains("not found"),
            "{}",
            out.content
        );
        let out = rig
            .call_as(&o, &rig.alpha, SKILL_HISTORY, json!({"name": name}))
            .await;
        assert!(out.is_error, "{}", out.content);
    }
    let foreign = rig.revisions(&rig.beta).await[0].id.0;
    let other = rig.revisions(&rig.other_alpha).await[0].id.0;
    for id in [foreign, other] {
        let out = rig
            .call_as(&o, &rig.alpha, SKILL_REVERT, json!({"revision_id": id}))
            .await;
        assert!(
            out.is_error && out.content.contains("not found"),
            "{}",
            out.content
        );
    }
    let out = rig.call_as(&o, &rig.alpha, SKILL_HISTORY, json!({})).await;
    assert!(!out.content.contains("beta-only"), "{}", out.content);
    assert!(!out.content.contains("OTHER"), "{}", out.content);
    assert_eq!(rig.body_of(&rig.beta, "beta-only").await.unwrap(), "BETA");
}

// ---- 2.3 skill_history ----

#[tokio::test]
async fn history_says_who_changed_what_but_not_where() {
    // spec agent-skills「問誰改的」, skill-direct-apply D5
    let rig = Rig::new().await;
    rig.link_line(rig.a, OWNER, OWNER_LINE).await;
    let line_owner = line_origin(&format!("line:{OWNER_LINE}"));
    let admin = discord_origin(ADMIN);
    rig.call_as(
        &line_owner,
        &rig.alpha,
        SKILL_WRITE,
        create("老樣子", "When a customer says the usual", "A 款 10 箱"),
    )
    .await;
    rig.call_as(
        &admin,
        &rig.alpha,
        SKILL_WRITE,
        json!({"action": "update", "name": "老樣子", "body": "A 款 12 箱"}),
    )
    .await;
    rig.call_as(
        &admin,
        &rig.alpha,
        SKILL_WRITE,
        json!({"action": "delete", "name": "老樣子"}),
    )
    .await;
    // Deleted skills still have their history.
    let out = rig
        .call_as(&admin, &rig.alpha, SKILL_HISTORY, json!({"name": "老樣子"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let text = &out.content;
    let revs = rig.revisions(&rig.alpha).await;
    assert_eq!(revs.len(), 3);
    assert_eq!(
        revision_ids(text),
        revs.iter().map(|r| r.id.0).collect::<Vec<_>>(),
        "{text}"
    );
    for needle in ["deleted", "updated", "created", "Ada", "阿明", "via chat"] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
    assert!(text.contains("- A 款 10 箱"), "{text}");
    assert!(text.contains("+ A 款 12 箱"), "{text}");
    for secret in [
        "SECRET-EXCERPT",
        GROUP,
        "guild-77",
        "chan-55",
        "thread-66",
        "invoices use ISO",
    ] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    // The agent-wide history, limited.
    let all = rig
        .call_as(&admin, &rig.alpha, SKILL_HISTORY, json!({"limit": 2}))
        .await;
    assert!(!all.is_error, "{}", all.content);
    assert_eq!(revision_ids(&all.content), vec![revs[0].id.0, revs[1].id.0]);
    assert!(!all.content.contains("SECRET-EXCERPT"), "{}", all.content);
    assert!(!all.content.contains(GROUP), "{}", all.content);
    // Unknown names.
    let none = rig
        .call_as(&admin, &rig.alpha, SKILL_HISTORY, json!({"name": "never"}))
        .await;
    assert!(none.is_error, "{}", none.content);
    // Reading history changes nothing and announces nothing.
    assert_eq!(rig.notices().len(), 3);
}

// ---- skill_revert ----

#[tokio::test]
async fn reverting_to_the_previous_version_in_chat() {
    // spec agent-skills「在聊天中改回上一版」「復原到上一版」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "When shorthand", "v1")
        .await;
    let admin = discord_origin(ADMIN);
    rig.call_as(
        &admin,
        &rig.alpha,
        SKILL_WRITE,
        json!({"action": "update", "name": "口語對照表", "body": "v2 broken"}),
    )
    .await;
    let revs = rig.revisions(&rig.alpha).await;
    let v1 = revs[1].id;
    let out = rig
        .call_as(
            &admin,
            &rig.alpha,
            SKILL_REVERT,
            json!({"revision_id": v1.0}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("restored"), "{}", out.content);
    assert_eq!(rig.body_of(&rig.alpha, "口語對照表").await.unwrap(), "v1");
    let revs = rig.revisions(&rig.alpha).await;
    assert_eq!(revs.len(), 3, "the broken change stays in the history");
    assert_eq!(revs[0].action, SkillRevisionAction::Restore);
    assert_eq!(revs[0].restored_from, Some(v1));
    assert_eq!(revs[0].via, SkillChangeVia::Chat);
    assert_eq!(revs[0].actor_id, ADMIN);
    let e = &rig.security_events().await[0];
    assert_eq!(e.kind, SecurityEventKind::SkillRestored);
    assert_eq!(e.detail.channel_kind.as_deref(), Some("discord"));
    assert_eq!(rig.notices().len(), 2);
    assert_eq!(rig.notices()[1].0.id, revs[0].id);
    // A numeric string works too.
    let out = rig
        .call_as(
            &admin,
            &rig.alpha,
            SKILL_REVERT,
            json!({"revision_id": revs[1].id.0.to_string()}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.unwrap(),
        "v2 broken"
    );
}

#[tokio::test]
async fn reverting_a_deleted_skill_and_refusing_bad_targets() {
    // spec agent-skills「還原已刪除的技能」「名稱衝突」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "出貨審核流程", "When shipping", "Check twice.")
        .await;
    let o = discord_origin(OWNER);
    rig.call_as(
        &o,
        &rig.alpha,
        SKILL_WRITE,
        json!({"action": "delete", "name": "出貨審核流程"}),
    )
    .await;
    let revs = rig.revisions(&rig.alpha).await;
    let (deletion, before) = (revs[0].id, revs[1].id);
    // The deletion itself has nothing to restore.
    let out = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_REVERT,
            json!({"revision_id": deletion.0}),
        )
        .await;
    assert!(
        out.is_error && out.content.contains("deletion"),
        "{}",
        out.content
    );
    // Name taken in the meantime.
    rig.skill(&rig.alpha, "出貨審核流程", "Another", "Other.")
        .await;
    let out = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_REVERT,
            json!({"revision_id": before.0}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("already have a skill"),
        "{}",
        out.content
    );
    assert_eq!(
        rig.body_of(&rig.alpha, "出貨審核流程").await.unwrap(),
        "Other."
    );
    // Once the name is free, the deleted skill comes back under its id.
    let other = rig
        .store
        .tenant(rig.a)
        .skill_by_name(rig.alpha.key, "出貨審核流程")
        .await
        .unwrap()
        .unwrap();
    rig.store
        .tenant(rig.a)
        .delete_skill(
            rig.alpha.key,
            other.id,
            &SkillChangeActor::console(OWNER, None, TenantRole::Owner),
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
    let out = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_REVERT,
            json!({"revision_id": before.0}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let back = rig
        .store
        .tenant(rig.a)
        .skill_by_name(rig.alpha.key, "出貨審核流程")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(back.body, "Check twice.");
    assert_eq!(back.id, revs[1].skill_id);
    // Bad ids.
    for bad in [json!(999_999), json!("abc")] {
        let out = rig
            .call_as(&o, &rig.alpha, SKILL_REVERT, json!({"revision_id": bad}))
            .await;
        assert!(out.is_error, "{}", out.content);
    }
}

// ---- 2.4 which runs get the tools ----

#[tokio::test]
async fn scheduled_runs_read_skills_but_cannot_change_them() {
    // spec agent-runtime「排程執行沒有技能修改工具」
    let rig = Rig::new().await;
    let chat = rig.tool_names(&rig.alpha, &RunKind::Chat(origin())).await;
    assert!(chat.iter().any(|n| n == SKILL_READ), "{chat:?}");
    for t in CHAT_TOOLS {
        assert!(chat.iter().any(|n| n == t), "{chat:?}");
    }
    let scheduled = rig.tool_names(&rig.alpha, &RunKind::Scheduled).await;
    assert!(scheduled.iter().any(|n| n == SKILL_READ), "{scheduled:?}");
    for t in CHAT_TOOLS {
        assert!(!scheduled.iter().any(|n| n == t), "{scheduled:?}");
    }
    assert!(!chat.iter().any(|n| n == "skill_propose"), "{chat:?}");
}

#[tokio::test]
async fn skill_tools_report_the_skills_category() {
    // spec agent-runtime「技能工具」
    let rig = Rig::new().await;
    let tools = rig
        .runner
        .tools_for(&rig.alpha, &RunKind::Chat(origin()))
        .await;
    for name in [SKILL_READ, SKILL_WRITE, SKILL_HISTORY, SKILL_REVERT] {
        let tool = tools.iter().find(|t| t.name() == name).unwrap();
        assert_eq!(tool.category(), ToolCategory::Skills, "{name}");
    }
}

#[tokio::test]
async fn turned_off_setting_removes_only_the_change_tools() {
    // spec agent-skills「設定關閉」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "kept", "When asked", "Still here.")
        .await;
    rig.store
        .tenant(rig.a)
        .set_chat_skill_edits_enabled(rig.alpha.key, false)
        .await
        .unwrap();
    let owner = RunKind::Chat(discord_origin(OWNER));
    let names = rig.tool_names(&rig.alpha, &owner).await;
    for t in CHAT_TOOLS {
        assert!(!names.iter().any(|n| n == t), "{names:?}");
    }
    assert!(names.iter().any(|n| n == SKILL_READ), "{names:?}");
    // Other agents keep theirs.
    let beta = rig.tool_names(&rig.beta, &owner).await;
    assert!(beta.iter().any(|n| n == SKILL_WRITE), "{beta:?}");

    // Through the runner: no change tools, the index is still loaded.
    rig.provider.push_response(text_response("ok"));
    rig.runner
        .run_as(
            &rig.alpha,
            ConversationTarget::Continue {
                channel_kind: "line".into(),
                conversation_key: GROUP.into(),
            },
            "remember this".into(),
            MessageContext::default(),
            owner.clone(),
        )
        .await;
    let req = &rig.provider.requests()[0];
    let tools = request_tools(req);
    for t in CHAT_TOOLS {
        assert!(!tools.iter().any(|n| n == t), "{tools:?}");
    }
    let system = serde_json::to_string(&req.system).unwrap();
    assert!(system.contains("# Skills"), "{system}");
    assert!(system.contains("kept: When asked"), "{system}");

    // Turned back on: offered again.
    rig.store
        .tenant(rig.a)
        .set_chat_skill_edits_enabled(rig.alpha.key, true)
        .await
        .unwrap();
    let names = rig.tool_names(&rig.alpha, &owner).await;
    assert!(names.iter().any(|n| n == SKILL_WRITE), "{names:?}");
}

#[tokio::test]
async fn system_prompt_follows_skill_changes_and_is_stable_between() {
    // spec agent-runtime「技能變更後」「prompt caching 不受影響」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "a-skill", "When A", "A").await;
    let target = || ConversationTarget::Continue {
        channel_kind: "line".into(),
        conversation_key: GROUP.into(),
    };
    for _ in 0..4 {
        rig.provider.push_response(text_response("ok"));
    }
    let kind = RunKind::Chat(discord_origin(OWNER));
    for _ in 0..2 {
        rig.runner
            .run_as(
                &rig.alpha,
                target(),
                "hi".into(),
                MessageContext::default(),
                kind.clone(),
            )
            .await;
    }
    rig.call_as(
        &discord_origin(OWNER),
        &rig.alpha,
        SKILL_WRITE,
        create("b-skill", "When B", "B"),
    )
    .await;
    for _ in 0..2 {
        rig.runner
            .run_as(
                &rig.alpha,
                target(),
                "hi".into(),
                MessageContext::default(),
                kind.clone(),
            )
            .await;
    }
    let reqs = rig.provider.requests();
    let sys: Vec<String> = reqs
        .iter()
        .map(|r| serde_json::to_string(&r.system).unwrap())
        .collect();
    assert_eq!(sys[0], sys[1]);
    assert_ne!(sys[1], sys[2]);
    assert!(sys[2].contains("b-skill: When B"), "{}", sys[2]);
    assert_eq!(sys[2], sys[3]);
}

// ---- skill_read ----

#[tokio::test]
async fn skill_read_returns_the_active_skill_ignoring_case() {
    // spec agent-skills「讀取技能全文」
    let rig = Rig::new().await;
    rig.skill(
        &rig.alpha,
        "口語對照表",
        "When a customer uses shorthand",
        "老樣子 = A 款 10 箱",
    )
    .await;
    rig.skill(
        &rig.alpha,
        "Invoice Format",
        "When writing an invoice",
        "Use ISO dates.",
    )
    .await;
    let out = rig
        .call(&rig.alpha, SKILL_READ, json!({"name": "口語對照表"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("老樣子 = A 款 10 箱"),
        "{}",
        out.content
    );
    assert!(out.content.contains("When a customer uses shorthand"));
    let out = rig
        .call(&rig.alpha, SKILL_READ, json!({"name": "  invoice FORMAT "}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("Use ISO dates."), "{}", out.content);
}

#[tokio::test]
async fn skill_read_only_sees_the_runs_own_agent() {
    // spec agent-skills「其他 Agent 看不到」, agent-runtime「技能工具只作用於自己的 Agent」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "secret-recipe", "When cooking", "salt")
        .await;
    for agent in [&rig.beta, &rig.other_alpha] {
        let out = rig
            .call(agent, SKILL_READ, json!({"name": "secret-recipe"}))
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("not found"), "{}", out.content);
        assert!(!out.content.contains("salt"));
    }
}

#[tokio::test]
async fn every_run_gets_its_own_agents_skill_index() {
    // spec agent-skills「有技能的 Agent」「排程執行也載入技能」「其他 Agent 看不到」
    let rig = Rig::new().await;
    rig.skill(
        &rig.alpha,
        "weekly-report",
        "When the user asks for the weekly report",
        "BODY-W",
    )
    .await;
    rig.skill(
        &rig.alpha,
        "invoice-format",
        "When writing an invoice",
        "BODY-I",
    )
    .await;
    for _ in 0..3 {
        rig.provider.push_response(text_response("ok"));
    }
    // A chat run, a run without a requester (the scheduler's kind), and a
    // run of another agent.
    rig.runner
        .run_as(
            &rig.alpha,
            ConversationTarget::Continue {
                channel_kind: "line".into(),
                conversation_key: GROUP.into(),
            },
            "hi".into(),
            MessageContext::default(),
            RunKind::Chat(origin()),
        )
        .await;
    rig.runner
        .run(
            &rig.alpha,
            ConversationTarget::New {
                channel_kind: "line".into(),
                conversation_key: "schedule:1".into(),
            },
            "daily".into(),
            MessageContext::default(),
        )
        .await;
    rig.runner
        .run(
            &rig.beta,
            ConversationTarget::New {
                channel_kind: "line".into(),
                conversation_key: "schedule:2".into(),
            },
            "daily".into(),
            MessageContext::default(),
        )
        .await;
    let reqs = rig.provider.requests();
    assert_eq!(reqs.len(), 3);
    for req in &reqs[..2] {
        let system = serde_json::to_string(&req.system).unwrap();
        // Sorted by name, without the bodies.
        let i = system
            .find("invoice-format: When writing an invoice")
            .unwrap();
        let w = system
            .find("weekly-report: When the user asks for the weekly report")
            .unwrap();
        assert!(i < w, "{system}");
        assert!(!system.contains("BODY-"), "{system}");
        assert!(request_tools(req).iter().any(|n| n == SKILL_READ));
    }
    assert!(!request_tools(&reqs[1]).iter().any(|n| n == SKILL_WRITE));
    let beta = serde_json::to_string(&reqs[2].system).unwrap();
    assert!(!beta.contains("# Skills"), "{beta}");
    assert!(!beta.contains("weekly-report"), "{beta}");
}

// ---- line-group-skill-edit-mode 2.1 – 2.4: LINE group modes ----

/// Another LINE group of tenant A.
const GROUP_H: &str = "Cgroup-h";
const GROUP_H_NAME: &str = "倉庫群組H";
const EXCERPT_H: &str = "@OA 口語對照表加上 B 款 SECRET-H-EXCERPT";

/// Claims `group` for tenant A (mode `owner_only`, the default).
async fn claim(rig: &Rig, group: &str, name: &str) {
    let now = Utc::now();
    let code = rig
        .store
        .tenant(rig.a)
        .create_line_code(LineCodeKind::Group, OWNER, now)
        .await
        .unwrap()
        .code;
    let r = rig
        .store
        .operator()
        .redeem_group_code(&code, group, name, 100, 10, now)
        .await
        .unwrap();
    assert!(matches!(r, GroupRedeem::Claimed { .. }), "{r:?}");
}

async fn set_mode(rig: &Rig, group: &str, mode: SkillEditMode) {
    assert!(
        rig.store
            .tenant(rig.a)
            .set_line_group_skill_edits(group, mode)
            .await
            .unwrap()
    );
}

/// A message in LINE group `group` by `requester` called `name`.
fn group_origin(group: &str, requester: &str, name: &str, excerpt: &str) -> ChatOrigin {
    ChatOrigin {
        requester: requester.into(),
        channel_kind: "line".into(),
        guild_id: None,
        channel_id: group.into(),
        thread_id: group.into(),
        route: InboundRoute::Bound,
        requester_name: Some(name.into()),
        source_excerpt: Some(excerpt.into()),
    }
}

/// The unlinked group member 小明 in [`GROUP`].
fn guest_origin() -> ChatOrigin {
    group_origin(GROUP, UNLINKED, "小明", EXCERPT)
}

/// Calls `name` among `tools` (one run's tools) as `agent`.
async fn call_in(
    rig: &Rig,
    tools: &[Arc<dyn agents_core::tool::Tool>],
    agent: &AgentSpec,
    name: &str,
    input: Value,
) -> ToolOutput {
    let tool = tools.iter().find(|t| t.name() == name).unwrap();
    let run_id = RunId::new();
    let sandbox = LazySandbox::new(
        Arc::new(rig.sandbox.clone()),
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
    tool.call(&ctx, input).await.unwrap()
}

#[tokio::test]
async fn auto_group_unlinked_member_changes_a_skill_as_a_guest() {
    // spec agent-skills「auto 群組中未連結帳號的人教 Agent」「非成員的修改留下紀錄」,
    // security-audit-log「auto 群組中非成員修改技能」
    let rig = Rig::new().await;
    claim(&rig, GROUP, "Family").await;
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    let o = guest_origin();
    assert_eq!(
        resolve_chat_actor(&rig.store, rig.a, &o).await,
        Ok(ChatActor::Guest {
            id: UNLINKED.into()
        })
    );
    let out = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            create(
                "老樣子",
                "When a customer says the usual",
                "老樣子 = A 款 10 箱",
            ),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("in effect"), "{}", out.content);
    assert_eq!(
        rig.body_of(&rig.alpha, "老樣子").await.as_deref(),
        Some("老樣子 = A 款 10 箱")
    );

    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.action, SkillRevisionAction::Create);
    assert_eq!(r.actor_id, UNLINKED);
    assert_eq!(r.actor_name.as_deref(), Some("小明"));
    assert_eq!(r.actor_role, None);
    assert_eq!(r.via, SkillChangeVia::Chat);
    let chat = r.chat.as_ref().unwrap();
    assert_eq!(chat.channel_kind, "line");
    assert_eq!(chat.channel_id.as_deref(), Some(GROUP));
    assert_eq!(chat.thread_id.as_deref(), Some(GROUP));
    assert!(!chat.run_id.is_empty());
    assert_eq!(chat.source_excerpt.as_deref(), Some(EXCERPT));

    // Announced (the notifier tells every owner).
    let notices = rig.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0.id, r.id);

    // 2.4: the security event names the LINE user, with channel kind line.
    let events = rig.security_events().await;
    assert_eq!(events.len(), 1, "{events:?}");
    let e = &events[0];
    assert_eq!(e.kind, SecurityEventKind::SkillCreated);
    assert_eq!(e.tenant, Some(rig.a));
    assert_eq!(e.actor_user_id.as_deref(), Some(UNLINKED));
    assert_eq!(e.subject.as_deref(), Some("老樣子"));
    assert_eq!(e.client_ip, None);
    assert_eq!(e.detail.agent.as_deref(), Some("alpha"));
    assert_eq!(e.detail.channel_kind.as_deref(), Some("line"));
    let dump = format!("{e:?}");
    assert!(!dump.contains("A 款"), "{dump}");
    assert!(!dump.contains("SECRET-EXCERPT"), "{dump}");
}

#[tokio::test]
async fn owner_only_group_refuses_the_unlinked_member_naming_the_console_setting() {
    // spec agent-skills「owner_only 群組中未連結帳號的人」「群組中未連結帳號的成員要求記住規則」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "kept", "When asked", "Still here.")
        .await;
    claim(&rig, GROUP, "Family").await;
    let baseline = rig.revisions(&rig.alpha).await;
    let o = guest_origin();
    assert_eq!(
        resolve_chat_actor(&rig.store, rig.a, &o).await,
        Err(ChatRefusal::LineGroupOwnerOnly)
    );
    for (tool, input) in [
        (SKILL_WRITE, create("new", "d", "b")),
        (
            SKILL_WRITE,
            json!({"action": "update", "name": "kept", "body": "x"}),
        ),
        (SKILL_HISTORY, json!({})),
        (SKILL_REVERT, json!({"revision_id": baseline[0].id.0})),
    ] {
        let out = rig.call_as(&o, &rig.alpha, tool, input).await;
        assert!(out.is_error, "{tool}: {}", out.content);
        assert_eq!(out.content, LINE_GROUP_OWNER_ONLY);
        assert!(out.content.contains("LINE page of the console"));
    }
    assert_eq!(rig.revisions(&rig.alpha).await.len(), baseline.len());
    assert_eq!(
        rig.body_of(&rig.alpha, "kept").await.unwrap(),
        "Still here."
    );
    assert!(rig.notices().is_empty());
    assert!(rig.security_events().await.is_empty());
}

#[tokio::test]
async fn owner_only_group_lets_only_a_linked_owner_change_skills() {
    // spec agent-skills「owner_only 群組中已連結的 owner」; D2: strictly the
    // owner role.
    let rig = Rig::new().await;
    claim(&rig, GROUP, "Family").await;
    rig.link_line(rig.a, OWNER, OWNER_LINE).await;
    let o = group_origin(GROUP, &format!("line:{OWNER_LINE}"), "老闆", EXCERPT);
    let out = rig
        .call_as(&o, &rig.alpha, SKILL_WRITE, create("x", "When x", "X"))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.actor_id, OWNER);
    assert_eq!(r.actor_role, Some(TenantRole::Owner));

    // A second owner links LINE, then is demoted to admin: refused here.
    rig.store
        .tenant(rig.a)
        .add_member("o2", TenantRole::Owner)
        .await
        .unwrap();
    rig.link_line(rig.a, "o2", "Uo2").await;
    rig.store
        .tenant(rig.a)
        .set_member_role("o2", TenantRole::Admin)
        .await
        .unwrap();
    let admin = group_origin(GROUP, "line:Uo2", "前老闆", EXCERPT);
    assert_eq!(
        resolve_chat_actor(&rig.store, rig.a, &admin).await,
        Err(ChatRefusal::LineGroupOwnerOnly)
    );
    let out = rig
        .call_as(&admin, &rig.alpha, SKILL_WRITE, create("y", "When y", "Y"))
        .await;
    assert_eq!(out.content, LINE_GROUP_OWNER_ONLY);
    // In an auto group the linked admin keeps the admin role.
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    let out = rig
        .call_as(&admin, &rig.alpha, SKILL_WRITE, create("y", "When y", "Y"))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.actor_id, "o2");
    assert_eq!(r.actor_role, Some(TenantRole::Admin));
}

#[tokio::test]
async fn auto_group_keeps_a_linked_owner_an_owner() {
    // D2: a linked owner in an auto group is not demoted to a guest.
    let rig = Rig::new().await;
    claim(&rig, GROUP, "Family").await;
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    rig.link_line(rig.a, OWNER, OWNER_LINE).await;
    let o = group_origin(GROUP, &format!("line:{OWNER_LINE}"), "老闆", EXCERPT);
    let out = rig
        .call_as(&o, &rig.alpha, SKILL_WRITE, create("x", "When x", "X"))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.actor_id, OWNER);
    assert_eq!(r.actor_role, Some(TenantRole::Owner));
    assert_eq!(
        rig.security_events().await[0].actor_user_id.as_deref(),
        Some(OWNER)
    );
}

#[tokio::test]
async fn auto_group_accepts_an_unidentified_line_user_as_a_guest() {
    // D2: `line:unknown` is allowed in an auto group and recorded as such.
    let rig = Rig::new().await;
    claim(&rig, GROUP, "Family").await;
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    let o = group_origin(GROUP, "line:unknown", "Unknown user", EXCERPT);
    let out = rig
        .call_as(&o, &rig.alpha, SKILL_WRITE, create("x", "When x", "X"))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.actor_id, "line:unknown");
    assert_eq!(r.actor_role, None);
}

#[tokio::test]
async fn auto_group_guest_reverts_to_the_previous_version() {
    // spec agent-skills「auto 群組中的復原」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "When shorthand", "老樣子 = A")
        .await;
    claim(&rig, GROUP, "Family").await;
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    let o = guest_origin();
    let out = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "update", "name": "口語對照表", "body": "老樣子 = B"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let history = rig
        .call_as(&o, &rig.alpha, SKILL_HISTORY, json!({"name": "口語對照表"}))
        .await;
    assert!(!history.is_error, "{}", history.content);
    let ids = revision_ids(&history.content);
    assert_eq!(ids.len(), 2, "{}", history.content);
    let out = rig
        .call_as(&o, &rig.alpha, SKILL_REVERT, json!({"revision_id": ids[1]}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.unwrap(),
        "老樣子 = A"
    );
    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.action, SkillRevisionAction::Restore);
    assert_eq!(r.actor_id, UNLINKED);
    assert_eq!(r.actor_role, None);
    let events = rig.security_events().await;
    let restored = events
        .iter()
        .find(|e| e.kind == SecurityEventKind::SkillRestored)
        .unwrap();
    assert_eq!(restored.actor_user_id.as_deref(), Some(UNLINKED));
    assert_eq!(restored.detail.channel_kind.as_deref(), Some("line"));
}

#[tokio::test]
async fn mode_is_read_on_every_call_of_a_running_run() {
    // spec agent-skills「模式在執行途中被切換」
    let rig = Rig::new().await;
    claim(&rig, GROUP, "Family").await;
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    // One run's tools, built while the group is auto.
    let tools = rig
        .runner
        .tools_for(&rig.alpha, &RunKind::Chat(guest_origin()))
        .await;
    let first = call_in(
        &rig,
        &tools,
        &rig.alpha,
        SKILL_WRITE,
        create("a", "When a", "A"),
    )
    .await;
    assert!(!first.is_error, "{}", first.content);
    set_mode(&rig, GROUP, SkillEditMode::OwnerOnly).await;
    let second = call_in(
        &rig,
        &tools,
        &rig.alpha,
        SKILL_WRITE,
        create("b", "When b", "B"),
    )
    .await;
    assert_eq!(second.content, LINE_GROUP_OWNER_ONLY);
    assert!(rig.body_of(&rig.alpha, "b").await.is_none());
    // And back.
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    let third = call_in(
        &rig,
        &tools,
        &rig.alpha,
        SKILL_WRITE,
        create("b", "When b", "B"),
    )
    .await;
    assert!(!third.is_error, "{}", third.content);
}

#[tokio::test]
async fn failed_mode_read_counts_as_owner_only() {
    // spec agent-skills「讀取模式失敗」
    let rig = Rig::new().await;
    claim(&rig, GROUP, "Family").await;
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    rig.link_line(rig.a, OWNER, OWNER_LINE).await;
    let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(rig.dir.path().join("agents.db"));
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE line_group_claims RENAME TO line_group_claims_gone")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert!(
        rig.store
            .tenant(rig.a)
            .line_group_skill_edits(GROUP)
            .await
            .is_err()
    );
    let out = rig
        .call_as(
            &guest_origin(),
            &rig.alpha,
            SKILL_WRITE,
            create("x", "When x", "X"),
        )
        .await;
    assert_eq!(out.content, LINE_GROUP_OWNER_ONLY);
    assert!(rig.revisions(&rig.alpha).await.is_empty());
    // The linked owner still may.
    let o = group_origin(GROUP, &format!("line:{OWNER_LINE}"), "老闆", EXCERPT);
    let out = rig
        .call_as(&o, &rig.alpha, SKILL_WRITE, create("x", "When x", "X"))
        .await;
    assert!(!out.is_error, "{}", out.content);
}

#[tokio::test]
async fn unclaimed_or_foreign_group_counts_as_owner_only() {
    // D2: a group the tenant does not hold has no mode: owner only, even
    // when another tenant set it to auto.
    let rig = Rig::new().await;
    let now = Utc::now();
    let code = rig
        .store
        .tenant(rig.b)
        .create_line_code(LineCodeKind::Group, "ob", now)
        .await
        .unwrap()
        .code;
    rig.store
        .operator()
        .redeem_group_code(&code, GROUP_H, "B group", 100, 10, now)
        .await
        .unwrap();
    assert!(
        rig.store
            .tenant(rig.b)
            .set_line_group_skill_edits(GROUP_H, SkillEditMode::Auto)
            .await
            .unwrap()
    );
    for group in [GROUP, GROUP_H] {
        let o = group_origin(group, UNLINKED, "小明", EXCERPT);
        assert_eq!(
            resolve_chat_actor(&rig.store, rig.a, &o).await,
            Err(ChatRefusal::LineGroupOwnerOnly),
            "{group}"
        );
    }
}

#[tokio::test]
async fn discord_and_direct_messages_ignore_group_modes() {
    // spec agent-skills「Discord 中的非成員」: still NOT_A_MEMBER, even when
    // the tenant has an auto LINE group; LINE 1:1 chats are unchanged.
    let rig = Rig::new().await;
    claim(&rig, GROUP, "Family").await;
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    let out = rig
        .call_as(
            &discord_origin(OUTSIDER),
            &rig.alpha,
            SKILL_WRITE,
            create("x", "When x", "X"),
        )
        .await;
    assert_eq!(out.content, NOT_A_MEMBER);
    assert_eq!(
        resolve_chat_actor(&rig.store, rig.a, &discord_origin(OUTSIDER)).await,
        Err(ChatRefusal::NotAMember)
    );
    // A Discord channel whose id happens to equal the group id.
    let mut odd = discord_origin(OUTSIDER);
    odd.channel_id = GROUP.into();
    assert_eq!(
        resolve_chat_actor(&rig.store, rig.a, &odd).await,
        Err(ChatRefusal::NotAMember)
    );
    // A LINE 1:1 chat (owner direct route) is resolved as a member.
    let mut dm = group_origin(GROUP, OWNER, "老闆", EXCERPT);
    dm.route = InboundRoute::OwnerDirect;
    assert_eq!(
        resolve_chat_actor(&rig.store, rig.a, &dm).await,
        Ok(ChatActor::Member(ChatMember {
            user_id: OWNER.into(),
            role: TenantRole::Owner
        }))
    );
    dm.requester = OUTSIDER.into();
    assert_eq!(
        resolve_chat_actor(&rig.store, rig.a, &dm).await,
        Err(ChatRefusal::NotAMember)
    );
    // Discord members are unaffected.
    assert!(matches!(
        resolve_chat_actor(&rig.store, rig.a, &discord_origin(ADMIN)).await,
        Ok(ChatActor::Member(ChatMember {
            role: TenantRole::Admin,
            ..
        }))
    ));
}

#[tokio::test]
async fn auto_group_history_shows_guests_but_not_other_groups() {
    // spec agent-skills「auto 群組查詢歷史不外流其他群組」, 2.3
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "When shorthand", "老樣子 = A")
        .await;
    claim(&rig, GROUP, "Family").await;
    claim(&rig, GROUP_H, GROUP_H_NAME).await;
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    set_mode(&rig, GROUP_H, SkillEditMode::Auto).await;
    // A guest of group H changes the skill first, then a guest of G.
    let h = group_origin(GROUP_H, "line:Uhmember", "小華", EXCERPT_H);
    let out = rig
        .call_as(
            &h,
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "update", "name": "口語對照表", "body": "老樣子 = A\n加 B 款"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);

    let g = guest_origin();
    for input in [json!({"name": "口語對照表"}), json!({})] {
        let out = rig.call_as(&g, &rig.alpha, SKILL_HISTORY, input).await;
        assert!(!out.is_error, "{}", out.content);
        let text = &out.content;
        assert!(
            text.contains("by 小華 (group member, not a workspace member)"),
            "{text}"
        );
        assert!(text.contains("via chat"), "{text}");
        assert!(text.contains("+ 加 B 款"), "{text}");
        for leak in [
            GROUP_H,
            GROUP_H_NAME,
            "SECRET-H-EXCERPT",
            "Uhmember",
            "line:",
        ] {
            assert!(!text.contains(leak), "{leak}: {text}");
        }
        // The console baseline by the owner is not marked as a guest.
        assert!(!text.contains("(unknown) (group member"), "{text}");
    }
}

#[tokio::test]
async fn auto_group_without_the_agent_switch_offers_no_change_tools() {
    // spec agent-skills「Agent 總開關關閉」
    let rig = Rig::new().await;
    claim(&rig, GROUP, "Family").await;
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    rig.store
        .tenant(rig.a)
        .set_chat_skill_edits_enabled(rig.alpha.key, false)
        .await
        .unwrap();
    let names = rig
        .tool_names(&rig.alpha, &RunKind::Chat(guest_origin()))
        .await;
    for t in CHAT_TOOLS {
        assert!(!names.iter().any(|n| n == t), "{names:?}");
    }
    assert!(names.iter().any(|n| n == SKILL_READ), "{names:?}");
}

// ---- line-group-skill-edit-mode 3.1 / 3.2 through the runner ----

#[test]
fn retired_tools_point_to_tools_agentsd_offers() {
    // tasks 3.1: every replacement is a tool agentsd actually offers.
    let offered = [SKILL_READ, SKILL_WRITE, SKILL_HISTORY, SKILL_REVERT];
    assert!(!RETIRED_TOOLS.is_empty());
    for t in RETIRED_TOOLS {
        if let Some(replacement) = t.replacement {
            assert!(offered.contains(&replacement), "{}: {replacement}", t.name);
        }
        assert!(!offered.contains(&t.name), "{} is retired", t.name);
    }
    // The loop's prompt follows the same tool name.
    assert_eq!(SKILL_WRITE_TOOL, SKILL_WRITE);
}

#[tokio::test]
async fn retired_replacements_are_in_a_full_chat_runs_tools() {
    // tasks 3.1, checked against the runner's real tool list.
    let rig = Rig::new().await;
    let names = rig
        .tool_names(&rig.alpha, &RunKind::Chat(discord_origin(OWNER)))
        .await;
    for t in RETIRED_TOOLS {
        assert!(!names.iter().any(|n| n == t.name), "{names:?}");
        if let Some(replacement) = t.replacement {
            assert!(names.iter().any(|n| n == replacement), "{names:?}");
        }
    }
}

/// Runs `agent` once with the model calling `skill_propose`, returns the
/// tool result text sent back to the model.
async fn retired_call_result(rig: &Rig, agent: &AgentSpec, kind: RunKind) -> String {
    let before = rig.provider.requests().len();
    rig.provider.push_response(tool_use_response(&[(
        "call-1",
        "skill_propose",
        json!({"name": "x", "description": "d", "body": "b"}),
    )]));
    rig.provider.push_response(text_response("ok"));
    rig.runner
        .run_as(
            agent,
            ConversationTarget::Continue {
                channel_kind: "line".into(),
                conversation_key: GROUP.into(),
            },
            "remember x".into(),
            MessageContext::default(),
            kind,
        )
        .await;
    let reqs = rig.provider.requests();
    assert_eq!(reqs.len(), before + 2);
    serde_json::to_string(reqs[before + 1].messages.last().unwrap()).unwrap()
}

#[tokio::test]
async fn calling_the_retired_proposal_tool_points_to_skill_write() {
    // spec agent-runtime「呼叫已退役的技能提案工具」「已退役工具且沒有替代工具」
    let rig = Rig::new().await;
    let with = retired_call_result(&rig, &rig.alpha, RunKind::Chat(discord_origin(OWNER))).await;
    assert!(
        with.contains("tool not found: skill_propose. This tool was retired"),
        "{with}"
    );
    assert!(with.contains("use skill_write"), "{with}");
    assert!(with.contains("\"is_error\":true"), "{with}");

    rig.store
        .tenant(rig.a)
        .set_chat_skill_edits_enabled(rig.beta.key, false)
        .await
        .unwrap();
    let without = retired_call_result(&rig, &rig.beta, RunKind::Chat(discord_origin(OWNER))).await;
    assert!(
        without.contains("you cannot change skills in this conversation"),
        "{without}"
    );
    assert!(!without.contains("use skill_write"), "{without}");
    assert!(rig.revisions(&rig.alpha).await.is_empty());
    assert!(rig.revisions(&rig.beta).await.is_empty());
}

#[tokio::test]
async fn skills_section_follows_the_offered_change_tools() {
    // spec agent-skills「沒有技能但可以修改」「沒有技能也不能修改」, D6
    let rig = Rig::new().await;
    let target = || ConversationTarget::Continue {
        channel_kind: "line".into(),
        conversation_key: GROUP.into(),
    };
    for _ in 0..4 {
        rig.provider.push_response(text_response("ok"));
    }
    let chat = RunKind::Chat(discord_origin(OWNER));
    // 0: chat, no skills, change tools offered.
    rig.runner
        .run_as(
            &rig.alpha,
            target(),
            "hi".into(),
            MessageContext::default(),
            chat.clone(),
        )
        .await;
    // 1: the same again (byte-identical).
    rig.runner
        .run_as(
            &rig.alpha,
            target(),
            "hi".into(),
            MessageContext::default(),
            chat.clone(),
        )
        .await;
    // 2: a scheduled run, no skills: no section.
    rig.runner
        .run(
            &rig.alpha,
            ConversationTarget::New {
                channel_kind: "line".into(),
                conversation_key: "schedule:1".into(),
            },
            "daily".into(),
            MessageContext::default(),
        )
        .await;
    // 3: chat with the switch off, no skills: no section.
    rig.store
        .tenant(rig.a)
        .set_chat_skill_edits_enabled(rig.alpha.key, false)
        .await
        .unwrap();
    rig.runner
        .run_as(
            &rig.alpha,
            target(),
            "hi".into(),
            MessageContext::default(),
            chat.clone(),
        )
        .await;
    let reqs = rig.provider.requests();
    let sys: Vec<String> = reqs
        .iter()
        .map(|r| serde_json::to_string(&r.system).unwrap())
        .collect();
    assert!(
        sys[0].contains("# Skills\\nYou have no skills yet."),
        "{}",
        sys[0]
    );
    assert!(
        sys[0].contains("no proposal or approval step"),
        "{}",
        sys[0]
    );
    assert!(request_tools(&reqs[0]).iter().any(|n| n == SKILL_WRITE));
    assert_eq!(sys[0], sys[1]);
    for s in &sys[2..] {
        assert!(!s.contains("# Skills"), "{s}");
        assert!(!s.contains("proposal"), "{s}");
    }
    assert_eq!(sys[2], sys[3]);
    // With skills and the tools: the index plus the apply-at-once line.
    rig.store
        .tenant(rig.a)
        .set_chat_skill_edits_enabled(rig.alpha.key, true)
        .await
        .unwrap();
    rig.skill(&rig.alpha, "a-skill", "When A", "A").await;
    rig.provider.push_response(text_response("ok"));
    rig.runner
        .run_as(
            &rig.alpha,
            target(),
            "hi".into(),
            MessageContext::default(),
            chat,
        )
        .await;
    let last = serde_json::to_string(&rig.provider.requests()[4].system).unwrap();
    assert!(last.contains("a-skill: When A"), "{last}");
    assert!(last.contains("no proposal or approval step"), "{last}");
    assert!(!last.contains("You have no skills yet"), "{last}");
}

// ---- context-editing 3.1: the [context] note on skill changes ----

const NOTE: &str = "skill changes:";

/// The `[context]` text of the newest user message of `req`.
fn context_line(req: &agents_model::MessagesRequest) -> String {
    let msg = req
        .messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .expect("a user message");
    msg["content"][0]["text"].as_str().unwrap().to_owned()
}

/// Runs `agent` once as a run of `kind` in LINE conversation
/// `conversation` and returns the request the model got.
async fn run_once(
    rig: &Rig,
    agent: &AgentSpec,
    kind: RunKind,
    conversation: &str,
) -> agents_model::MessagesRequest {
    rig.provider.push_response(text_response("ok"));
    let before = rig.provider.requests().len();
    rig.runner
        .run_as(
            agent,
            ConversationTarget::Continue {
                channel_kind: "line".into(),
                conversation_key: conversation.into(),
            },
            "remember this".into(),
            MessageContext {
                user_name: Some("someone".into()),
                ..MessageContext::default()
            },
            kind,
        )
        .await;
    let reqs = rig.provider.requests();
    assert_eq!(reqs.len(), before + 1, "one model call");
    reqs[before].clone()
}

#[tokio::test]
async fn context_notes_whether_the_sender_may_change_skills() {
    // spec agent-skills「不能修改的發話者」「可以修改的發話者」「排程執行」
    let rig = Rig::new().await;
    claim(&rig, GROUP, "Family").await;

    // owner_only group, unlinked member: not allowed, naming the console's
    // LINE page.
    let owner_only =
        context_line(&run_once(&rig, &rig.alpha, RunKind::Chat(guest_origin()), "c1").await);
    assert!(
        owner_only.ends_with(SkillEdits::NotAllowedLineGroupOwnerOnly.context_note()),
        "{owner_only}"
    );
    assert!(
        owner_only.contains("not allowed for this sender"),
        "{owner_only}"
    );
    assert!(
        owner_only.contains("LINE page of the console"),
        "{owner_only}"
    );

    // auto group: anyone may.
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    let auto = context_line(&run_once(&rig, &rig.alpha, RunKind::Chat(guest_origin()), "c2").await);
    assert!(auto.ends_with(SkillEdits::Allowed.context_note()), "{auto}");

    // Discord: members only.
    let admin =
        context_line(&run_once(&rig, &rig.alpha, RunKind::Chat(discord_origin(ADMIN)), "c3").await);
    assert!(
        admin.ends_with(SkillEdits::Allowed.context_note()),
        "{admin}"
    );
    let outsider = context_line(
        &run_once(
            &rig,
            &rig.alpha,
            RunKind::Chat(discord_origin(OUTSIDER)),
            "c4",
        )
        .await,
    );
    assert!(
        outsider.ends_with(SkillEdits::NotAllowed.context_note()),
        "{outsider}"
    );
    assert!(!outsider.contains("LINE page"), "{outsider}");

    // Scheduled runs: no note.
    let scheduled = context_line(&run_once(&rig, &rig.alpha, RunKind::Scheduled, "c5").await);
    assert!(!scheduled.contains(NOTE), "{scheduled}");

    // Skill edits in chat turned off: no change tools, no note.
    rig.store
        .tenant(rig.a)
        .set_chat_skill_edits_enabled(rig.alpha.key, false)
        .await
        .unwrap();
    let off =
        context_line(&run_once(&rig, &rig.alpha, RunKind::Chat(discord_origin(OWNER)), "c6").await);
    assert!(!off.contains(NOTE), "{off}");
}

#[tokio::test]
async fn alternating_senders_keep_tools_and_system_prompt_identical() {
    // spec agent-skills「發話者交替不影響工具清單」, context-editing D4
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "When shorthand", "老樣子 = A")
        .await;
    claim(&rig, GROUP, "Family").await;
    rig.link_line(rig.a, OWNER, OWNER_LINE).await;
    let owner = group_origin(GROUP, &format!("line:{OWNER_LINE}"), "老闆", EXCERPT);
    let senders = [guest_origin(), owner.clone(), guest_origin(), owner];
    let mut reqs = Vec::new();
    for o in senders {
        reqs.push(run_once(&rig, &rig.alpha, RunKind::Chat(o), GROUP).await);
    }
    let tools: Vec<String> = reqs
        .iter()
        .map(|r| serde_json::to_string(&r.tools).unwrap())
        .collect();
    let system: Vec<String> = reqs
        .iter()
        .map(|r| serde_json::to_string(&r.system).unwrap())
        .collect();
    for i in 1..reqs.len() {
        assert_eq!(tools[0], tools[i], "tools of request {i}");
        assert_eq!(system[0], system[i], "system prompt of request {i}");
    }
    assert!(request_tools(&reqs[0]).iter().any(|n| n == SKILL_WRITE));
    let notes: Vec<String> = reqs.iter().map(context_line).collect();
    assert!(notes[0].ends_with(SkillEdits::NotAllowedLineGroupOwnerOnly.context_note()));
    assert!(notes[1].ends_with(SkillEdits::Allowed.context_note()));
    assert!(notes[2].ends_with(SkillEdits::NotAllowedLineGroupOwnerOnly.context_note()));
    assert!(notes[3].ends_with(SkillEdits::Allowed.context_note()));
    // The note is stored with the message: the last request replays the
    // first message's note unchanged.
    let replayed = serde_json::to_string(&reqs[3].messages).unwrap();
    assert!(
        replayed.contains(&serde_json::to_string(&notes[0]).unwrap()),
        "{replayed}"
    );
}

#[tokio::test]
async fn the_tool_decides_again_when_the_mode_changed_after_the_note() {
    // spec agent-skills「註明與呼叫時不一致」
    let rig = Rig::new().await;
    claim(&rig, GROUP, "Family").await;
    set_mode(&rig, GROUP, SkillEditMode::Auto).await;
    let note =
        context_line(&run_once(&rig, &rig.alpha, RunKind::Chat(guest_origin()), GROUP).await);
    assert!(note.ends_with(SkillEdits::Allowed.context_note()), "{note}");
    set_mode(&rig, GROUP, SkillEditMode::OwnerOnly).await;
    let out = rig
        .call_as(
            &guest_origin(),
            &rig.alpha,
            SKILL_WRITE,
            create("x", "When x", "X"),
        )
        .await;
    assert_eq!(out.content, LINE_GROUP_OWNER_ONLY);
    assert!(rig.body_of(&rig.alpha, "x").await.is_none());
}

// ---- context-editing 3.2: create under a taken name updates ----

#[tokio::test]
async fn create_with_an_active_name_updates_that_skill() {
    // spec agent-skills「撞名改為更新」, context-editing D5
    let rig = Rig::new().await;
    rig.skill(
        &rig.alpha,
        "樣品世界訂單轉系統A1",
        "When converting 樣品世界 orders",
        "欄位 A = 品號\n欄位 B = 數量",
    )
    .await;
    let o = discord_origin(ADMIN);
    let out = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            create(
                "樣品世界訂單轉系統A1",
                "When converting 樣品世界 orders to 系統 A1",
                "欄位 A = 品號\n欄位 B = 箱數",
            ),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content
            .contains("Skill \"樣品世界訂單轉系統A1\" already existed and was updated"),
        "{}",
        out.content
    );
    assert!(out.content.contains("- 欄位 B = 數量"), "{}", out.content);
    assert!(out.content.contains("+ 欄位 B = 箱數"), "{}", out.content);
    assert!(!out.content.contains("欄位 A"), "{}", out.content);

    let index = rig
        .store
        .tenant(rig.a)
        .skill_index(rig.alpha.key)
        .await
        .unwrap();
    assert_eq!(index.len(), 1);
    assert_eq!(
        index[0].description,
        "When converting 樣品世界 orders to 系統 A1"
    );
    assert_eq!(
        rig.body_of(&rig.alpha, "樣品世界訂單轉系統A1")
            .await
            .as_deref(),
        Some("欄位 A = 品號\n欄位 B = 箱數")
    );
    let revs = rig.revisions(&rig.alpha).await;
    assert_eq!(revs.len(), 2);
    let latest = revs
        .iter()
        .find(|r| r.actor_id == ADMIN)
        .expect("the chat revision");
    assert_eq!(latest.action, SkillRevisionAction::Update);
    assert!(revision_ids(&out.content).contains(&latest.id.0));
    // Owners are told, and the security log says update.
    let notices = rig.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0.action, SkillRevisionAction::Update);
    let events = rig.security_events().await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].kind, SecurityEventKind::SkillUpdated);
}

#[tokio::test]
async fn create_ignores_case_and_keeps_the_original_name() {
    // spec agent-skills「名稱大小寫不同」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "Order Rules", "When ordering", "v1")
        .await;
    let out = rig
        .call_as(
            &discord_origin(OWNER),
            &rig.alpha,
            SKILL_WRITE,
            create("order rules", "When ordering", "v2"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content
            .contains("Skill \"Order Rules\" already existed and was updated"),
        "{}",
        out.content
    );
    let skill = rig
        .store
        .tenant(rig.a)
        .skill_by_name(rig.alpha.key, "ORDER RULES")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(skill.name, "Order Rules");
    assert_eq!(skill.body, "v2");
    assert_eq!(
        rig.store
            .tenant(rig.a)
            .skill_index(rig.alpha.key)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn create_after_deletion_creates_a_new_skill() {
    // spec agent-skills「已刪除的同名技能」
    let rig = Rig::new().await;
    let o = discord_origin(OWNER);
    for input in [
        create("出貨審核流程", "When shipping", "v1"),
        json!({"action": "delete", "name": "出貨審核流程"}),
    ] {
        let out = rig.call_as(&o, &rig.alpha, SKILL_WRITE, input).await;
        assert!(!out.is_error, "{}", out.content);
    }
    let out = rig
        .call_as(
            &o,
            &rig.alpha,
            SKILL_WRITE,
            create("出貨審核流程", "When shipping", "v2"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("Skill \"出貨審核流程\" created"),
        "{}",
        out.content
    );
    assert!(!out.content.contains("already existed"), "{}", out.content);
    let mut actions: Vec<SkillRevisionAction> = rig
        .revisions(&rig.alpha)
        .await
        .iter()
        .map(|r| r.action)
        .collect();
    actions.sort_by_key(|a| a.as_str());
    let mut expected = vec![
        SkillRevisionAction::Create,
        SkillRevisionAction::Create,
        SkillRevisionAction::Delete,
    ];
    expected.sort_by_key(|a| a.as_str());
    assert_eq!(actions, expected);
    assert_eq!(
        rig.body_of(&rig.alpha, "出貨審核流程").await.as_deref(),
        Some("v2")
    );
    let kinds: Vec<SecurityEventKind> =
        rig.security_events().await.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|k| **k == SecurityEventKind::SkillCreated)
            .count(),
        2,
        "{kinds:?}"
    );
}

#[tokio::test]
async fn create_under_a_taken_name_is_refused_for_a_sender_who_may_not() {
    // spec agent-skills「撞名但不能修改」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "kept", "When asked", "Still here.")
        .await;
    claim(&rig, GROUP, "Family").await;
    let before = rig.revisions(&rig.alpha).await.len();
    let out = rig
        .call_as(
            &guest_origin(),
            &rig.alpha,
            SKILL_WRITE,
            create("kept", "When asked", "Replaced."),
        )
        .await;
    assert!(out.is_error);
    assert_eq!(out.content, LINE_GROUP_OWNER_ONLY);
    let out = rig
        .call_as(
            &discord_origin(OUTSIDER),
            &rig.alpha,
            SKILL_WRITE,
            create("KEPT", "When asked", "Replaced."),
        )
        .await;
    assert_eq!(out.content, NOT_A_MEMBER);
    assert_eq!(
        rig.body_of(&rig.alpha, "kept").await.as_deref(),
        Some("Still here.")
    );
    assert_eq!(rig.revisions(&rig.alpha).await.len(), before);
    assert!(rig.notices().is_empty());
}

#[tokio::test]
async fn create_under_a_taken_name_works_with_the_maximum_of_skills() {
    // context-editing D5: an update, so the skill count limit does not apply.
    let rig = Rig::new().await;
    for i in 0..20 {
        rig.skill(&rig.alpha, &format!("s{i}"), "d", "b").await;
    }
    let out = rig
        .call_as(
            &discord_origin(OWNER),
            &rig.alpha,
            SKILL_WRITE,
            create("S7", "d", "new"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(rig.body_of(&rig.alpha, "s7").await.as_deref(), Some("new"));
}

// ---- context-editing 3.3: the edit action ----

const TABLE: &str = "老樣子 = A 款 10 箱\n大份 = B 款 3 箱\n小份 = C 款 1 箱";

fn edit(name: &str, old_text: &str, new_text: &str) -> Value {
    json!({"action": "edit", "name": name, "old_text": old_text, "new_text": new_text})
}

#[tokio::test]
async fn edit_changes_one_line_and_records_only_that_line() {
    // spec agent-skills「修改一行規則」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "When shorthand", TABLE)
        .await;
    let out = rig
        .call_as(
            &discord_origin(ADMIN),
            &rig.alpha,
            SKILL_WRITE,
            edit("口語對照表", "老樣子 = A 款 10 箱", "老樣子 = A 款 12 箱"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("Skill \"口語對照表\" updated"),
        "{}",
        out.content
    );
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.as_deref(),
        Some("老樣子 = A 款 12 箱\n大份 = B 款 3 箱\n小份 = C 款 1 箱")
    );
    let skill = rig
        .store
        .tenant(rig.a)
        .skill_by_name(rig.alpha.key, "口語對照表")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(skill.description, "When shorthand");
    let r = rig
        .revisions(&rig.alpha)
        .await
        .into_iter()
        .find(|r| r.actor_id == ADMIN)
        .expect("the edit's revision");
    assert_eq!(r.action, SkillRevisionAction::Update);
    assert_eq!(
        change_summary(&r, HISTORY_DIFF_CHARS),
        "- 老樣子 = A 款 10 箱\n+ 老樣子 = A 款 12 箱"
    );
    assert!(
        out.content.contains("+ 老樣子 = A 款 12 箱"),
        "{}",
        out.content
    );
    assert!(!out.content.contains("大份"), "{}", out.content);
    assert_eq!(rig.notices().len(), 1);
    let events = rig.security_events().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, SecurityEventKind::SkillUpdated);
}

#[tokio::test]
async fn edit_refuses_missing_repeated_or_too_long_results() {
    // spec agent-skills「舊片段不存在」「舊片段出現多次」「修改後超過上限」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "When shorthand", TABLE)
        .await;
    rig.skill(
        &rig.alpha,
        "big",
        "When big",
        &format!("MARK{}", "x".repeat(7986)),
    )
    .await;
    let o = discord_origin(OWNER);
    let before = rig.revisions(&rig.alpha).await.len();
    for (input, needle) in [
        (edit("口語對照表", "老樣子 = A 款 99 箱", "y"), "not found"),
        // Exact match: case and spaces matter.
        (edit("口語對照表", "老樣子 = a 款 10 箱", "y"), "not found"),
        (edit("口語對照表", "老樣子 =  A 款", "y"), "not found"),
        (edit("口語對照表", " 箱", " 盒"), "more than once"),
        (edit("big", "MARK", &"y".repeat(20)), "8000"),
        (edit("big", "MARK", &"y".repeat(8001)), "8000"),
        (edit("missing", "a", "b"), "skill not found"),
    ] {
        let out = rig
            .call_as(&o, &rig.alpha, SKILL_WRITE, input.clone())
            .await;
        assert!(out.is_error, "{input}: {}", out.content);
        assert!(out.content.contains(needle), "{input}: {}", out.content);
        assert!(
            out.content.contains("Nothing was changed"),
            "{}",
            out.content
        );
    }
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.as_deref(),
        Some(TABLE)
    );
    assert_eq!(rig.body_of(&rig.alpha, "big").await.unwrap().len(), 7990);
    assert_eq!(rig.revisions(&rig.alpha).await.len(), before);
    assert!(rig.notices().is_empty());
}

#[tokio::test]
async fn edit_with_empty_new_text_deletes_the_piece() {
    // spec agent-skills「刪除一段」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "When shorthand", TABLE)
        .await;
    let out = rig
        .call_as(
            &discord_origin(OWNER),
            &rig.alpha,
            SKILL_WRITE,
            edit("口語對照表", "\n大份 = B 款 3 箱", ""),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.as_deref(),
        Some("老樣子 = A 款 10 箱\n小份 = C 款 1 箱")
    );
    let r = rig
        .revisions(&rig.alpha)
        .await
        .into_iter()
        .find(|r| r.actor_id == OWNER && r.via == SkillChangeVia::Chat)
        .expect("the edit's revision");
    assert_eq!(r.action, SkillRevisionAction::Update);
    assert_eq!(change_summary(&r, HISTORY_DIFF_CHARS), "- 大份 = B 款 3 箱");
}

#[tokio::test]
async fn edit_accepts_old_str_and_new_str_aliases() {
    // Seen in the dev E2E (task 5.3): the model's first edit used the
    // common string-replace names `old_str` / `new_str`.
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "When shorthand", TABLE)
        .await;
    let out = rig
        .call_as(
            &discord_origin(OWNER),
            &rig.alpha,
            SKILL_WRITE,
            json!({"action": "edit", "name": "口語對照表", "old_str": "A 款 10 箱", "new_str": "A 款 12 箱"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.as_deref(),
        Some("老樣子 = A 款 12 箱\n大份 = B 款 3 箱\n小份 = C 款 1 箱")
    );
}

#[tokio::test]
async fn edit_arguments_are_checked() {
    // context-editing D6: edit takes only name, old_text and new_text.
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "When shorthand", TABLE)
        .await;
    let o = discord_origin(OWNER);
    let mut with_body = edit("口語對照表", "老樣子", "大樣子");
    with_body["body"] = json!("everything");
    let mut with_description = edit("口語對照表", "老樣子", "大樣子");
    with_description["description"] = json!("When x");
    for input in [
        with_body,
        with_description,
        json!({"action": "edit", "name": "口語對照表", "old_text": "老樣子"}),
        json!({"action": "edit", "name": "口語對照表", "new_text": "x"}),
        edit("口語對照表", "", "x"),
        json!({"action": "update", "name": "口語對照表", "body": "b", "old_text": "老樣子"}),
        json!({"action": "create", "name": "n", "description": "d", "body": "b", "new_text": "x"}),
    ] {
        let out = rig
            .call_as(&o, &rig.alpha, SKILL_WRITE, input.clone())
            .await;
        assert!(out.is_error, "{input}: {}", out.content);
        assert!(
            out.content.contains("invalid arguments"),
            "{input}: {}",
            out.content
        );
    }
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.as_deref(),
        Some(TABLE)
    );
    assert!(rig.body_of(&rig.alpha, "n").await.is_none());
    assert!(rig.notices().is_empty());

    // Refused like any change for a sender who may not.
    claim(&rig, GROUP, "Family").await;
    let out = rig
        .call_as(
            &guest_origin(),
            &rig.alpha,
            SKILL_WRITE,
            edit("口語對照表", "老樣子", "大樣子"),
        )
        .await;
    assert_eq!(out.content, LINE_GROUP_OWNER_ONLY);
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.as_deref(),
        Some(TABLE)
    );
}
