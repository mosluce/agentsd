//! Acceptance tests of agent skills on the agentsd / runtime side, first
//! written blind for the `agent-skills` change and adapted to
//! `skill-direct-apply` (specs agent-skills, agent-runtime,
//! security-audit-log; design D3 – D6, D9): tenant members change skills in
//! chat at once, everyone else is refused, the history in chat leaves out
//! where changes were made, and the other owners get a direct message.
//!
//! Three rigs:
//! - [`Rig`]: the real store, directory and runner (fake model provider,
//!   fake sandbox) with the real [`SkillNotifier`] wired as the runner's
//!   skill notices, over recording Discord and LINE channels. Runs are
//!   driven through the model loop (scripted tool calls) wherever the
//!   behaviour is visible to the model.
//! - [`common::Platform`]: the assembled platform, for a schedule firing.
//! - [`LineRig`]: the assembled platform with the LINE service on a fake
//!   LINE API, for a group member teaching the agent end to end.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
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
use agents_core::tool::{
    DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, ToolCategory, ToolContext, ToolOutput,
};
use agents_core::{AgentId, AgentSpec, ResourceLimits, RunId, TenantId, TenantRole};
use agents_model::MessagesRequest;
use agents_store::{
    AgentDefinition, LineCodeKind, SecurityEventFilter, SecurityEventKind, SkillChangeActor,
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
const CONSOLE: &str = "https://agents.example.com/";
const CONSOLE_PREFIX: &str = "https://agents.example.com/console";
const OWNER: &str = "1001";
const OWNER2: &str = "1002";
const ADMIN: &str = "1003";
const MEMBER: &str = "line:Umember";

fn group() -> String {
    format!("C{:032x}", 0x5c111u128)
}

// ---------------------------------------------------------------------------
// Recording channels
// ---------------------------------------------------------------------------

type Sent = (OutboundTarget, String, OutboundContext);

struct Recorder {
    kind: &'static str,
    sent: Mutex<Vec<Sent>>,
    fail: Mutex<bool>,
}

impl Recorder {
    fn new(kind: &'static str) -> Arc<Self> {
        Arc::new(Self {
            kind,
            sent: Mutex::new(Vec::new()),
            fail: Mutex::new(false),
        })
    }

    fn sent(&self) -> Vec<Sent> {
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
        context: OutboundContext,
    ) -> Result<ConversationRef, ChannelError> {
        if *self.fail.lock().unwrap() {
            return Err(ChannelError::Other("down".into()));
        }
        self.sent
            .lock()
            .unwrap()
            .push((target.clone(), msg.text, context));
        Ok(match target {
            OutboundTarget::Conversation(c) => c,
            _ => ConversationRef {
                channel_kind: self.kind.into(),
                channel_key: "x".into(),
                conversation_key: "x".into(),
            },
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
        let c = match kind {
            "discord" => self.discord.clone(),
            "line" => self.line.clone(),
            _ => None,
        };
        c.map(|c| c as Arc<dyn ChannelAdapter>)
    }

    fn supports(&self, kind: &str) -> bool {
        matches!(kind, "discord" | "line")
    }
}

fn discord_dm(user: &str) -> OutboundTarget {
    OutboundTarget::DirectMessage {
        channel_kind: "discord".into(),
        user_id: user.into(),
    }
}

// ---------------------------------------------------------------------------
// Origins
// ---------------------------------------------------------------------------

/// An unlinked LINE group member.
fn line_group_origin() -> ChatOrigin {
    ChatOrigin {
        requester: MEMBER.into(),
        channel_kind: "line".into(),
        guild_id: None,
        channel_id: group(),
        thread_id: group(),
        route: InboundRoute::Bound,
        requester_name: Some("阿明".into()),
        source_excerpt: Some("記住：說「老樣子」就是指 A 款 10 箱".into()),
    }
}

fn discord_thread_origin() -> ChatOrigin {
    ChatOrigin {
        requester: "2002".into(),
        channel_kind: "discord".into(),
        guild_id: Some("9009".into()),
        channel_id: "3003".into(),
        thread_id: "4004".into(),
        route: InboundRoute::Bound,
        requester_name: Some("Alice".into()),
        source_excerpt: Some("remember this".into()),
    }
}

/// The tenant admin in a Discord thread.
fn admin_thread_origin() -> ChatOrigin {
    ChatOrigin {
        requester: ADMIN.into(),
        ..discord_thread_origin()
    }
}

/// An owner's own Discord direct message.
fn owner_dm_origin() -> ChatOrigin {
    ChatOrigin {
        requester: OWNER.into(),
        channel_kind: "discord".into(),
        guild_id: None,
        channel_id: "dm-1001".into(),
        thread_id: "dm-1001".into(),
        route: InboundRoute::OwnerDirect,
        requester_name: Some("Boss".into()),
        source_excerpt: Some("remember: invoices use ISO dates".into()),
    }
}

// ---------------------------------------------------------------------------
// Runner rig
// ---------------------------------------------------------------------------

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
        name: slug.to_uppercase(),
        model: MODEL.into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: format!("You are {slug}."),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    store: Store,
    runner: Arc<AgentRunner>,
    provider: FakeProvider,
    sandbox: FakeToolSandbox,
    /// Kept alive with the runner it is wired into.
    _notifier: Arc<SkillNotifier>,
    discord: Arc<Recorder>,
    line: Arc<Recorder>,
    _shutdown: watch::Sender<bool>,
    tenant: TenantId,
    alpha: AgentSpec,
    beta: AgentSpec,
    foreign: AgentSpec,
}

impl Rig {
    async fn new() -> Self {
        Self::with(true, true).await
    }

    async fn with(discord_up: bool, line_up: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let tenant = store.operator().create_tenant("A", OWNER).await.unwrap().id;
        let other = store
            .operator()
            .create_tenant("B", "8008")
            .await
            .unwrap()
            .id;
        let t = store.tenant(tenant);
        t.add_member(OWNER2, TenantRole::Owner).await.unwrap();
        t.add_member(ADMIN, TenantRole::Admin).await.unwrap();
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
        let alpha = directory.create(tenant, def("alpha")).await.unwrap();
        let beta = directory.create(tenant, def("beta")).await.unwrap();
        let foreign = directory.create(other, def("alpha")).await.unwrap();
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
        let channels = Arc::new(Channels {
            discord: discord_up.then(|| discord.clone()),
            line: line_up.then(|| line.clone()),
        });
        let notifier = Arc::new(SkillNotifier::new(store.clone(), directory, channels));
        notifier.set_console_url(CONSOLE);
        runner.enable_skill_notices(notifier.clone());
        Self {
            _dir: dir,
            store,
            runner,
            provider,
            sandbox,
            _notifier: notifier,
            discord,
            line,
            _shutdown: shutdown,
            tenant,
            alpha,
            beta,
            foreign,
        }
    }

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

    async fn link_line(&self, owner: &str, line_user: &str) {
        let _now = Utc::now();
        agents_store::testing::bind_line(&self.store, owner, line_user, "Owner").await;
    }

    async fn claim_group(&self, group_id: &str, name: &str) {
        let now = Utc::now();
        let code = self
            .store
            .tenant(self.tenant)
            .create_line_code(LineCodeKind::Group, OWNER, now)
            .await
            .unwrap()
            .code;
        self.store
            .operator()
            .redeem_group_code(&code, group_id, name, 50, 10, now)
            .await
            .unwrap();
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

    async fn body_of(&self, agent: &AgentSpec, name: &str) -> Option<String> {
        self.store
            .tenant(agent.tenant_id)
            .skill_by_name(agent.key, name)
            .await
            .unwrap()
            .map(|s| s.body)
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
    async fn call(
        &self,
        agent: &AgentSpec,
        origin: ChatOrigin,
        name: &str,
        input: Value,
    ) -> ToolOutput {
        let tools = self.runner.tools_for(agent, &RunKind::Chat(origin)).await;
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
        tool.call(&ctx, input).await.unwrap()
    }

    /// One chat run of `agent` in which the model makes `calls` (in one
    /// turn) and then answers. Returns the request that carried the tool
    /// results.
    async fn chat_with_calls(
        &self,
        agent: &AgentSpec,
        origin: ChatOrigin,
        calls: &[(&str, &str, Value)],
    ) -> MessagesRequest {
        let before = self.provider.requests().len();
        self.provider.push_response(tool_use_response(calls));
        self.provider.push_response(text_response("done"));
        let target = ConversationTarget::Continue {
            channel_kind: origin.channel_kind.clone(),
            conversation_key: origin.thread_id.clone(),
        };
        self.runner
            .run_as(
                agent,
                target,
                "please".into(),
                MessageContext::default(),
                RunKind::Chat(origin),
            )
            .await;
        let reqs = self.provider.requests();
        assert_eq!(reqs.len(), before + 2, "one tool turn, one answer");
        reqs[before + 1].clone()
    }

    /// One plain chat run; returns its request.
    async fn chat(&self, agent: &AgentSpec, origin: ChatOrigin) -> MessagesRequest {
        let before = self.provider.requests().len();
        self.provider.push_response(text_response("ok"));
        let target = ConversationTarget::Continue {
            channel_kind: origin.channel_kind.clone(),
            conversation_key: origin.thread_id.clone(),
        };
        self.runner
            .run_as(
                agent,
                target,
                "hi".into(),
                MessageContext::default(),
                RunKind::Chat(origin),
            )
            .await;
        self.provider.requests()[before].clone()
    }
}

/// (is_error, text) of the tool result answering `tool_use_id`.
fn tool_result(req: &MessagesRequest, tool_use_id: &str) -> (bool, String) {
    for m in req.messages.iter().rev() {
        for block in m["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_result" && block["tool_use_id"] == tool_use_id {
                let text = match &block["content"] {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    other => other.to_string(),
                };
                return (block["is_error"].as_bool().unwrap_or(false), text);
            }
        }
    }
    panic!("no tool_result for {tool_use_id}: {:?}", req.messages);
}

fn offered(req: &MessagesRequest) -> Vec<String> {
    req.tools
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect()
}

fn system(req: &MessagesRequest) -> String {
    serde_json::to_string(&req.system).unwrap()
}

// ---------------------------------------------------------------------------
// skill_read
// ---------------------------------------------------------------------------

#[tokio::test]
async fn skill_read_returns_the_full_body_by_name_ignoring_case() {
    // agent-skills「讀取技能全文」
    let rig = Rig::new().await;
    let body = "老樣子 = A 款 10 箱\n小箱 = B 款 5 箱\n(line three)";
    rig.skill(&rig.alpha, "口語對照表", "客人用簡稱下單時", body)
        .await;
    rig.skill(
        &rig.alpha,
        "Shipping Review",
        "Before shipping",
        "Check stock.",
    )
    .await;
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            discord_thread_origin(),
            &[
                ("r1", SKILL_READ, json!({"name": "口語對照表"})),
                ("r2", SKILL_READ, json!({"name": "shipping REVIEW"})),
            ],
        )
        .await;
    let (err, text) = tool_result(&req, "r1");
    assert!(!err, "{text}");
    assert!(text.contains(body), "full body expected: {text}");
    let (err, text) = tool_result(&req, "r2");
    assert!(!err, "{text}");
    assert!(text.contains("Check stock."), "{text}");
}

#[tokio::test]
async fn skill_read_only_looks_at_the_runs_own_agent() {
    // agent-skills「其他 Agent 看不到」, agent-runtime「技能工具只作用於自己的 Agent」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "客人用簡稱下單時", "SECRET-BODY")
        .await;
    for agent in [&rig.beta, &rig.foreign] {
        let req = rig
            .chat_with_calls(
                agent,
                discord_thread_origin(),
                &[("r1", SKILL_READ, json!({"name": "口語對照表"}))],
            )
            .await;
        let (err, text) = tool_result(&req, "r1");
        assert!(err, "another agent's skill must be an error: {text}");
        assert!(
            text.to_lowercase().contains("not found"),
            "not-found expected: {text}"
        );
        assert!(!text.contains("SECRET-BODY"), "{text}");
    }
}

#[tokio::test]
async fn skill_read_returns_the_version_a_member_just_wrote() {
    // agent-skills「讀取的是目前版本」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "greeting", "When greeting", "Say hello.")
        .await;
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            admin_thread_origin(),
            &[(
                "w1",
                SKILL_WRITE,
                json!({"action": "update", "name": "greeting", "body": "Say good morning."}),
            )],
        )
        .await;
    let (err, text) = tool_result(&req, "w1");
    assert!(!err, "{text}");
    // Another conversation reads the new version, not the history.
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            line_group_origin(),
            &[("r1", SKILL_READ, json!({"name": "greeting"}))],
        )
        .await;
    let (err, text) = tool_result(&req, "r1");
    assert!(!err, "{text}");
    assert!(text.contains("Say good morning."), "{text}");
    assert!(!text.contains("Say hello."), "{text}");
}

// ---------------------------------------------------------------------------
// The index in the system prompt
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_run_system_prompt_has_the_index_without_bodies() {
    // agent-skills「有技能的 Agent」「跨群組使用」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "zeta-rule", "ZETA-DESC when z", "ZETA-BODY")
        .await;
    rig.skill(&rig.alpha, "alpha-rule", "ALPHA-DESC when a", "ALPHA-BODY")
        .await;
    // Two different conversations of the same agent (LINE group, Discord).
    for origin in [line_group_origin(), discord_thread_origin()] {
        let req = rig.chat(&rig.alpha, origin).await;
        let s = system(&req);
        let a = s.find("alpha-rule").expect("alpha-rule in index");
        let z = s.find("zeta-rule").expect("zeta-rule in index");
        assert!(a < z, "index sorted by name: {s}");
        assert!(s.contains("ALPHA-DESC when a") && s.contains("ZETA-DESC when z"));
        assert!(!s.contains("ALPHA-BODY") && !s.contains("ZETA-BODY"), "{s}");
        assert!(s.contains(SKILL_READ), "index names the read tool: {s}");
        assert!(offered(&req).iter().any(|n| n == SKILL_READ));
    }
}

#[tokio::test]
async fn agent_without_skills_has_no_index() {
    // agent-skills「在執行中載入技能」: no active skills → no index. Since
    // line-group-skill-edit-mode D6 a chat run that offers the change tools
    // still gets a short "# Skills" section without index entries
    // (「沒有技能但可以修改」).
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "alpha-only", "ALPHA-ONLY-DESC", "x")
        .await;
    let req = rig.chat(&rig.beta, discord_thread_origin()).await;
    let s = system(&req);
    assert!(s.contains("# Skills\\nYou have no skills yet."), "{s}");
    assert!(!s.contains("alpha-only") && !s.contains("ALPHA-ONLY-DESC"));
    // skill_read is still offered (every run).
    assert!(offered(&req).iter().any(|n| n == SKILL_READ));
}

