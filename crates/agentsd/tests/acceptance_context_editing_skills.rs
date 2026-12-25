//! Blind acceptance tests for context-editing (agent-skills deltas), written
//! from the spec deltas only:
//! - 告知模型發話者能否修改技能: the `[context]` block of chat-triggered runs
//!   says whether the sender may change skills (members / LINE group mode),
//!   the note is kept in history, scheduled runs have none, alternating
//!   senders get identical tools and system prompt, and the tool still
//!   decides at call time.
//! - 新增同名技能時改為更新: `create` on an existing (case-insensitive,
//!   non-deleted) name updates it; refusal still applies.
//! - 以片段局部修改技能內容: `edit` replaces exactly one occurrence; missing
//!   or duplicate fragments and over-length results are errors; an empty new
//!   fragment deletes; success writes an update revision, a security event
//!   and owner notices.
//!
//! Drives the real store, agent directory and runner with a fake model
//! provider and tool sandbox.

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
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, ToolContext, ToolOutput};
use agents_core::{AgentId, AgentSpec, ResourceLimits, RunId, TenantId, TenantRole};
use agents_model::{CreateOutcome, MessagesRequest, ModelProvider, ProviderKind};
use agents_store::{
    AgentDefinition, GroupRedeem, LineCodeKind, SecurityEventFilter, SecurityEventKind, Skill,
    SkillChangeActor, SkillDraft, SkillEditMode, SkillRevision, SkillRevisionAction,
    SkillRevisionFilter, Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agentsd::runner::{AgentRunner, RunKind, RunnerDeps};
use agentsd::schedule_tools::ChatOrigin;
use agentsd::skill_notices::SkillNotifier;
use agentsd::skill_tools::{SKILL_HISTORY, SKILL_WRITE};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use tokio::sync::watch;

const MODEL: &str = "claude-opus-5-5";
const OWNER: &str = "2001";
const OWNER2: &str = "2002";
const OUTSIDER: &str = "2999";
const GROUP_G: &str = "C00000000000000000000000000000aa1";
const OWNER_LINE: &str = "Uowner0001";
const MAX_BODY: usize = 8000;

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

fn in_group(requester: &str, name: &str) -> ChatOrigin {
    ChatOrigin {
        requester: requester.into(),
        channel_kind: "line".into(),
        guild_id: None,
        channel_id: GROUP_G.into(),
        thread_id: GROUP_G.into(),
        route: InboundRoute::Bound,
        requester_name: Some(name.into()),
        source_excerpt: Some("記住這個規則".into()),
    }
}

/// An unlinked LINE user in group G.
fn guest() -> ChatOrigin {
    in_group("line:Uguest0001", "小明")
}

/// The owner, through their linked LINE account, in group G.
fn line_owner() -> ChatOrigin {
    in_group(&format!("line:{OWNER_LINE}"), "老闆")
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

// ---- a provider that can flip the group mode just before answering ----

struct Gate {
    inner: FakeProvider,
    store: Store,
    tenant: Mutex<Option<TenantId>>,
    /// When set, the next model call first sets group G to this mode.
    armed: Mutex<Option<SkillEditMode>>,
}

#[async_trait]
impl ModelProvider for Gate {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }
    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        let flip = self.armed.lock().unwrap().take();
        if let Some(mode) = flip {
            let tenant = self.tenant.lock().unwrap().expect("tenant");
            assert!(
                self.store
                    .tenant(tenant)
                    .set_line_group_skill_edits(GROUP_G, mode)
                    .await
                    .unwrap()
            );
        }
        self.inner.create(req).await
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    store: Store,
    runner: Arc<AgentRunner>,
    provider: FakeProvider,
    gate: Arc<Gate>,
    sandbox: FakeToolSandbox,
    discord: Arc<Recorder>,
    _shutdown: watch::Sender<bool>,
    a: TenantId,
    alpha: AgentSpec,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let a = store.operator().create_tenant("A", OWNER).await.unwrap().id;
        store
            .tenant(a)
            .add_member(OWNER2, TenantRole::Owner)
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
        let provider = FakeProvider::new();
        let gate = Arc::new(Gate {
            inner: provider.clone(),
            store: store.clone(),
            tenant: Mutex::new(Some(a)),
            armed: Mutex::new(None),
        });
        let sandbox = FakeToolSandbox::new();
        let (shutdown, shutdown_rx) = watch::channel(false);
        let runner = AgentRunner::new(RunnerDeps {
            agent_loop: AgentLoop::new(
                gate.clone() as Arc<dyn ModelProvider>,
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
                line,
            }),
        ));
        notifier.set_console_url("https://console.example.test/");
        runner.enable_skill_notices(notifier);
        let rig = Self {
            _dir: dir,
            store,
            runner,
            provider,
            gate,
            sandbox,
            discord,
            _shutdown: shutdown,
            a,
            alpha,
        };
        rig.claim_group().await;
        rig.store
            .tenant(a)
            .bind_channel("line", GROUP_G, rig.alpha.key, OWNER)
            .await
            .unwrap();
        rig.link_line(OWNER, OWNER_LINE).await;
        rig
    }

    async fn claim_group(&self) {
        let now = Utc::now();
        let code = self
            .store
            .tenant(self.a)
            .create_line_code(LineCodeKind::Group, OWNER, now)
            .await
            .unwrap()
            .code;
        let r = self
            .store
            .operator()
            .redeem_group_code(&code, GROUP_G, "Team G", 100, 10, now)
            .await
            .unwrap();
        assert!(matches!(r, GroupRedeem::Claimed { .. }), "{r:?}");
    }

    async fn link_line(&self, member: &str, line_user: &str) {
        let _now = Utc::now();
        agents_store::testing::bind_line(&self.store, member, line_user, "Linked").await;
    }

    async fn set_mode(&self, mode: SkillEditMode) {
        assert!(
            self.store
                .tenant(self.a)
                .set_line_group_skill_edits(GROUP_G, mode)
                .await
                .unwrap()
        );
    }

    async fn console_skill(&self, name: &str, body: &str) -> Skill {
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
        self.skill(name).await.expect("created")
    }

    async fn skill(&self, name: &str) -> Option<Skill> {
        self.store
            .tenant(self.a)
            .skill_by_name(self.alpha.key, name)
            .await
            .unwrap()
    }

    async fn skills(&self) -> Vec<Skill> {
        self.store
            .tenant(self.a)
            .skills(self.alpha.key)
            .await
            .unwrap()
    }

    async fn call(&self, o: &ChatOrigin, name: &str, input: Value) -> ToolOutput {
        let tools = self
            .runner
            .tools_for(&self.alpha, &RunKind::Chat(o.clone()))
            .await;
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

    async fn revisions_of(&self, skill: &Skill) -> Vec<SkillRevision> {
        self.revisions()
            .await
            .into_iter()
            .filter(|r| r.skill_id == skill.id)
            .collect()
    }

    async fn updated_events(&self) -> usize {
        tokio::time::sleep(Duration::from_millis(200)).await;
        self.store
            .security_events()
            .query(&SecurityEventFilter::default())
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == SecurityEventKind::SkillUpdated)
            .count()
    }

    /// Runs one chat (or scheduled) message in `conv` and returns the
    /// model request it produced.
    async fn run_msg(
        &self,
        kind: RunKind,
        conv: &str,
        text: &str,
        name: Option<&str>,
    ) -> MessagesRequest {
        self.provider.push_response(text_response("ok"));
        let before = self.provider.requests().len();
        let out = self
            .runner
            .run_as(
                &self.alpha,
                ConversationTarget::Continue {
                    channel_kind: "line".into(),
                    conversation_key: conv.into(),
                },
                text.into(),
                MessageContext {
                    user_name: name.map(str::to_owned),
                    ..Default::default()
                },
                kind,
            )
            .await;
        assert!(out.result.is_success(), "{:?}", out.result);
        let reqs = self.provider.requests();
        assert_eq!(reqs.len(), before + 1, "one model request");
        reqs[before].clone()
    }
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

