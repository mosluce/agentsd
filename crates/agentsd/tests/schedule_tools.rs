//! agent-schedules 2.1 / 2.2: the agents' schedule tools and which runs get
//! them.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_agent_loop::{AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing};
use agents_core::agent::Effort;
use agents_core::channel::SharedChannels;
use agents_core::config::{PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::sandbox::NetworkMode;
use agents_core::testing::FakeChannel;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, ToolContext, ToolOutput};
use agents_core::{AgentId, AgentSpec, ResourceLimits, RunId, TenantId};
use agents_scheduler::{
    Actor, AllowAll, ScheduleDelivery, ScheduleDraftInput, ScheduleStatus, ScheduledRunner,
    Scheduler, SchedulerDeps, SchedulerSettings, SystemClock,
};
use agents_store::{
    AgentDefinition, ProposalKind, ProposalStatus, ScheduleId, ScheduleProposal, Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agentsd::platform::DirectoryAgents;
use agentsd::runner::{AgentRunner, RunKind, RunnerDeps};
use agentsd::schedule_tools::{
    ChatOrigin, ProposalCards, SCHEDULE_LIST, SCHEDULE_PAUSE, SCHEDULE_PROPOSE,
    SCHEDULE_TOOL_NAMES, ScheduleTooling,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::watch;

const MODEL: &str = "claude-opus-5-5";
const REQUESTER: &str = "user-42";
const CHAN_ALPHA: &str = "chan-alpha";
const CHAN_BETA: &str = "chan-beta";
const THREAD: &str = "thread-7";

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

/// Records the proposals the tools announced.
#[derive(Default)]
struct RecordingCards(Mutex<Vec<ScheduleProposal>>);

#[async_trait]
impl ProposalCards for RecordingCards {
    async fn proposal_created(&self, _agent: &AgentSpec, proposal: &ScheduleProposal) {
        self.0.lock().unwrap().push(proposal.clone());
    }
}

fn origin(channel: &str) -> ChatOrigin {
    ChatOrigin {
        requester: REQUESTER.into(),
        channel_kind: FakeChannel::KIND.into(),
        guild_id: Some("guild-1".into()),
        channel_id: channel.into(),
        thread_id: THREAD.into(),
        route: agents_core::channel::InboundRoute::Bound,
        requester_name: None,
        source_excerpt: None,
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    store: Store,
    runner: Arc<AgentRunner>,
    provider: FakeProvider,
    scheduler: Scheduler,
    cards: Arc<RecordingCards>,
    sandbox: FakeToolSandbox,
    _shutdown: watch::Sender<bool>,
    a: TenantId,
    /// Tenant A's `alpha` (bound to `chan-alpha`) and `beta` (`chan-beta`).
    alpha: AgentSpec,
    beta: AgentSpec,
    /// Tenant B's `alpha`.
    other_alpha: AgentSpec,
}

impl Rig {
    async fn new() -> Self {
        Self::build(true).await
    }

    async fn build(enable_tools: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let a = store.operator().create_tenant("A", "oa").await.unwrap().id;
        let b = store.operator().create_tenant("B", "ob").await.unwrap().id;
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
        let ta = store.tenant(a);
        ta.bind_channel(FakeChannel::KIND, CHAN_ALPHA, alpha.key, "admin")
            .await
            .unwrap();
        ta.bind_channel(FakeChannel::KIND, CHAN_BETA, beta.key, "admin")
            .await
            .unwrap();
        store
            .tenant(b)
            .bind_channel(FakeChannel::KIND, "chan-b", other_alpha.key, "admin")
            .await
            .unwrap();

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
        let scheduler = Scheduler::new(SchedulerDeps {
            store: store.clone(),
            runner: runner.clone(),
            channels: Arc::new(SharedChannels::new(vec![Arc::new(FakeChannel::default())])),
            agents: Arc::new(DirectoryAgents(directory.clone())),
            clock: Arc::new(SystemClock),
            gate: Arc::new(AllowAll),
            settings: SchedulerSettings {
                min_interval: Duration::from_secs(300),
                ..Default::default()
            },
        });
        let cards = Arc::new(RecordingCards::default());
        if enable_tools {
            runner.enable_schedule_tools(ScheduleTooling::new(scheduler.clone(), cards.clone()));
        }
        Self {
            _dir: dir,
            store,
            runner,
            provider,
            scheduler,
            cards,
            sandbox,
            _shutdown: shutdown,
            a,
            alpha,
            beta,
            other_alpha,
        }
    }

    /// A schedule created by an admin in the console.
    async fn schedule(&self, agent: &AgentSpec, channel: &str, prompt: &str) -> ScheduleId {
        self.scheduler
            .service(agent.tenant_id)
            .create(
                &agent.id,
                &Actor::Member("admin".into()),
                ScheduleDraftInput {
                    cron: "0 9 * * *".into(),
                    timezone: "Asia/Taipei".into(),
                    prompt: prompt.into(),
                    delivery: ScheduleDelivery::channel(FakeChannel::KIND, channel),
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn tool_names(&self, agent: &AgentSpec, kind: &RunKind) -> Vec<String> {
        self.runner
            .tools_for(agent, kind)
            .await
            .iter()
            .map(|t| t.name().to_owned())
            .collect()
    }

    /// Calls the schedule tool `name` of a chat run of `agent` started in
    /// `channel` by [`REQUESTER`].
    async fn call(&self, agent: &AgentSpec, channel: &str, name: &str, input: Value) -> ToolOutput {
        let tools = self
            .runner
            .tools_for(agent, &RunKind::Chat(origin(channel)))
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
            max_result_bytes: 16 * 1024,
        };
        let out = tool.call(&ctx, input).await.unwrap();
        assert!(!sandbox.started(), "schedule tools never start the sandbox");
        out
    }

    async fn pending(&self, agent: &AgentSpec) -> Vec<ScheduleProposal> {
        self.scheduler
            .service(agent.tenant_id)
            .pending_proposals(Some(&agent.id))
            .await
            .unwrap()
    }
}

fn has_schedule_tool(names: &[String]) -> bool {
    names
        .iter()
        .any(|n| SCHEDULE_TOOL_NAMES.contains(&n.as_str()))
}

/// Tool names sent to the model in a request.
fn request_tools(req: &agents_model::MessagesRequest) -> Vec<String> {
    req.tools
        .iter()
        .map(|t| t["name"].as_str().unwrap_or_default().to_owned())
        .collect()
}

// ---- 2.2: which runs get the tools ----

#[tokio::test]
async fn chat_runs_get_schedule_tools_scheduled_runs_do_not() {
    let rig = Rig::new().await;
    let chat = rig
        .tool_names(&rig.alpha, &RunKind::Chat(origin(CHAN_ALPHA)))
        .await;
    for name in SCHEDULE_TOOL_NAMES {
        assert!(chat.iter().any(|n| n == name), "{name} in {chat:?}");
    }
    let scheduled = rig.tool_names(&rig.alpha, &RunKind::Scheduled).await;
    assert!(!has_schedule_tool(&scheduled), "{scheduled:?}");
    // The sandbox tools are there either way.
    assert!(scheduled.iter().any(|n| n == "bash"), "{scheduled:?}");
}

#[tokio::test]
async fn schedule_tools_report_the_schedules_category() {
    let rig = Rig::new().await;
    let tools = rig
        .runner
        .tools_for(&rig.alpha, &RunKind::Chat(origin(CHAN_ALPHA)))
        .await;
    for name in SCHEDULE_TOOL_NAMES {
        let tool = tools.iter().find(|t| t.name() == name).unwrap();
        assert_eq!(
            tool.category(),
            agents_core::tool::ToolCategory::Schedules,
            "{name}"
        );
    }
}

#[tokio::test]
async fn the_model_sees_schedule_tools_in_chat_runs_only() {
    let rig = Rig::new().await;
    rig.provider.push_response(text_response("hi"));
    rig.provider.push_response(text_response("report"));
    let chat = rig
        .runner
        .run_as(
            &rig.alpha,
            ConversationTarget::Continue {
                channel_kind: FakeChannel::KIND.into(),
                conversation_key: THREAD.into(),
            },
            "hello".into(),
            MessageContext::default(),
            RunKind::Chat(origin(CHAN_ALPHA)),
        )
        .await;
    assert!(chat.result.is_success(), "{:?}", chat.result);

    // A schedule firing goes through the scheduler's runner interface.
    let id = rig.schedule(&rig.alpha, CHAN_ALPHA, "daily").await;
    let schedule = rig
        .store
        .tenant(rig.a)
        .schedule(rig.alpha.key, id)
        .await
        .unwrap()
        .unwrap();
    let run = ScheduledRunner::run(&*rig.runner, &rig.alpha, &schedule).await;
    assert!(run.succeeded, "{}", run.text);

    let requests = rig.provider.requests();
    assert_eq!(requests.len(), 2);
    let chat_tools = request_tools(&requests[0]);
    assert!(
        SCHEDULE_TOOL_NAMES
            .iter()
            .all(|n| chat_tools.iter().any(|t| t == n)),
        "{chat_tools:?}"
    );
    let scheduled_tools = request_tools(&requests[1]);
    assert!(!has_schedule_tool(&scheduled_tools), "{scheduled_tools:?}");
}

#[tokio::test]
async fn turned_off_setting_removes_schedule_tools() {
    let rig = Rig::new().await;
    rig.store
        .tenant(rig.a)
        .set_schedule_tools_enabled(rig.alpha.key, false)
        .await
        .unwrap();
    let names = rig
        .tool_names(&rig.alpha, &RunKind::Chat(origin(CHAN_ALPHA)))
        .await;
    assert!(!has_schedule_tool(&names), "{names:?}");
    // Other agents keep theirs.
    let beta = rig
        .tool_names(&rig.beta, &RunKind::Chat(origin(CHAN_BETA)))
        .await;
    assert!(has_schedule_tool(&beta), "{beta:?}");

    // A model call through the runner does not see them either.
    rig.provider.push_response(text_response("ok"));
    rig.runner
        .run_as(
            &rig.alpha,
            ConversationTarget::Continue {
                channel_kind: FakeChannel::KIND.into(),
                conversation_key: THREAD.into(),
            },
            "hello".into(),
            MessageContext::default(),
            RunKind::Chat(origin(CHAN_ALPHA)),
        )
        .await;
    let tools = request_tools(&rig.provider.requests()[0]);
    assert!(!has_schedule_tool(&tools), "{tools:?}");

    // Turned back on: offered again.
    rig.store
        .tenant(rig.a)
        .set_schedule_tools_enabled(rig.alpha.key, true)
        .await
        .unwrap();
    let names = rig
        .tool_names(&rig.alpha, &RunKind::Chat(origin(CHAN_ALPHA)))
        .await;
    assert!(has_schedule_tool(&names), "{names:?}");
}

#[tokio::test]
async fn runs_without_a_requester_get_no_schedule_tools() {
    let rig = Rig::new().await;
    rig.provider.push_response(text_response("ok"));
    rig.runner
        .run(
            &rig.alpha,
            ConversationTarget::Continue {
                channel_kind: FakeChannel::KIND.into(),
                conversation_key: THREAD.into(),
            },
            "hello".into(),
            MessageContext::default(),
        )
        .await;
    let tools = request_tools(&rig.provider.requests()[0]);
    assert!(!has_schedule_tool(&tools), "{tools:?}");
}

#[tokio::test]
async fn no_schedule_tools_before_the_scheduler_is_attached() {
    let rig = Rig::build(false).await;
    let names = rig
        .tool_names(&rig.alpha, &RunKind::Chat(origin(CHAN_ALPHA)))
        .await;
    assert!(!has_schedule_tool(&names), "{names:?}");
}

// ---- 2.1: the tools ----

#[tokio::test]
async fn list_shows_only_the_agents_own_schedules() {
    let rig = Rig::new().await;
    let mine = rig
        .schedule(&rig.alpha, CHAN_ALPHA, "daily news digest")
        .await;
    let sibling = rig.schedule(&rig.beta, CHAN_BETA, "beta secret task").await;
    let foreign = rig
        .schedule(&rig.other_alpha, "chan-b", "other tenant task")
        .await;

    let out = rig
        .call(&rig.alpha, CHAN_ALPHA, SCHEDULE_LIST, json!({}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let text = out.content;
    assert!(text.contains(&mine.to_string()), "{text}");
    assert!(text.contains("daily news digest"), "{text}");
    assert!(
        text.contains("0 9 * * *") && text.contains("Asia/Taipei"),
        "{text}"
    );
    assert!(text.contains("active"), "{text}");
    assert!(text.contains(CHAN_ALPHA), "delivery shown: {text}");
    assert!(!text.contains(&sibling.to_string()), "{text}");
    assert!(!text.contains("beta secret task"), "{text}");
    assert!(!text.contains(&foreign.to_string()), "{text}");
    assert!(!text.contains("other tenant task"), "{text}");

    let empty = rig
        .call(&rig.other_alpha, "chan-b", SCHEDULE_LIST, json!({}))
        .await;
    assert!(empty.content.contains(&foreign.to_string()));
    assert!(!empty.content.contains(&mine.to_string()));
}

#[tokio::test]
async fn pause_takes_effect_without_approval() {
    let rig = Rig::new().await;
    let id = rig.schedule(&rig.alpha, CHAN_ALPHA, "daily report").await;
    let out = rig
        .call(
            &rig.alpha,
            CHAN_ALPHA,
            SCHEDULE_PAUSE,
            json!({"schedule_id": id.to_string()}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains(&id.to_string()), "{}", out.content);
    let info = rig
        .scheduler
        .service(rig.a)
        .get(&rig.alpha.id, id)
        .await
        .unwrap();
    assert_eq!(info.status, ScheduleStatus::Paused);
    assert!(
        rig.pending(&rig.alpha).await.is_empty(),
        "no proposal needed"
    );

    // Listed as paused.
    let list = rig
        .call(&rig.alpha, CHAN_ALPHA, SCHEDULE_LIST, json!({}))
        .await;
    assert!(list.content.contains("paused"), "{}", list.content);
}

#[tokio::test]
async fn pause_cannot_reach_other_agents_or_tenants() {
    let rig = Rig::new().await;
    let sibling = rig.schedule(&rig.beta, CHAN_BETA, "beta").await;
    let foreign = rig.schedule(&rig.other_alpha, "chan-b", "other").await;
    for id in [sibling, foreign] {
        let out = rig
            .call(
                &rig.alpha,
                CHAN_ALPHA,
                SCHEDULE_PAUSE,
                json!({"schedule_id": id.to_string()}),
            )
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("not found"), "{}", out.content);
    }
    let beta = rig
        .scheduler
        .service(rig.a)
        .get(&rig.beta.id, sibling)
        .await
        .unwrap();
    assert_eq!(beta.status, ScheduleStatus::Active);
    let other = rig
        .scheduler
        .service(rig.other_alpha.tenant_id)
        .get(&rig.other_alpha.id, foreign)
        .await
        .unwrap();
    assert_eq!(other.status, ScheduleStatus::Active);

    for bad in [json!({"schedule_id": "nope"}), json!({})] {
        let out = rig.call(&rig.alpha, CHAN_ALPHA, SCHEDULE_PAUSE, bad).await;
        assert!(out.is_error, "{}", out.content);
    }
}

#[tokio::test]
async fn propose_create_with_direct_message_goes_to_the_requester() {
    let rig = Rig::new().await;
    let out = rig
        .call(
            &rig.alpha,
            CHAN_ALPHA,
            SCHEDULE_PROPOSE,
            json!({
                "kind": "create",
                "cron": "0 9 * * *",
                "timezone": "Asia/Taipei",
                "prompt": "summarize the news",
                "delivery": "direct_message"
            }),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);

    let pending = rig.pending(&rig.alpha).await;
    assert_eq!(pending.len(), 1);
    let p = &pending[0];
    assert_eq!(p.kind, ProposalKind::Create);
    assert_eq!(p.status, ProposalStatus::Pending);
    assert_eq!(p.requested_by, REQUESTER, "requester from the message");
    let draft = p.payload.draft.as_ref().unwrap();
    assert_eq!(draft.channel_kind, format!("{}_dm", FakeChannel::KIND));
    assert_eq!(draft.channel_key, REQUESTER, "DM goes to the requester");
    assert_eq!(draft.prompt, "summarize the news");
    assert_eq!(p.origin.thread_id.as_deref(), Some(THREAD));
    assert_eq!(p.origin.channel_id.as_deref(), Some(CHAN_ALPHA));
    assert_eq!(p.origin.guild_id.as_deref(), Some("guild-1"));
    assert!(!p.requested_via_run.is_empty());

    // Concise confirmation: id, what, and that approval is needed.
    assert!(out.content.contains(&p.id.to_string()), "{}", out.content);
    assert!(out.content.contains("0 9 * * *"), "{}", out.content);
    assert!(out.content.contains("approv"), "{}", out.content);

    // The card hook was called with the stored proposal.
    let cards = rig.cards.0.lock().unwrap().clone();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].id, p.id);

    // Nothing was scheduled yet.
    assert!(
        rig.scheduler
            .service(rig.a)
            .list(&rig.alpha.id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn propose_create_defaults_to_the_current_channel() {
    let rig = Rig::new().await;
    let out = rig
        .call(
            &rig.alpha,
            CHAN_ALPHA,
            SCHEDULE_PROPOSE,
            json!({"kind": "create", "cron": "0 8 * * 1-5", "prompt": "standup"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let p = &rig.pending(&rig.alpha).await[0];
    let draft = p.payload.draft.as_ref().unwrap();
    assert_eq!(draft.channel_kind, FakeChannel::KIND);
    assert_eq!(draft.channel_key, CHAN_ALPHA);
    assert_eq!(draft.timezone, "UTC");
}

/// workspace-timezone D5: a create given no zone takes the workspace's; a
/// given zone wins; an update given none keeps the schedule's; changing the
/// workspace zone leaves existing schedules alone (that the tool
/// definitions do not change with it: `chat.rs`).
#[tokio::test]
async fn propose_uses_the_workspace_time_zone_by_default() {
    let rig = Rig::new().await;
    let existing = rig.schedule(&rig.alpha, CHAN_ALPHA, "daily report").await;
    let before = rig
        .scheduler
        .service(rig.a)
        .list(&rig.alpha.id)
        .await
        .unwrap();

    rig.store
        .tenant(rig.a)
        .set_timezone(Some("Asia/Tokyo"))
        .await
        .unwrap();

    let draft_of = |pending: &[agents_store::ScheduleProposal], prompt: &str| {
        pending
            .iter()
            .filter_map(|p| p.payload.draft.clone())
            .find(|d| d.prompt == prompt)
            .unwrap()
    };
    for (input, prompt, want) in [
        (
            json!({"kind": "create", "cron": "0 8 * * 1-5", "prompt": "standup"}),
            "standup",
            "Asia/Tokyo",
        ),
        (
            json!({"kind": "create", "cron": "0 7 * * 1-5", "prompt": "early",
                   "timezone": "Europe/London"}),
            "early",
            "Europe/London",
        ),
    ] {
        let out = rig
            .call(&rig.alpha, CHAN_ALPHA, SCHEDULE_PROPOSE, input)
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            draft_of(&rig.pending(&rig.alpha).await, prompt).timezone,
            want
        );
    }

    // An update without a zone keeps the schedule's (Asia/Taipei).
    let out = rig
        .call(
            &rig.alpha,
            CHAN_ALPHA,
            SCHEDULE_PROPOSE,
            json!({"kind": "update", "schedule_id": existing.to_string(), "cron": "0 8 * * *"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let draft = draft_of(&rig.pending(&rig.alpha).await, "daily report");
    assert_eq!(draft.timezone, "Asia/Taipei");

    // Existing schedules are untouched by the workspace setting.
    let after = rig
        .scheduler
        .service(rig.a)
        .list(&rig.alpha.id)
        .await
        .unwrap();
    let zones = |list: &[agents_scheduler::ScheduleInfo]| {
        list.iter()
            .map(|s| (s.timezone.clone(), s.next_run_at.to_rfc3339()))
            .collect::<Vec<_>>()
    };
    assert_eq!(zones(&before), zones(&after));
}

#[tokio::test]
async fn the_model_cannot_name_another_recipient_or_requester() {
    let rig = Rig::new().await;
    for input in [
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x",
               "delivery": "direct_message", "user_id": "victim"}),
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x", "requester": "admin"}),
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x",
               "delivery": "direct_message", "channel_id": "victim"}),
    ] {
        let out = rig
            .call(&rig.alpha, CHAN_ALPHA, SCHEDULE_PROPOSE, input.clone())
            .await;
        assert!(out.is_error, "{input}: {}", out.content);
    }
    assert!(rig.pending(&rig.alpha).await.is_empty());
    assert!(rig.cards.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_proposals_are_tool_errors_and_create_nothing() {
    let rig = Rig::new().await;
    let sibling = rig.schedule(&rig.beta, CHAN_BETA, "beta").await;
    let cases = [
        (
            json!({"kind": "create", "cron": "not cron", "prompt": "x"}),
            "cron",
        ),
        (
            json!({"kind": "create", "cron": "0 9 * * *", "timezone": "Mars/Base", "prompt": "x"}),
            "Mars/Base",
        ),
        (
            json!({"kind": "create", "cron": "* * * * *", "prompt": "x"}),
            "minimum interval",
        ),
        (
            json!({"kind": "create", "cron": "0 9 * * *", "prompt": "  "}),
            "prompt",
        ),
        (json!({"kind": "create", "prompt": "x"}), "cron"),
        // A channel bound to another agent.
        (
            json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x", "channel_id": CHAN_BETA}),
            "bound",
        ),
        (
            json!({"kind": "update", "schedule_id": sibling.to_string(), "cron": "0 8 * * *"}),
            "not found",
        ),
        (
            json!({"kind": "delete", "schedule_id": sibling.to_string()}),
            "not found",
        ),
        (
            json!({"kind": "resume", "schedule_id": "garbage"}),
            "not found",
        ),
        (json!({"kind": "launch"}), "kind"),
        (
            json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x", "delivery": "email"}),
            "delivery",
        ),
    ];
    for (input, expected) in cases {
        let out = rig
            .call(&rig.alpha, CHAN_ALPHA, SCHEDULE_PROPOSE, input.clone())
            .await;
        assert!(out.is_error, "{input}: {}", out.content);
        assert!(
            out.content.contains(expected),
            "{input}: expected {expected:?} in {}",
            out.content
        );
    }
    assert!(rig.pending(&rig.alpha).await.is_empty());
    assert!(rig.cards.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn proposals_count_towards_the_limit() {
    let rig = Rig::new().await;
    for i in 0..9 {
        rig.schedule(&rig.alpha, CHAN_ALPHA, &format!("task {i}"))
            .await;
    }
    let create = json!({"kind": "create", "cron": "0 9 * * *", "prompt": "tenth"});
    let out = rig
        .call(&rig.alpha, CHAN_ALPHA, SCHEDULE_PROPOSE, create.clone())
        .await;
    assert!(!out.is_error, "{}", out.content);
    // 9 schedules + 1 pending create proposal = the limit of 10.
    let out = rig
        .call(&rig.alpha, CHAN_ALPHA, SCHEDULE_PROPOSE, create)
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.contains("maximum"), "{}", out.content);
    assert_eq!(rig.pending(&rig.alpha).await.len(), 1);
}

#[tokio::test]
async fn propose_update_delete_and_resume() {
    let rig = Rig::new().await;
    let id = rig.schedule(&rig.alpha, CHAN_ALPHA, "daily report").await;

    // Update shows the change.
    let out = rig
        .call(
            &rig.alpha,
            CHAN_ALPHA,
            SCHEDULE_PROPOSE,
            json!({"kind": "update", "schedule_id": id.to_string(), "cron": "0 8 * * *"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("0 9 * * *") && out.content.contains("0 8 * * *"),
        "{}",
        out.content
    );
    // Nothing to change.
    let out = rig
        .call(
            &rig.alpha,
            CHAN_ALPHA,
            SCHEDULE_PROPOSE,
            json!({"kind": "update", "schedule_id": id.to_string(), "cron": "0 9 * * *"}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    let out = rig
        .call(
            &rig.alpha,
            CHAN_ALPHA,
            SCHEDULE_PROPOSE,
            json!({"kind": "update", "schedule_id": id.to_string()}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);

    // Resume of an active schedule is refused; after a pause it is proposed.
    let resume = json!({"kind": "resume", "schedule_id": id.to_string()});
    let out = rig
        .call(&rig.alpha, CHAN_ALPHA, SCHEDULE_PROPOSE, resume.clone())
        .await;
    assert!(
        out.is_error && out.content.contains("not paused"),
        "{}",
        out.content
    );
    rig.call(
        &rig.alpha,
        CHAN_ALPHA,
        SCHEDULE_PAUSE,
        json!({"schedule_id": id.to_string()}),
    )
    .await;
    let out = rig
        .call(&rig.alpha, CHAN_ALPHA, SCHEDULE_PROPOSE, resume)
        .await;
    assert!(!out.is_error, "{}", out.content);

    let out = rig
        .call(
            &rig.alpha,
            CHAN_ALPHA,
            SCHEDULE_PROPOSE,
            json!({"kind": "delete", "schedule_id": id.to_string()}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);

    let kinds: Vec<ProposalKind> = rig
        .pending(&rig.alpha)
        .await
        .iter()
        .map(|p| p.kind)
        .collect();
    assert_eq!(
        kinds,
        vec![
            ProposalKind::Update,
            ProposalKind::Resume,
            ProposalKind::Delete
        ]
    );
    // The schedule itself is unchanged (still paused, still 9 o'clock).
    let info = rig
        .scheduler
        .service(rig.a)
        .get(&rig.alpha.id, id)
        .await
        .unwrap();
    assert_eq!(info.cron, "0 9 * * *");
    assert_eq!(info.status, ScheduleStatus::Paused);

    // Pending proposals are listed.
    let list = rig
        .call(&rig.alpha, CHAN_ALPHA, SCHEDULE_LIST, json!({}))
        .await;
    assert!(
        list.content.contains("Pending proposals"),
        "{}",
        list.content
    );
}

#[tokio::test]
async fn a_model_run_can_propose_through_the_loop() {
    let rig = Rig::new().await;
    rig.provider.push_response(tool_use_response(&[(
        "call-1",
        SCHEDULE_PROPOSE,
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "news", "delivery": "direct_message"}),
    )]));
    rig.provider
        .push_response(text_response("Proposed; waiting for approval."));
    let outcome = rig
        .runner
        .run_as(
            &rig.alpha,
            ConversationTarget::Continue {
                channel_kind: FakeChannel::KIND.into(),
                conversation_key: THREAD.into(),
            },
            "every morning at 9, DM me the news".into(),
            MessageContext::default(),
            RunKind::Chat(origin(CHAN_ALPHA)),
        )
        .await;
    assert!(outcome.result.is_success(), "{:?}", outcome.result);
    let pending = rig.pending(&rig.alpha).await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].requested_by, REQUESTER);
    // The tool result reached the model.
    let second = &rig.provider.requests()[1];
    let last = serde_json::to_string(second.messages.last().unwrap()).unwrap();
    assert!(last.contains(&pending[0].id.to_string()), "{last}");
}