#[tokio::test]
async fn index_is_stable_until_skills_change() {
    // agent-runtime「prompt caching 不受影響」「技能變更後」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "one", "first", "b1").await;
    let s1 = system(&rig.chat(&rig.alpha, discord_thread_origin()).await);
    let s2 = system(&rig.chat(&rig.alpha, discord_thread_origin()).await);
    assert_eq!(s1, s2, "byte-identical without changes");
    rig.skill(&rig.alpha, "two", "second", "b2").await;
    let s3 = system(&rig.chat(&rig.alpha, discord_thread_origin()).await);
    assert!(s3.contains("two") && s3.contains("second"), "{s3}");
    let s4 = system(&rig.chat(&rig.alpha, discord_thread_origin()).await);
    assert_eq!(s3, s4);
}

#[tokio::test]
async fn setting_off_removes_only_the_change_tools() {
    // agent-skills「設定關閉」「允許在聊天中修改技能的設定」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "kept-rule", "KEPT-DESC", "kept")
        .await;
    // Default on, offered to every sender.
    let req = rig.chat(&rig.alpha, line_group_origin()).await;
    for t in [SKILL_WRITE, SKILL_HISTORY, SKILL_REVERT] {
        assert!(offered(&req).iter().any(|n| n == t), "{t}");
    }
    rig.store
        .tenant(rig.tenant)
        .set_chat_skill_edits_enabled(rig.alpha.key, false)
        .await
        .unwrap();
    let req = rig.chat(&rig.alpha, admin_thread_origin()).await;
    let tools = offered(&req);
    for t in [SKILL_WRITE, SKILL_HISTORY, SKILL_REVERT] {
        assert!(!tools.iter().any(|n| n == t), "{tools:?}");
    }
    assert!(tools.iter().any(|n| n == SKILL_READ), "{tools:?}");
    let s = system(&req);
    assert!(s.contains("kept-rule") && s.contains("KEPT-DESC"), "{s}");
}