/// Text of the `[context]` block of a user message.
fn ctx_text(msg: &Value) -> String {
    msg["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| b["text"].as_str())
        .find(|t| t.starts_with("[context]"))
        .unwrap_or_default()
        .to_owned()
}

fn last_ctx(req: &MessagesRequest) -> String {
    ctx_text(req.messages.last().unwrap())
}

fn says_allowed(ctx: &str) -> bool {
    let c = lower(ctx);
    c.contains("skill") && c.contains("allowed") && !c.contains("not allowed")
}

fn says_not_allowed(ctx: &str) -> bool {
    let c = lower(ctx);
    c.contains("skill") && c.contains("not allowed")
}

fn create(name: &str, body: &str) -> Value {
    json!({"action": "create", "name": name, "description": format!("When {name}"), "body": body})
}

fn edit(name: &str, old: &str, new: &str) -> Value {
    json!({"action": "edit", "name": name, "old_text": old, "new_text": new})
}

fn dm_to(user: &str) -> OutboundTarget {
    OutboundTarget::DirectMessage {
        channel_kind: "discord".into(),
        user_id: user.into(),
    }
}

// ===== 告知模型發話者能否修改技能 =====

/// 不能修改的發話者: owner_only group, unlinked user.
#[tokio::test]
async fn owner_only_group_guest_gets_not_allowed_note() {
    let rig = Rig::new().await;
    rig.set_mode(SkillEditMode::OwnerOnly).await;
    let req = rig
        .run_msg(
            RunKind::Chat(guest()),
            GROUP_G,
            "記住：週五不出貨",
            Some("小明"),
        )
        .await;
    let c = last_ctx(&req);
    assert!(says_not_allowed(&c), "{c}");
}

/// 可以修改的發話者: auto group, any member.
#[tokio::test]
async fn auto_group_any_member_gets_allowed_note() {
    let rig = Rig::new().await;
    rig.set_mode(SkillEditMode::Auto).await;
    let req = rig
        .run_msg(
            RunKind::Chat(guest()),
            GROUP_G,
            "記住：週五不出貨",
            Some("小明"),
        )
        .await;
    let c = last_ctx(&req);
    assert!(says_allowed(&c), "{c}");
}

#[tokio::test]
async fn owner_only_group_linked_owner_gets_allowed_note() {
    let rig = Rig::new().await;
    rig.set_mode(SkillEditMode::OwnerOnly).await;
    let req = rig
        .run_msg(RunKind::Chat(line_owner()), GROUP_G, "記住", Some("老闆"))
        .await;
    let c = last_ctx(&req);
    assert!(says_allowed(&c), "{c}");
}

#[tokio::test]
async fn discord_member_allowed_outsider_not() {
    let rig = Rig::new().await;
    let r1 = rig
        .run_msg(
            RunKind::Chat(discord_thread(OWNER)),
            "thread-1",
            "remember",
            Some("Ken"),
        )
        .await;
    assert!(says_allowed(&last_ctx(&r1)), "{}", last_ctx(&r1));
    let r2 = rig
        .run_msg(
            RunKind::Chat(discord_thread(OUTSIDER)),
            "thread-1",
            "remember",
            Some("Ken"),
        )
        .await;
    assert!(says_not_allowed(&last_ctx(&r2)), "{}", last_ctx(&r2));
    // Identical tools and system prompt for member vs outsider.
    assert_eq!(
        serde_json::to_string(&r1.tools).unwrap(),
        serde_json::to_string(&r2.tools).unwrap()
    );
    assert_eq!(
        serde_json::to_string(&r1.system).unwrap(),
        serde_json::to_string(&r2.system).unwrap()
    );
}

/// 發話者交替不影響工具清單: alternating allowed / not-allowed senders in
/// the same group get byte-identical tools and system prompt; each note is
/// kept in the history.
#[tokio::test]
async fn alternating_senders_keep_tools_and_system_identical() {
    let rig = Rig::new().await;
    rig.set_mode(SkillEditMode::OwnerOnly).await;
    let senders = [
        (line_owner(), "老闆", true),
        (guest(), "小明", false),
        (line_owner(), "老闆", true),
        (guest(), "小明", false),
    ];
    let mut reqs = Vec::new();
    for (i, (o, name, allowed)) in senders.iter().enumerate() {
        let r = rig
            .run_msg(
                RunKind::Chat(o.clone()),
                GROUP_G,
                &format!("訊息 {i}"),
                Some(name),
            )
            .await;
        let c = last_ctx(&r);
        if *allowed {
            assert!(says_allowed(&c), "msg {i}: {c}");
        } else {
            assert!(says_not_allowed(&c), "msg {i}: {c}");
        }
        reqs.push(r);
    }
    let tools0 = serde_json::to_string(&reqs[0].tools).unwrap();
    let sys0 = serde_json::to_string(&reqs[0].system).unwrap();
    assert!(
        tools0.contains(SKILL_WRITE),
        "skill_write offered: {tools0}"
    );
    for (i, r) in reqs.iter().enumerate().skip(1) {
        assert_eq!(
            serde_json::to_string(&r.tools).unwrap(),
            tools0,
            "tools differ at {i}"
        );
        assert_eq!(
            serde_json::to_string(&r.system).unwrap(),
            sys0,
            "system differs at {i}"
        );
    }
    // The notes stay in the history the next run sends.
    let last = reqs.last().unwrap();
    let user_ctx: Vec<String> = last
        .messages
        .iter()
        .filter(|m| m["role"] == "user")
        .map(ctx_text)
        .filter(|c| !c.is_empty())
        .collect();
    assert_eq!(user_ctx.len(), 4, "{user_ctx:#?}");
    assert!(says_allowed(&user_ctx[0]), "{}", user_ctx[0]);
    assert!(says_not_allowed(&user_ctx[1]), "{}", user_ctx[1]);
    assert!(says_allowed(&user_ctx[2]), "{}", user_ctx[2]);
    assert!(says_not_allowed(&user_ctx[3]), "{}", user_ctx[3]);
}

/// 排程執行: no skill change note.
#[tokio::test]
async fn scheduled_run_has_no_note() {
    let rig = Rig::new().await;
    let req = rig
        .run_msg(RunKind::Scheduled, "sched-1", "daily report", None)
        .await;
    let c = last_ctx(&req);
    assert!(c.starts_with("[context]"), "{c}");
    assert!(!lower(&c).contains("skill"), "{c}");
}

/// 註明與呼叫時不一致: note says allowed (auto), the mode flips to
/// owner_only before the tool call; the tool refuses by the call-time mode.
#[tokio::test]
async fn tool_decides_by_call_time_mode() {
    let rig = Rig::new().await;
    rig.set_mode(SkillEditMode::Auto).await;
    *rig.gate.armed.lock().unwrap() = Some(SkillEditMode::OwnerOnly);
    rig.provider.push_response(tool_use_response(&[(
        "t1",
        SKILL_WRITE,
        create("週五規則", "週五不出貨"),
    )]));
    rig.provider.push_response(text_response("sorry"));
    let out = rig
        .runner
        .run_as(
            &rig.alpha,
            ConversationTarget::Continue {
                channel_kind: "line".into(),
                conversation_key: GROUP_G.into(),
            },
            "記住：週五不出貨".into(),
            MessageContext {
                user_name: Some("小明".into()),
                ..Default::default()
            },
            RunKind::Chat(guest()),
        )
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let reqs = rig.provider.requests();
    assert_eq!(reqs.len(), 2);
    assert!(says_allowed(&last_ctx(&reqs[0])), "{}", last_ctx(&reqs[0]));
    let results: Vec<&Value> = reqs[1].messages.last().unwrap()["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_result")
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["is_error"], true, "{}", results[0]);
    let text = lower(&results[0].to_string());
    assert!(text.contains("owner"), "{text}");
    assert!(rig.skill("週五規則").await.is_none(), "nothing created");
}