#[tokio::test]
async fn scheduled_run_through_the_scheduler_reads_but_cannot_change_skills() {
    // agent-skills「排程執行也載入技能」, agent-runtime「排程執行沒有技能修改工具」
    let p = common::Platform::new().await;
    let a = p.agent("agent-a");
    p.store
        .tenant(a.tenant_id)
        .create_skill(
            a.key,
            &SkillDraft::new("daily-report", "DAILY-DESC", "DAILY-BODY"),
            &SkillChangeActor::console("owner", None, TenantRole::Owner),
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
    let sched = p
        .add_schedule("agent-a", "c-sched", "write the report")
        .await;
    p.provider.push_response(text_response("report"));
    p.run_schedule_now("agent-a", sched).await;
    let reqs = p.requests();
    assert_eq!(reqs.len(), 1);
    let tools = offered(&reqs[0]);
    assert!(tools.iter().any(|n| n == SKILL_READ), "{tools:?}");
    for t in [SKILL_WRITE, SKILL_HISTORY, SKILL_REVERT] {
        assert!(!tools.iter().any(|n| n == t), "{tools:?}");
    }
    let s = system(&reqs[0]);
    assert!(
        s.contains("daily-report") && s.contains("DAILY-DESC"),
        "{s}"
    );
    assert!(!s.contains("DAILY-BODY"), "{s}");

    // And a chat run of the same agent does get the change tools.
    p.bind("c-chat", "agent-a").await;
    p.provider.push_response(text_response("hi"));
    p.say("c-chat", "t-1", "hello").await;
    let reqs = p.requests();
    assert!(offered(&reqs[1]).iter().any(|n| n == SKILL_WRITE));
}

#[tokio::test]
async fn scheduled_run_kind_gets_read_but_no_change_tools() {
    // agent-runtime「排程執行沒有技能修改工具」
    let rig = Rig::new().await;
    let names = rig.tool_names(&rig.alpha, &RunKind::Scheduled).await;
    assert!(names.iter().any(|n| n == SKILL_READ), "{names:?}");
    for t in [SKILL_WRITE, SKILL_HISTORY, SKILL_REVERT] {
        assert!(!names.iter().any(|n| n == t), "{names:?}");
    }
}

// ---------------------------------------------------------------------------
// skill_write / skill_history / skill_revert through the model loop
// ---------------------------------------------------------------------------

fn create_input(name: &str, description: &str, body: &str) -> Value {
    json!({"action": "create", "name": name, "description": description, "body": body})
}

/// Every message sent into a conversation (not a direct message).
fn conversation_sends(sent: &[Sent]) -> Vec<Sent> {
    sent.iter()
        .filter(|s| matches!(s.0, OutboundTarget::Conversation(_)))
        .cloned()
        .collect()
}

#[tokio::test]
async fn admin_teaches_in_discord_and_the_owners_hear_of_it() {
    // agent-skills「admin 在 Discord 教 Agent」「admin 修改後通知 owner」
    let rig = Rig::new().await;
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            admin_thread_origin(),
            &[(
                "w1",
                SKILL_WRITE,
                create_input("老樣子", "客人說老樣子時", "老樣子 = A 款 10 箱"),
            )],
        )
        .await;
    let (err, text) = tool_result(&req, "w1");
    assert!(!err, "{text}");
    // In effect for the next run in any conversation.
    let s = system(&rig.chat(&rig.alpha, line_group_origin()).await);
    assert!(s.contains("老樣子: 客人說老樣子時"), "{s}");

    // Both owners got a Discord DM; the admin and the thread got nothing.
    let discord = rig.discord.sent();
    let targets: Vec<_> = discord.iter().map(|s| s.0.clone()).collect();
    assert_eq!(targets, vec![discord_dm(OWNER), discord_dm(OWNER2)]);
    assert!(conversation_sends(&discord).is_empty(), "{discord:?}");
    assert!(rig.line.sent().is_empty());
    let notice = &discord[0].1;
    for needle in ["老樣子", "Alice", CONSOLE_PREFIX, "/history?to="] {
        assert!(notice.contains(needle), "{needle}: {notice}");
    }
}

#[tokio::test]
async fn owner_changing_skills_in_their_own_dm_is_not_told() {
    // agent-skills「owner 自己修改」
    let rig = Rig::new().await;
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            owner_dm_origin(),
            &[(
                "w1",
                SKILL_WRITE,
                create_input("invoice-format", "When writing an invoice", "ISO dates"),
            )],
        )
        .await;
    let (err, text) = tool_result(&req, "w1");
    assert!(!err, "{text}");
    let discord = rig.discord.sent();
    let targets: Vec<_> = discord.iter().map(|s| s.0.clone()).collect();
    assert_eq!(targets, vec![discord_dm(OWNER2)], "only the other owner");
    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.actor_id, OWNER);
    assert_eq!(r.actor_role, Some(TenantRole::Owner));
}

#[tokio::test]
async fn non_members_are_refused_and_still_use_skills() {
    // agent-skills「群組中未連結帳號的成員要求記住規則」「非成員仍可受益於技能」
    let rig = Rig::new().await;
    rig.skill(&rig.alpha, "口語對照表", "客人用簡稱下單時", "BODY-1")
        .await;
    for origin in [line_group_origin(), discord_thread_origin()] {
        let req = rig
            .chat_with_calls(
                &rig.alpha,
                origin,
                &[
                    ("w1", SKILL_WRITE, create_input("new-rule", "d", "b")),
                    ("h1", SKILL_HISTORY, json!({})),
                    ("r1", SKILL_READ, json!({"name": "口語對照表"})),
                ],
            )
            .await;
        for id in ["w1", "h1"] {
            let (err, text) = tool_result(&req, id);
            assert!(err, "{id}: {text}");
            assert!(text.contains("owner or admin"), "{text}");
        }
        let (err, text) = tool_result(&req, "r1");
        assert!(!err && text.contains("BODY-1"), "{text}");
        assert!(system(&req).contains("口語對照表"));
    }
    assert!(rig.body_of(&rig.alpha, "new-rule").await.is_none());
    assert_eq!(
        rig.revisions(&rig.alpha).await.len(),
        1,
        "only the console's"
    );
    assert!(rig.discord.sent().is_empty());
    assert!(rig.line.sent().is_empty());
}