// ===== 新增同名技能時改為更新 =====

/// 撞名改為更新.
#[tokio::test]
async fn create_on_existing_name_updates() {
    let rig = Rig::new().await;
    let name = "樣品世界訂單轉系統A1";
    let before = rig.console_skill(name, "舊版內容：欄位 A").await;
    let revs0 = rig.revisions_of(&before).await;
    let revs_before = revs0.len();
    let creates_before = revs0
        .iter()
        .filter(|r| r.action == SkillRevisionAction::Create)
        .count();
    let events_before = rig.updated_events().await;
    let out = rig
        .call(
            &discord_thread(OWNER),
            SKILL_WRITE,
            create(name, "新版內容：欄位 B"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let c = lower(&out.content);
    assert!(
        c.contains("updated") || c.contains("update") || c.contains("更新"),
        "result says it updated: {}",
        out.content
    );
    let after = rig.skill(name).await.unwrap();
    assert_eq!(after.id, before.id, "same skill");
    assert_eq!(after.body, "新版內容：欄位 B");
    assert_eq!(after.description, format!("When {name}"));
    let revs = rig.revisions_of(&after).await;
    assert_eq!(revs.len(), revs_before + 1, "one more revision");
    assert_eq!(
        revs.iter()
            .filter(|r| r.action == SkillRevisionAction::Create)
            .count(),
        creates_before,
        "no extra create revision"
    );
    assert!(
        revs.iter().any(|r| r.action == SkillRevisionAction::Update
            && r.after.as_ref().map(|a| a.body.as_str()) == Some("新版內容：欄位 B")),
        "{revs:#?}"
    );
    assert_eq!(rig.skills().await.len(), 1, "no duplicate skill");
    assert_eq!(
        rig.updated_events().await,
        events_before + 1,
        "security event"
    );
}

/// 名稱大小寫不同: updates the existing skill, name unchanged.
#[tokio::test]
async fn create_case_insensitive_updates_keeps_name() {
    let rig = Rig::new().await;
    let before = rig.console_skill("Order Rules", "old rules").await;
    let out = rig
        .call(
            &discord_thread(OWNER),
            SKILL_WRITE,
            create("order rules", "new rules"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let skills = rig.skills().await;
    assert_eq!(skills.len(), 1, "{skills:#?}");
    assert_eq!(skills[0].id, before.id);
    assert_eq!(skills[0].name, "Order Rules", "name kept as is");
    assert_eq!(skills[0].body, "new rules");
    let revs = rig.revisions_of(&before).await;
    assert!(revs.iter().any(|r| r.action == SkillRevisionAction::Update));
}

/// 已刪除的同名技能: a new skill with a create revision.
#[tokio::test]
async fn create_after_delete_creates_new() {
    let rig = Rig::new().await;
    let name = "出貨審核流程";
    let old = rig.console_skill(name, "v1").await;
    let del = rig
        .call(
            &discord_thread(OWNER),
            SKILL_WRITE,
            json!({"action": "delete", "name": name}),
        )
        .await;
    assert!(!del.is_error, "{}", del.content);
    assert!(rig.skill(name).await.is_none());
    let out = rig
        .call(&discord_thread(OWNER), SKILL_WRITE, create(name, "v2"))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let new = rig.skill(name).await.expect("created");
    assert_ne!(new.id, old.id, "a new skill");
    assert_eq!(new.body, "v2");
    let revs = rig.revisions_of(&new).await;
    assert_eq!(revs.len(), 1, "{revs:#?}");
    assert_eq!(revs[0].action, SkillRevisionAction::Create);
}

/// 撞名但不能修改: eligibility error, skill unchanged.
#[tokio::test]
async fn create_on_existing_name_still_refused_without_rights() {
    let rig = Rig::new().await;
    rig.set_mode(SkillEditMode::OwnerOnly).await;
    let s = rig.console_skill("口語對照表", "老樣子 = A 款 10 箱").await;
    let revs_before = rig.revisions().await.len();
    let out = rig
        .call(&guest(), SKILL_WRITE, create("口語對照表", "被改掉"))
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(lower(&out.content).contains("owner"), "{}", out.content);
    assert_eq!(rig.skill("口語對照表").await.unwrap().body, s.body);
    assert_eq!(rig.revisions().await.len(), revs_before);

    let out = rig
        .call(
            &discord_thread(OUTSIDER),
            SKILL_WRITE,
            create("口語對照表", "被改掉"),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert_eq!(rig.skill("口語對照表").await.unwrap().body, s.body);
    assert_eq!(rig.revisions().await.len(), revs_before);
}

// ===== 以片段局部修改技能內容 =====

const TABLE: &str = "口語對照表\n老樣子 = A 款 10 箱\n大份 = B 款 5 箱\n照舊 = C 款 1 箱\n";

/// 修改一行規則: only that line changes; revision shows the diff; event and
/// owner notice are written.
#[tokio::test]
async fn edit_replaces_one_line() {
    let rig = Rig::new().await;
    let s = rig.console_skill("口語對照表", TABLE).await;
    let revs_before = rig.revisions_of(&s).await.len();
    let events_before = rig.updated_events().await;
    let out = rig
        .call(
            &discord_thread(OWNER),
            SKILL_WRITE,
            edit("口語對照表", "老樣子 = A 款 10 箱", "老樣子 = A 款 12 箱"),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let after = rig.skill("口語對照表").await.unwrap();
    assert_eq!(after.body, TABLE.replace("A 款 10 箱", "A 款 12 箱"));
    assert_eq!(after.description, s.description, "description untouched");
    let revs = rig.revisions_of(&s).await;
    assert_eq!(revs.len(), revs_before + 1);
    let upd = revs
        .iter()
        .find(|r| r.action == SkillRevisionAction::Update)
        .expect("update revision");
    assert_eq!(upd.before.as_ref().unwrap().body, TABLE);
    assert_eq!(upd.after.as_ref().unwrap().body, after.body);
    // The history shows the line's diff.
    let hist = rig
        .call(
            &discord_thread(OWNER),
            SKILL_HISTORY,
            json!({"name": "口語對照表"}),
        )
        .await;
    assert!(!hist.is_error, "{}", hist.content);
    assert!(
        hist.content.contains("老樣子 = A 款 10 箱"),
        "{}",
        hist.content
    );
    assert!(
        hist.content.contains("老樣子 = A 款 12 箱"),
        "{}",
        hist.content
    );
    assert_eq!(
        rig.updated_events().await,
        events_before + 1,
        "security event"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        rig.discord.sent().iter().any(|(t, _)| *t == dm_to(OWNER2)),
        "other owner notified: {:?}",
        rig.discord.sent()
    );
}

/// 舊片段不存在.
#[tokio::test]
async fn edit_missing_fragment_errors() {
    let rig = Rig::new().await;
    let s = rig.console_skill("口語對照表", TABLE).await;
    let revs_before = rig.revisions().await.len();
    let out = rig
        .call(
            &discord_thread(OWNER),
            SKILL_WRITE,
            edit("口語對照表", "老樣子 = Z 款 99 箱", "x"),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    let c = lower(&out.content);
    assert!(
        c.contains("not found")
            || c.contains("找不到")
            || c.contains("does not")
            || c.contains("not in")
            || c.contains("no match")
            || c.contains("doesn't"),
        "says not found: {}",
        out.content
    );
    assert_eq!(rig.skill("口語對照表").await.unwrap().body, s.body);
    assert_eq!(rig.revisions().await.len(), revs_before);
}

/// 舊片段出現多次.
#[tokio::test]
async fn edit_duplicate_fragment_errors() {
    let rig = Rig::new().await;
    let s = rig.console_skill("口語對照表", TABLE).await;
    let revs_before = rig.revisions().await.len();
    let out = rig
        .call(
            &discord_thread(OWNER),
            SKILL_WRITE,
            edit("口語對照表", " 箱", " 盒"),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    let c = lower(&out.content);
    assert!(
        c.contains("more than once")
            || c.contains("unique")
            || c.contains("times")
            || c.contains("multiple")
            || c.contains("longer")
            || c.contains("多次"),
        "says not unique / asks for a longer fragment: {}",
        out.content
    );
    assert_eq!(rig.skill("口語對照表").await.unwrap().body, s.body);
    assert_eq!(rig.revisions().await.len(), revs_before);
}

/// 刪除一段: empty new_text removes the fragment and writes an update.
#[tokio::test]
async fn edit_with_empty_new_text_deletes() {
    let rig = Rig::new().await;
    let s = rig.console_skill("口語對照表", TABLE).await;
    let revs_before = rig.revisions_of(&s).await.len();
    let out = rig
        .call(
            &discord_thread(OWNER),
            SKILL_WRITE,
            edit("口語對照表", "大份 = B 款 5 箱\n", ""),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let after = rig.skill("口語對照表").await.unwrap();
    assert_eq!(after.body, TABLE.replace("大份 = B 款 5 箱\n", ""));
    let revs = rig.revisions_of(&s).await;
    assert_eq!(revs.len(), revs_before + 1);
    assert!(revs.iter().any(|r| r.action == SkillRevisionAction::Update));
}

/// 修改後超過上限.
#[tokio::test]
async fn edit_over_limit_is_rejected() {
    let rig = Rig::new().await;
    let body = format!("rule: AAA\n{}", "y".repeat(MAX_BODY - 10 - 5));
    assert_eq!(body.chars().count(), MAX_BODY - 5);
    let s = rig.console_skill("長技能", &body).await;
    let revs_before = rig.revisions().await.len();
    let out = rig
        .call(
            &discord_thread(OWNER),
            SKILL_WRITE,
            edit("長技能", "AAA", "AAAAAAAAAAAA"),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("8000")
            || out.content.contains("8,000")
            || lower(&out.content).contains("limit")
            || lower(&out.content).contains("long"),
        "length limit error: {}",
        out.content
    );
    assert_eq!(rig.skill("長技能").await.unwrap().body, s.body);
    assert_eq!(rig.revisions().await.len(), revs_before);

    // Exactly at the limit is fine.
    let ok = rig
        .call(
            &discord_thread(OWNER),
            SKILL_WRITE,
            edit("長技能", "AAA", "AAAAAAAA"),
        )
        .await;
    assert!(!ok.is_error, "{}", ok.content);
    assert_eq!(
        rig.skill("長技能").await.unwrap().body.chars().count(),
        MAX_BODY
    );
}

/// Eligibility applies to `edit` like any update.
#[tokio::test]
async fn edit_refused_without_rights() {
    let rig = Rig::new().await;
    rig.set_mode(SkillEditMode::OwnerOnly).await;
    let s = rig.console_skill("口語對照表", TABLE).await;
    let revs_before = rig.revisions().await.len();
    let out = rig
        .call(&guest(), SKILL_WRITE, edit("口語對照表", "10 箱", "12 箱"))
        .await;
    assert!(out.is_error, "{}", out.content);
    assert_eq!(rig.skill("口語對照表").await.unwrap().body, s.body);
    assert_eq!(rig.revisions().await.len(), revs_before);

    // In an auto group the same guest may edit.
    rig.set_mode(SkillEditMode::Auto).await;
    let out = rig
        .call(&guest(), SKILL_WRITE, edit("口語對照表", "10 箱", "12 箱"))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        rig.skill("口語對照表")
            .await
            .unwrap()
            .body
            .contains("A 款 12 箱")
    );
}

/// The tool definition advertises the `edit` action and its fragments.
#[tokio::test]
async fn skill_write_schema_offers_edit() {
    let rig = Rig::new().await;
    let tools = rig
        .runner
        .tools_for(&rig.alpha, &RunKind::Chat(discord_thread(OWNER)))
        .await;
    let t = tools.iter().find(|t| t.name() == SKILL_WRITE).unwrap();
    let def = t.definition().to_string();
    assert!(def.contains("\"edit\""), "{def}");
    assert!(
        def.contains("old_text") && def.contains("new_text"),
        "{def}"
    );
}