#[tokio::test]
async fn linked_owner_changes_a_skill_from_a_line_group() {
    // agent-skills「已連結 LINE 帳號的成員在群組中教」「聊天中的修改留下紀錄」,
    // security-audit-log「透過聊天修改技能」
    let rig = Rig::new().await;
    rig.claim_group(&group(), "Family").await;
    rig.link_line(OWNER2, "Uowner2").await;
    rig.skill(&rig.alpha, "口語對照表", "客人用簡稱下單時", "老樣子 = A")
        .await;
    let origin = ChatOrigin {
        requester: "line:Uowner2".into(),
        ..line_group_origin()
    };
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            origin,
            &[(
                "w1",
                SKILL_WRITE,
                json!({"action": "update", "name": "口語對照表", "body": "老樣子 = A 款 10 箱"}),
            )],
        )
        .await;
    let (err, text) = tool_result(&req, "w1");
    assert!(!err, "{text}");
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.unwrap(),
        "老樣子 = A 款 10 箱"
    );
    let r = &rig.revisions(&rig.alpha).await[0];
    assert_eq!(r.action, SkillRevisionAction::Update);
    assert_eq!(r.actor_id, OWNER2);
    assert_eq!(r.via, SkillChangeVia::Chat);
    let chat = r.chat.as_ref().unwrap();
    assert_eq!(chat.channel_kind, "line");
    assert_eq!(chat.channel_id.as_deref(), Some(group().as_str()));
    assert!(
        chat.source_excerpt.as_deref().unwrap().contains("老樣子"),
        "{chat:?}"
    );
    // Only the other owner is told; the actor's LINE stays quiet.
    let targets: Vec<_> = rig.discord.sent().iter().map(|s| s.0.clone()).collect();
    assert_eq!(targets, vec![discord_dm(OWNER)]);
    assert!(rig.line.sent().is_empty(), "{:?}", rig.line.sent());
    assert!(rig.discord.sent()[0].1.contains("LINE group \"Family\""));
    // The security log: who, which skill, channel kind; no IP or content.
    let events = rig
        .store
        .security_events()
        .query(&SecurityEventFilter {
            kind: Some(SecurityEventKind::SkillUpdated),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    let e = &events[0];
    assert_eq!(e.tenant, Some(rig.tenant));
    assert_eq!(e.actor_user_id.as_deref(), Some(OWNER2));
    assert_eq!(e.subject.as_deref(), Some("口語對照表"));
    assert_eq!(e.client_ip, None);
    assert_eq!(e.detail.channel_kind.as_deref(), Some("line"));
    let dump = format!("{e:?}");
    assert!(!dump.contains("A 款"), "{dump}");
    assert!(!dump.contains("記住"), "{dump}");
}

#[tokio::test]
async fn who_changed_it_and_change_it_back_in_chat() {
    // agent-skills「問誰改的」「在聊天中改回上一版」
    let rig = Rig::new().await;
    rig.chat_with_calls(
        &rig.alpha,
        owner_dm_origin(),
        &[(
            "w1",
            SKILL_WRITE,
            create_input("口語對照表", "客人用簡稱下單時", "老樣子 = A 款 10 箱"),
        )],
    )
    .await;
    rig.chat_with_calls(
        &rig.alpha,
        admin_thread_origin(),
        &[(
            "w2",
            SKILL_WRITE,
            json!({"action": "update", "name": "口語對照表", "body": "老樣子 = B 款"}),
        )],
    )
    .await;
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            admin_thread_origin(),
            &[("h1", SKILL_HISTORY, json!({"name": "口語對照表"}))],
        )
        .await;
    let (err, text) = tool_result(&req, "h1");
    assert!(!err, "{text}");
    for needle in [
        "Alice",
        "Boss",
        "updated",
        "created",
        "- 老樣子 = A 款 10 箱",
        "+ 老樣子 = B 款",
    ] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
    for hidden in [
        "remember this",
        "remember: invoices",
        "3003",
        "4004",
        "9009",
        "dm-1001",
    ] {
        assert!(!text.contains(hidden), "{hidden} leaked: {text}");
    }
    let revs = rig.revisions(&rig.alpha).await;
    let first = revs[1].id;
    assert!(text.contains(&format!("revision_id {first}")), "{text}");

    let before = rig.discord.sent().len();
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            admin_thread_origin(),
            &[("v1", SKILL_REVERT, json!({"revision_id": first.0}))],
        )
        .await;
    let (err, text) = tool_result(&req, "v1");
    assert!(!err, "{text}");
    assert_eq!(
        rig.body_of(&rig.alpha, "口語對照表").await.unwrap(),
        "老樣子 = A 款 10 箱"
    );
    let revs = rig.revisions(&rig.alpha).await;
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].action, SkillRevisionAction::Restore);
    assert_eq!(revs[0].restored_from, Some(first));
    // Both owners hear of the restore by the admin.
    assert_eq!(rig.discord.sent().len(), before + 2);
}

#[tokio::test]
async fn failed_notices_do_not_affect_the_change() {
    // agent-skills「通知失敗」
    let rig = Rig::with(false, false).await;
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            admin_thread_origin(),
            &[(
                "w1",
                SKILL_WRITE,
                create_input("rule", "When asked", "Do it."),
            )],
        )
        .await;
    let (err, text) = tool_result(&req, "w1");
    assert!(!err, "{text}");
    assert_eq!(rig.body_of(&rig.alpha, "rule").await.unwrap(), "Do it.");
    assert_eq!(rig.revisions(&rig.alpha).await.len(), 1);
}

#[tokio::test]
async fn limits_are_explained_to_the_model() {
    // agent-skills「內容過長」「技能數量已滿」「修改不存在的技能」
    let rig = Rig::new().await;
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            admin_thread_origin(),
            &[
                (
                    "big",
                    SKILL_WRITE,
                    create_input("big", "d", &"x".repeat(8001)),
                ),
                ("name", SKILL_WRITE, create_input(&"n".repeat(41), "d", "b")),
                (
                    "desc",
                    SKILL_WRITE,
                    create_input("multi", "line one\nline two", "b"),
                ),
                (
                    "missing",
                    SKILL_WRITE,
                    json!({"action": "update", "name": "nope", "body": "x"}),
                ),
            ],
        )
        .await;
    let (err, text) = tool_result(&req, "big");
    assert!(err && text.contains("8000"), "{text}");
    let (err, text) = tool_result(&req, "name");
    assert!(err && text.contains("40"), "{text}");
    let (err, _) = tool_result(&req, "desc");
    assert!(err);
    let (err, text) = tool_result(&req, "missing");
    assert!(err && text.to_lowercase().contains("not found"), "{text}");
    assert!(rig.revisions(&rig.alpha).await.is_empty());

    for i in 0..20 {
        rig.skill(&rig.alpha, &format!("s{i}"), "d", "b").await;
    }
    let req = rig
        .chat_with_calls(
            &rig.alpha,
            admin_thread_origin(),
            &[("full", SKILL_WRITE, create_input("one-more", "d", "b"))],
        )
        .await;
    let (err, text) = tool_result(&req, "full");
    assert!(err && text.contains("20"), "{text}");
    assert!(rig.body_of(&rig.alpha, "one-more").await.is_none());
}

#[tokio::test]
async fn model_cannot_set_the_requester() {
    // agent-skills: 模型 MUST NOT 能指定觸發者
    let rig = Rig::new().await;
    let mut input = create_input("r", "d", "b");
    input["requester"] = json!(OWNER);
    let out = rig
        .call(&rig.alpha, line_group_origin(), SKILL_WRITE, input)
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(rig.revisions(&rig.alpha).await.is_empty());
}

#[tokio::test]
async fn skill_tools_are_in_the_skills_category() {
    // agent-runtime「技能工具」
    let rig = Rig::new().await;
    let tools = rig
        .runner
        .tools_for(&rig.alpha, &RunKind::Chat(line_group_origin()))
        .await;
    for name in [SKILL_READ, SKILL_WRITE, SKILL_HISTORY, SKILL_REVERT] {
        let t = tools.iter().find(|t| t.name() == name).unwrap();
        assert_eq!(t.category(), ToolCategory::Skills, "{name}");
    }
}

// ---------------------------------------------------------------------------
// LINE end to end
// ---------------------------------------------------------------------------

mod line_e2e {
    use super::*;
    use agents_channel_line::testing::{FakeLineApi, FakeState, SentVia};
    use agents_channel_line::{LineService, LineServiceDeps};
    use agents_core::channel::{Author, InboundMessage, MessageRef};
    use agents_core::config::{Config, LineConfig, LineSettings};
    use agents_core::testing::TEST_TENANT_ID;
    use agents_scheduler::ManualClock;
    use agentsd::app::{Assembly, AssemblyDeps, assemble};
    use chrono::TimeZone;

    const SECRET: &str = "line-channel-secret";
    const TOKEN: &str = "line-access-token";

    pub struct LineRig {
        _dir: tempfile::TempDir,
        pub store: Store,
        pub provider: FakeProvider,
        pub api: Arc<FakeLineApi>,
        _line: Arc<LineService>,
        pub assembly: Assembly,
        _stop: watch::Sender<bool>,
        _cancel: watch::Sender<bool>,
    }

    impl LineRig {
        pub async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let agents = format!(
                "{}{}",
                common::agent_toml("agent-a", ""),
                common::agent_toml("agent-b", "")
            );
            let path = dir.path().join("agents.toml");
            std::fs::write(&path, common::config_text(dir.path(), "", &agents)).unwrap();
            let mut config = Config::load(&path).unwrap();
            config.tenants.default_max_concurrent_runs = config.limits.max_concurrent_runs as u32;
            let store = Store::open(config.database_path()).await.unwrap();
            common::agents_toml::create(&store, &agents, &config.data_dir, config.limits.resources)
                .await;
            let api = Arc::new(FakeLineApi::with_state(FakeState::default()));
            let (stop, stop_rx) = watch::channel(false);
            let line = LineService::start(
                LineServiceDeps {
                    settings: LineSettings::new(
                        SECRET,
                        TOKEN,
                        &LineConfig {
                            enabled: true,
                            max_groups: 50,
                            max_groups_per_tenant: 10,
                            reply_window_secs: 50,
                            replay_max_age_secs: 1800,
                            event_retention_days: 7,
                            history_runs: 10,
                        },
                    ),
                    api: api.clone(),
                    store: store.clone(),
                    console_url: CONSOLE.into(),
                    data_base: "https://data.invalid".into(),
                },
                stop_rx,
            )
            .await
            .unwrap();
            let provider = FakeProvider::new();
            let (cancel, cancel_rx) = watch::channel(false);
            let assembly = assemble(AssemblyDeps {
                store: store.clone(),
                resolver: agentsd::app::platform_resolver(Arc::new(provider.clone())),
                sandbox: Arc::new(FakeToolSandbox::new()),
                gdrive_tools: None,
                drive: None,
                gcal_tools: None,
                github_tools: None,
                image_generation: None,
                calendar: None,
                bots: None,
                channels: None,
                limits: config.limits.clone(),
                tenants: config.tenants.clone(),
                data_dir: config.data_dir.clone(),
                pricing: config.platform_pricing(),
                platform_model: None,
                cancel_runs: cancel_rx,
                clock: Arc::new(ManualClock::new(
                    Utc.with_ymd_and_hms(2026, 11, 1, 8, 0, 0).unwrap(),
                )),
                http: reqwest::Client::new(),
                line: Some(line.clone()),
                context_editing: None,
                compaction: None,
            })
            .await
            .unwrap();
            assembly.set_console_url(CONSOLE);
            tokio::time::sleep(Duration::from_millis(100)).await;
            Self {
                _dir: dir,
                store,
                provider,
                api,
                _line: line,
                assembly,
                _stop: stop,
                _cancel: cancel,
            }
        }

        pub fn agent(&self, slug: &str) -> AgentSpec {
            self.assembly
                .directory
                .by_slug(TEST_TENANT_ID, &common::id(slug))
                .unwrap()
        }

        pub async fn claim_and_bind(&self, group_id: &str, slug: &str) {
            let t = self.store.tenant(TEST_TENANT_ID);
            let code = t
                .create_line_code(LineCodeKind::Group, "admin", Utc::now())
                .await
                .unwrap()
                .code;
            self.store
                .operator()
                .redeem_group_code(&code, group_id, "Family", 50, 10, Utc::now())
                .await
                .unwrap();
            t.bind_channel(
                agents_channel_line::KIND,
                group_id,
                self.agent(slug).key,
                "admin",
            )
            .await
            .unwrap();
        }

        pub async fn owner_with_line(&self, owner: &str, line_user: &str) {
            let t = self.store.tenant(TEST_TENANT_ID);
            t.add_member(owner, TenantRole::Owner).await.unwrap();
            agents_store::testing::bind_line(&self.store, owner, line_user, "Owner").await;
        }

        pub fn sent(&self) -> Vec<(SentVia, String)> {
            self.api.sent_texts()
        }
    }

    pub fn group_message(group_id: &str, author: &str, name: &str, text: &str) -> InboundMessage {
        InboundMessage {
            conversation: ConversationRef {
                channel_kind: agents_channel_line::KIND.into(),
                channel_key: group_id.into(),
                conversation_key: group_id.into(),
            },
            route: InboundRoute::Bound,
            message_id: "m-1".into(),
            source: MessageRef {
                channel_kind: agents_channel_line::KIND.into(),
                channel_key: group_id.into(),
                message_id: "m-1".into(),
            },
            author: Author {
                id: author.into(),
                display_name: name.into(),
            },
            text: text.into(),
            attachments: vec![],
        }
    }

    #[tokio::test]
    async fn line_group_members_need_a_linked_account_end_to_end() {
        // agent-skills「群組中未連結帳號的成員要求記住規則」「已連結 LINE 帳號的成員在群組中教」
        // through the chat path
        let p = LineRig::new().await;
        let g = super::group();
        p.claim_and_bind(&g, "agent-a").await;
        p.owner_with_line("7007", "Uowner7").await;
        let write = |id: &str, extra: Option<(&str, &str)>| {
            let mut input = json!({"action": "create", "name": "口語對照表",
                   "description": "客人用簡稱下單時",
                   "body": "「老樣子」= A 款 10 箱"});
            if let Some((k, v)) = extra {
                input[k] = json!(v);
            }
            tool_use_response(&[(id, SKILL_WRITE, input)])
        };
        let a = p.agent("agent-a");
        let t = p.store.tenant(TEST_TENANT_ID);
        let text = "@OA 記住：說「老樣子」就是指 A 款 10 箱";

        // An unlinked member, even with the model naming the owner.
        p.provider
            .push_response(write("tu1", Some(("requester", "7007"))));
        p.provider.push_response(write("tu2", None));
        p.provider
            .push_response(text_response("只有 owner 或 admin 能修改"));
        p.assembly
            .chat
            .handle_for(
                TEST_TENANT_ID,
                group_message(&g, "line:Ustranger", "小王", text),
            )
            .await;
        assert!(t.skill_index(a.key).await.unwrap().is_empty());

        // The linked owner.
        p.provider.push_response(write("tu3", None));
        p.provider.push_response(text_response("記住了"));
        p.assembly
            .chat
            .handle_for(
                TEST_TENANT_ID,
                group_message(&g, "line:Uowner7", "老闆", text),
            )
            .await;
        assert_eq!(t.skill_index(a.key).await.unwrap().len(), 1);
        let page = t
            .agent_skill_revisions(a.key, &SkillRevisionFilter::default())
            .await
            .unwrap();
        assert_eq!(page.revisions.len(), 1);
        let r = &page.revisions[0];
        assert_eq!(r.actor_id, "7007");
        assert_eq!(r.actor_name.as_deref(), Some("老闆"));
        let o = r.chat.as_ref().unwrap();
        assert_eq!(o.channel_kind, "line");
        assert_eq!(o.channel_id.as_deref(), Some(g.as_str()));
        assert!(
            o.source_excerpt
                .as_deref()
                .unwrap_or_default()
                .contains("記住：說「老樣子」就是指 A 款 10 箱"),
            "{o:?}"
        );
        // No notice in the group, and the only owner made the change: the
        // group only gets the two answers.
        for _ in 0..1000 {
            if p.sent().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let sent = p.sent();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent.iter().all(|(via, _)| *via == SentVia::Push(g.clone())));
        assert!(!sent.iter().any(|(_, t)| t.contains(CONSOLE_PREFIX)));
    }
}
