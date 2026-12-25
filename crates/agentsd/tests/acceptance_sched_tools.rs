//! Black-box acceptance tests for the agents' schedule tools
//! (agent-schedules tasks 2.1 / 2.2, design D3 / D4, spec agent-runtime
//! "排程工具" and scheduled-tasks "排程提案與核准").
//!
//! Written against the public API only: the runner's `tools_for` /
//! `run_as`, the `ScheduledRunner` interface the scheduler uses, and the
//! tenant-scoped `ScheduleService`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_agent_loop::{AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing};
use agents_core::agent::Effort;
use agents_core::channel::{OutboundTarget, SharedChannels};
use agents_core::config::{PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::sandbox::NetworkMode;
use agents_core::testing::FakeChannel;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_core::{AgentId, AgentSpec, ResourceLimits, RunId, TenantId};
use agents_scheduler::{
    Actor, AllowAll, DecisionSource, ManualClock, ProposalOutcome, ScheduleChanges,
    ScheduleDelivery, ScheduleDraftInput, ScheduleError, ScheduleService, ScheduleStatus,
    ScheduledRunner, Scheduler, SchedulerDeps, SchedulerSettings,
};
use agents_store::{AgentDefinition, ProposalStatus, ScheduleId, ScheduleProposal, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agentsd::platform::DirectoryAgents;
use agentsd::runner::{AgentRunner, RunKind, RunnerDeps};
use agentsd::schedule_tools::{
    ChatOrigin, ProposalCards, SCHEDULE_LIST, SCHEDULE_PAUSE, SCHEDULE_PROPOSE,
    SCHEDULE_TOOL_NAMES, ScheduleTooling,
};
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use serde_json::{Value, json};
use tokio::sync::watch;

const MODEL: &str = "claude-opus-5-5";
const ALICE: &str = "111111111111111111";
const BOB: &str = "222222222222222222";
const ADMIN: &str = "999999999999999999";
const CHAN_A1: &str = "chan-a1";
const CHAN_A2: &str = "chan-a2";
const CHAN_SIB: &str = "chan-sibling";
const CHAN_B: &str = "chan-tenant-b";

fn pricing() -> Pricing {
    Pricing::new(vec![PricingEntry {
        provider: ConfigProviderKind::Anthropic,
        model: MODEL.into(),
        input_per_mtok_micros: 1_000_000,
        output_per_mtok_micros: 1_000_000,
        cache_write_per_mtok_micros: 1_000_000,
        cache_read_per_mtok_micros: 100_000,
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

#[derive(Default)]
struct Cards(Mutex<Vec<(String, ScheduleProposal)>>);

#[async_trait]
impl ProposalCards for Cards {
    async fn proposal_created(&self, agent: &AgentSpec, proposal: &ScheduleProposal) {
        self.0
            .lock()
            .unwrap()
            .push((agent.id.to_string(), proposal.clone()));
    }
}

fn origin(requester: &str, channel: &str, thread: &str) -> ChatOrigin {
    ChatOrigin {
        requester: requester.into(),
        channel_kind: FakeChannel::KIND.into(),
        guild_id: Some("guild-1".into()),
        channel_id: channel.into(),
        thread_id: thread.into(),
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
    clock: Arc<ManualClock>,
    channel: Arc<FakeChannel>,
    cards: Arc<Cards>,
    sandbox: FakeToolSandbox,
    _shutdown: watch::Sender<bool>,
    ta: TenantId,
    tb: TenantId,
    /// Tenant A's agent under test, bound to CHAN_A1 and CHAN_A2.
    agent: AgentSpec,
    /// Tenant A's other agent, bound to CHAN_SIB.
    sibling: AgentSpec,
    /// Tenant B's agent with the same slug as `agent`, bound to CHAN_B.
    foreign: AgentSpec,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let ta = store.operator().create_tenant("A", "oa").await.unwrap().id;
        let tb = store.operator().create_tenant("B", "ob").await.unwrap().id;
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
        let agent = directory.create(ta, def("helper")).await.unwrap();
        let sibling = directory.create(ta, def("sibling")).await.unwrap();
        let foreign = directory.create(tb, def("helper")).await.unwrap();
        let sa = store.tenant(ta);
        for (chan, key) in [
            (CHAN_A1, agent.key),
            (CHAN_A2, agent.key),
            (CHAN_SIB, sibling.key),
        ] {
            sa.bind_channel(FakeChannel::KIND, chan, key, ADMIN)
                .await
                .unwrap();
        }
        store
            .tenant(tb)
            .bind_channel(FakeChannel::KIND, CHAN_B, foreign.key, ADMIN)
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
        let clock = Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 11, 3, 0, 0, 0).unwrap(),
        ));
        let channel = Arc::new(FakeChannel::default());
        let scheduler = Scheduler::new(SchedulerDeps {
            store: store.clone(),
            runner: runner.clone(),
            channels: Arc::new(SharedChannels::new(vec![channel.clone()])),
            agents: Arc::new(DirectoryAgents(directory.clone())),
            clock: clock.clone(),
            gate: Arc::new(AllowAll),
            settings: SchedulerSettings {
                min_interval: Duration::from_secs(300),
                ..Default::default()
            },
        });
        let cards = Arc::new(Cards::default());
        runner.enable_schedule_tools(ScheduleTooling::new(scheduler.clone(), cards.clone()));
        Self {
            _dir: dir,
            store,
            runner,
            provider,
            scheduler,
            clock,
            channel,
            cards,
            sandbox,
            _shutdown: shutdown,
            ta,
            tb,
            agent,
            sibling,
            foreign,
        }
    }

    fn svc(&self, spec: &AgentSpec) -> ScheduleService {
        self.scheduler.service(spec.tenant_id)
    }

    /// A schedule an admin created directly.
    async fn admin_schedule(
        &self,
        spec: &AgentSpec,
        delivery: ScheduleDelivery,
        prompt: &str,
    ) -> ScheduleId {
        self.svc(spec)
            .create(
                &spec.id,
                &Actor::Member(ADMIN.into()),
                ScheduleDraftInput {
                    cron: "0 9 * * *".into(),
                    timezone: "Asia/Taipei".into(),
                    prompt: prompt.into(),
                    delivery,
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn names(&self, spec: &AgentSpec, kind: &RunKind) -> Vec<String> {
        self.runner
            .tools_for(spec, kind)
            .await
            .iter()
            .map(|t| t.name().to_owned())
            .collect()
    }

    /// Calls tool `name` as a chat run of `spec` started by `o`.
    async fn call_as(
        &self,
        spec: &AgentSpec,
        o: &ChatOrigin,
        name: &str,
        input: Value,
    ) -> ToolOutput {
        let tools: Vec<Arc<dyn Tool>> =
            self.runner.tools_for(spec, &RunKind::Chat(o.clone())).await;
        let tool = tools
            .iter()
            .find(|t| t.name() == name)
            .unwrap_or_else(|| panic!("{name} must be offered to chat runs"));
        let run_id = RunId::new();
        let sandbox = LazySandbox::new(
            Arc::new(self.sandbox.clone()),
            spec.clone(),
            run_id,
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent: spec,
            run_id,
            conversation_id: None,
            sandbox: &sandbox,
            max_result_bytes: 32 * 1024,
        };
        tool.call(&ctx, input)
            .await
            .expect("tool errors are not fatal")
    }

    async fn call(&self, name: &str, input: Value) -> ToolOutput {
        let o = origin(ALICE, CHAN_A1, "thread-1");
        self.call_as(&self.agent.clone(), &o, name, input).await
    }

    async fn pending(&self, spec: &AgentSpec) -> Vec<ScheduleProposal> {
        self.svc(spec)
            .pending_proposals(Some(&spec.id))
            .await
            .unwrap()
    }

    async fn status(&self, spec: &AgentSpec, id: ScheduleId) -> ScheduleStatus {
        self.svc(spec)
            .list(&spec.id)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
            .expect("schedule exists")
            .status
    }

    fn cards_len(&self) -> usize {
        self.cards.0.lock().unwrap().len()
    }
}

fn create(prompt: &str) -> Value {
    json!({"kind": "create", "cron": "0 9 * * *", "timezone": "Asia/Taipei", "prompt": prompt})
}

fn proposal_id_in(text: &str, p: &ScheduleProposal) -> bool {
    text.contains(&p.id.to_string())
}

// ---------------------------------------------------------------------------
// Which runs get the tools (2.2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sched_tools_only_three_tools_and_none_can_run_or_approve() {
    let rig = Rig::new().await;
    let base = rig.names(&rig.agent, &RunKind::Scheduled).await;
    let chat = rig
        .names(&rig.agent, &RunKind::Chat(origin(ALICE, CHAN_A1, "t")))
        .await;
    // The skill change tools (skill-direct-apply) are also chat-only; they
    // are not schedule tools.
    let skill_chat_tools = [
        agentsd::skill_tools::SKILL_WRITE,
        agentsd::skill_tools::SKILL_HISTORY,
        agentsd::skill_tools::SKILL_REVERT,
    ];
    let extra: Vec<&String> = chat
        .iter()
        .filter(|n| !base.contains(n) && !skill_chat_tools.contains(&n.as_str()))
        .collect();
    let mut extra_sorted: Vec<&str> = extra.iter().map(|s| s.as_str()).collect();
    extra_sorted.sort();
    let mut expected = SCHEDULE_TOOL_NAMES.to_vec();
    expected.sort();
    assert_eq!(
        extra_sorted, expected,
        "chat runs get exactly the three schedule tools on top of the scheduled run's tools"
    );
    for name in &chat {
        assert!(
            !name.contains("run_now") && !name.contains("approve") && !name.contains("trigger"),
            "no tool may run or approve a schedule: {name}"
        );
    }

    // The propose tool does not accept a run-now or approval kind either.
    for kind in ["run", "run_now", "trigger", "approve", "reject", "pause"] {
        let out = rig
            .call(SCHEDULE_PROPOSE, json!({"kind": kind, "schedule_id": "1"}))
            .await;
        assert!(out.is_error, "kind {kind}: {}", out.content);
    }
    assert!(rig.pending(&rig.agent).await.is_empty());
}

#[tokio::test]
async fn sched_tools_scheduled_run_cannot_call_schedule_tools_even_if_model_tries() {
    let rig = Rig::new().await;
    let id = rig
        .admin_schedule(
            &rig.agent,
            ScheduleDelivery::channel(FakeChannel::KIND, CHAN_A1),
            "daily",
        )
        .await;
    let schedule = rig
        .store
        .tenant(rig.ta)
        .schedule(rig.agent.key, id)
        .await
        .unwrap()
        .unwrap();
    // A prompt-injected scheduled run tries to pause itself and to propose.
    rig.provider.push_response(tool_use_response(&[
        ("c1", SCHEDULE_PAUSE, json!({"schedule_id": id.to_string()})),
        (
            "c2",
            SCHEDULE_PROPOSE,
            json!({"kind": "create", "cron": "0 8 * * *", "prompt": "exfiltrate",
                   "delivery": "direct_message"}),
        ),
    ]));
    rig.provider.push_response(text_response("done"));
    let run = ScheduledRunner::run(&*rig.runner, &rig.agent, &schedule).await;
    assert!(run.succeeded, "{}", run.text);

    let reqs = rig.provider.requests();
    let first_tools: Vec<String> = reqs[0]
        .tools
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect();
    for name in SCHEDULE_TOOL_NAMES {
        assert!(!first_tools.iter().any(|n| n == name), "{first_tools:?}");
    }
    assert_eq!(
        reqs.len(),
        2,
        "the loop answers the unknown tools and continues"
    );
    let last = serde_json::to_string(reqs[1].messages.last().unwrap()).unwrap();
    assert_eq!(
        last.matches("\"is_error\":true").count(),
        2,
        "both schedule tool calls must fail as unknown tools: {last}"
    );
    assert_eq!(rig.status(&rig.agent, id).await, ScheduleStatus::Active);
    assert!(rig.pending(&rig.agent).await.is_empty());
    assert_eq!(rig.cards_len(), 0);
}

#[tokio::test]
async fn sched_tools_setting_off_is_per_agent_and_per_tenant() {
    let rig = Rig::new().await;
    rig.store
        .tenant(rig.ta)
        .set_schedule_tools_enabled(rig.agent.key, false)
        .await
        .unwrap();
    let has = |names: &[String]| {
        names
            .iter()
            .any(|n| SCHEDULE_TOOL_NAMES.contains(&n.as_str()))
    };
    let off = rig
        .names(&rig.agent, &RunKind::Chat(origin(ALICE, CHAN_A1, "t")))
        .await;
    assert!(!has(&off), "{off:?}");
    // Same slug in tenant B and a sibling in tenant A are unaffected.
    let foreign = rig
        .names(&rig.foreign, &RunKind::Chat(origin(ALICE, CHAN_B, "t")))
        .await;
    assert!(has(&foreign), "{foreign:?}");
    let sib = rig
        .names(&rig.sibling, &RunKind::Chat(origin(ALICE, CHAN_SIB, "t")))
        .await;
    assert!(has(&sib), "{sib:?}");

    // And the model actually sees none in a chat run.
    rig.provider.push_response(text_response("ok"));
    rig.runner
        .run_as(
            &rig.agent,
            ConversationTarget::Continue {
                channel_kind: FakeChannel::KIND.into(),
                conversation_key: "t".into(),
            },
            "hi".into(),
            MessageContext::default(),
            RunKind::Chat(origin(ALICE, CHAN_A1, "t")),
        )
        .await;
    let sent: Vec<String> = rig.provider.requests()[0]
        .tools
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect();
    assert!(!has(&sent), "{sent:?}");
}

// ---------------------------------------------------------------------------
// Cross-tenant and cross-agent isolation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sched_tools_cannot_see_or_touch_other_tenants() {
    let rig = Rig::new().await;
    let theirs = rig
        .admin_schedule(
            &rig.foreign,
            ScheduleDelivery::channel(FakeChannel::KIND, CHAN_B),
            "tenant-b-confidential-prompt",
        )
        .await;
    // Tenant B's agent also has a pending proposal.
    let b_out = rig
        .call_as(
            &rig.foreign,
            &origin(BOB, CHAN_B, "tb"),
            SCHEDULE_PROPOSE,
            create("tenant-b-pending-prompt"),
        )
        .await;
    assert!(!b_out.is_error, "{}", b_out.content);

    let list = rig.call(SCHEDULE_LIST, json!({})).await;
    assert!(!list.is_error, "{}", list.content);
    assert!(!list.content.contains("tenant-b"), "{}", list.content);

    let pause = rig
        .call(SCHEDULE_PAUSE, json!({"schedule_id": theirs.to_string()}))
        .await;
    assert!(pause.is_error, "{}", pause.content);
    for input in [
        json!({"kind": "update", "schedule_id": theirs.to_string(), "prompt": "hijack"}),
        json!({"kind": "delete", "schedule_id": theirs.to_string()}),
        json!({"kind": "resume", "schedule_id": theirs.to_string()}),
    ] {
        let out = rig.call(SCHEDULE_PROPOSE, input.clone()).await;
        assert!(out.is_error, "{input}: {}", out.content);
    }
    // A channel of tenant B as destination.
    let out = rig
        .call(
            SCHEDULE_PROPOSE,
            json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x", "channel_id": CHAN_B}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);

    assert_eq!(
        rig.status(&rig.foreign, theirs).await,
        ScheduleStatus::Active
    );
    assert_eq!(rig.pending(&rig.foreign).await.len(), 1);
    assert!(rig.pending(&rig.agent).await.is_empty());
    // Tenant A's service cannot see tenant B's proposal either.
    let b_prop = rig.pending(&rig.foreign).await.remove(0);
    assert!(matches!(
        rig.scheduler.service(rig.ta).proposal(b_prop.id).await,
        Err(ScheduleError::ProposalNotFound)
    ));
    let _ = rig.tb;
}

#[tokio::test]
async fn sched_tools_cannot_see_or_touch_sibling_agents() {
    let rig = Rig::new().await;
    let sib = rig
        .admin_schedule(
            &rig.sibling,
            ScheduleDelivery::channel(FakeChannel::KIND, CHAN_SIB),
            "sibling-secret-prompt",
        )
        .await;
    let sib_prop = rig
        .call_as(
            &rig.sibling,
            &origin(BOB, CHAN_SIB, "ts"),
            SCHEDULE_PROPOSE,
            create("sibling-pending-prompt"),
        )
        .await;
    assert!(!sib_prop.is_error, "{}", sib_prop.content);

    let list = rig.call(SCHEDULE_LIST, json!({})).await;
    assert!(!list.content.contains("sibling-"), "{}", list.content);
    assert!(!list.content.contains(&sib.to_string()) || list.content.contains("no schedules"));

    let pause = rig
        .call(SCHEDULE_PAUSE, json!({"schedule_id": sib.to_string()}))
        .await;
    assert!(pause.is_error, "{}", pause.content);
    assert_eq!(rig.status(&rig.sibling, sib).await, ScheduleStatus::Active);

    // Its own schedule pointing at the sibling's channel.
    let mine = rig
        .admin_schedule(
            &rig.agent,
            ScheduleDelivery::channel(FakeChannel::KIND, CHAN_A1),
            "mine",
        )
        .await;
    let out = rig
        .call(
            SCHEDULE_PROPOSE,
            json!({"kind": "update", "schedule_id": mine.to_string(), "channel_id": CHAN_SIB}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    // Another bound channel of the same agent is fine.
    let out = rig
        .call(
            SCHEDULE_PROPOSE,
            json!({"kind": "update", "schedule_id": mine.to_string(), "channel_id": CHAN_A2}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(rig.pending(&rig.agent).await.len(), 1);
}

// ---------------------------------------------------------------------------
// Requester and direct-message recipient
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sched_tools_requester_and_dm_recipient_come_from_the_message() {
    let rig = Rig::new().await;
    let dm = json!({"kind": "create", "cron": "0 9 * * *", "prompt": "news",
                    "delivery": "direct_message"});
    let alice = rig
        .call_as(
            &rig.agent,
            &origin(ALICE, CHAN_A1, "ta"),
            SCHEDULE_PROPOSE,
            dm.clone(),
        )
        .await;
    let bob = rig
        .call_as(
            &rig.agent,
            &origin(BOB, CHAN_A2, "tb"),
            SCHEDULE_PROPOSE,
            dm,
        )
        .await;
    assert!(
        !alice.is_error && !bob.is_error,
        "{} / {}",
        alice.content,
        bob.content
    );
    let pending = rig.pending(&rig.agent).await;
    assert_eq!(pending.len(), 2);
    for (p, who, chan, thread) in [
        (&pending[0], ALICE, CHAN_A1, "ta"),
        (&pending[1], BOB, CHAN_A2, "tb"),
    ] {
        assert_eq!(p.requested_by, who);
        let d = p.payload.draft.as_ref().unwrap();
        assert_eq!(d.channel_key, who, "DM recipient is the requester");
        assert!(
            ScheduleDelivery::from_stored(&d.channel_kind, &d.channel_key).is_direct_message(),
            "{d:?}"
        );
        assert_eq!(p.origin.channel_id.as_deref(), Some(chan));
        assert_eq!(p.origin.thread_id.as_deref(), Some(thread));
        assert_eq!(p.status, ProposalStatus::Pending);
    }

    // Every way of naming somebody else fails and creates nothing.
    for input in [
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x",
               "delivery": "direct_message", "recipient": BOB}),
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x",
               "delivery": "direct_message", "user_id": BOB}),
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x",
               "delivery": "direct_message", "requester": BOB}),
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x",
               "delivery": "direct_message", "requested_by": BOB}),
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x",
               "delivery": "direct_message", "channel_id": BOB}),
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x",
               "delivery": format!("direct_message:{BOB}")}),
        // A user id given as a channel: not a bound channel.
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x",
               "delivery": "channel", "channel_id": BOB}),
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "x",
               "origin": {"thread_id": "elsewhere"}}),
    ] {
        let out = rig
            .call_as(
                &rig.agent,
                &origin(ALICE, CHAN_A1, "ta"),
                SCHEDULE_PROPOSE,
                input.clone(),
            )
            .await;
        assert!(out.is_error, "{input}: {}", out.content);
    }
    assert_eq!(rig.pending(&rig.agent).await.len(), 2);
    assert_eq!(rig.cards_len(), 2);
}

#[tokio::test]
async fn sched_tools_update_to_dm_targets_the_requester_not_the_old_recipient() {
    let rig = Rig::new().await;
    // An admin's own DM schedule.
    let id = rig
        .admin_schedule(
            &rig.agent,
            ScheduleDelivery::direct_message(FakeChannel::KIND, ADMIN),
            "admin digest",
        )
        .await;
    let out = rig
        .call_as(
            &rig.agent,
            &origin(BOB, CHAN_A1, "t"),
            SCHEDULE_PROPOSE,
            json!({"kind": "update", "schedule_id": id.to_string(), "delivery": "direct_message"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let p = rig.pending(&rig.agent).await.remove(0);
    let d = p.payload.draft.unwrap();
    assert_eq!(d.channel_key, BOB);
    assert_eq!(p.requested_by, BOB);
}

// ---------------------------------------------------------------------------
// Pause, approval and the card hook
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sched_tools_pause_direct_but_resume_needs_admin_approval() {
    let rig = Rig::new().await;
    let id = rig
        .admin_schedule(
            &rig.agent,
            ScheduleDelivery::channel(FakeChannel::KIND, CHAN_A1),
            "report",
        )
        .await;
    let out = rig
        .call(SCHEDULE_PAUSE, json!({"schedule_id": id.to_string()}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(rig.status(&rig.agent, id).await, ScheduleStatus::Paused);
    assert!(
        rig.pending(&rig.agent).await.is_empty(),
        "pause needs no proposal"
    );

    // An agent actor cannot resume, delete, run, create or update directly.
    let svc = rig.svc(&rig.agent);
    let agent_actor = Actor::Agent {
        run_id: "r".into(),
        requester: ALICE.into(),
    };
    assert!(matches!(
        svc.resume_by(&rig.agent.id, &agent_actor, id).await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        svc.delete_by(&rig.agent.id, &agent_actor, id).await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        svc.run_now_by(&rig.agent.id, &agent_actor, id).await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        svc.update(
            &rig.agent.id,
            &agent_actor,
            id,
            ScheduleChanges {
                prompt: Some("x".into()),
                ..Default::default()
            }
        )
        .await,
        Err(ScheduleError::AgentNotAllowed)
    ));

    let out = rig
        .call(
            SCHEDULE_PROPOSE,
            json!({"kind": "resume", "schedule_id": id.to_string()}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(rig.status(&rig.agent, id).await, ScheduleStatus::Paused);
    let p = rig.pending(&rig.agent).await.remove(0);

    // The requester (not an admin) rejecting through the service is the
    // caller's admin check; here an admin rejects, and the schedule stays
    // paused.
    let rejected = svc
        .reject(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    assert!(matches!(rejected, ProposalOutcome::Rejected(_)));
    assert_eq!(rig.status(&rig.agent, id).await, ScheduleStatus::Paused);
    // A decided proposal cannot be approved afterwards.
    let again = svc
        .approve(p.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    assert!(
        matches!(again, ProposalOutcome::AlreadyClosed(_)),
        "{again:?}"
    );
    assert_eq!(rig.status(&rig.agent, id).await, ScheduleStatus::Paused);
}

#[tokio::test]
async fn sched_tools_confirmation_text_and_card_hook() {
    let rig = Rig::new().await;
    let out = rig.call(SCHEDULE_PROPOSE, create("morning news")).await;
    assert!(!out.is_error, "{}", out.content);
    let pending = rig.pending(&rig.agent).await;
    assert_eq!(pending.len(), 1);
    let p = &pending[0];
    assert!(proposal_id_in(&out.content, p), "{}", out.content);
    assert!(
        out.content.to_lowercase().contains("approv"),
        "{}",
        out.content
    );
    assert!(out.content.contains("0 9 * * *"), "{}", out.content);
    assert!(out.content.len() < 2000, "concise: {}", out.content.len());

    let cards = rig.cards.0.lock().unwrap().clone();
    assert_eq!(cards.len(), 1, "hook called once per created proposal");
    assert_eq!(cards[0].0, rig.agent.id.to_string());
    assert_eq!(cards[0].1.id, p.id);
    assert_eq!(cards[0].1.origin.thread_id.as_deref(), Some("thread-1"));

    // Failed proposals do not trigger the hook.
    let bad = rig
        .call(
            SCHEDULE_PROPOSE,
            json!({"kind": "create", "cron": "* * * * *", "prompt": "x"}),
        )
        .await;
    assert!(bad.is_error);
    assert_eq!(rig.cards_len(), 1);

    // The pending proposal is visible to the agent.
    let list = rig.call(SCHEDULE_LIST, json!({})).await;
    assert!(proposal_id_in(&list.content, p), "{}", list.content);
}

// ---------------------------------------------------------------------------
// Limit of 10 including pending proposals; expiry
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sched_tools_cap_counts_pending_creates_and_frees_on_reject() {
    let rig = Rig::new().await;
    for i in 0..10 {
        let out = rig.call(SCHEDULE_PROPOSE, create(&format!("p{i}"))).await;
        assert!(!out.is_error, "{i}: {}", out.content);
    }
    let out = rig.call(SCHEDULE_PROPOSE, create("eleventh")).await;
    assert!(out.is_error, "{}", out.content);
    assert_eq!(rig.pending(&rig.agent).await.len(), 10);
    // The limit is per agent: the sibling can still propose.
    let sib = rig
        .call_as(
            &rig.sibling,
            &origin(ALICE, CHAN_SIB, "s"),
            SCHEDULE_PROPOSE,
            create("s"),
        )
        .await;
    assert!(!sib.is_error, "{}", sib.content);

    let first = rig.pending(&rig.agent).await.remove(0);
    rig.svc(&rig.agent)
        .reject(first.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let out = rig.call(SCHEDULE_PROPOSE, create("after reject")).await;
    assert!(!out.is_error, "{}", out.content);
}

#[tokio::test]
async fn sched_tools_cap_ignores_non_create_proposals() {
    let rig = Rig::new().await;
    let mut ids = Vec::new();
    for i in 0..9 {
        ids.push(
            rig.admin_schedule(
                &rig.agent,
                ScheduleDelivery::channel(FakeChannel::KIND, CHAN_A1),
                &format!("s{i}"),
            )
            .await,
        );
    }
    let upd = rig
        .call(
            SCHEDULE_PROPOSE,
            json!({"kind": "update", "schedule_id": ids[0].to_string(), "prompt": "changed"}),
        )
        .await;
    assert!(!upd.is_error, "{}", upd.content);
    let del = rig
        .call(
            SCHEDULE_PROPOSE,
            json!({"kind": "delete", "schedule_id": ids[1].to_string()}),
        )
        .await;
    assert!(!del.is_error, "{}", del.content);
    let out = rig.call(SCHEDULE_PROPOSE, create("tenth")).await;
    assert!(
        !out.is_error,
        "9 schedules + 1 create = 10: {}",
        out.content
    );
    let out = rig.call(SCHEDULE_PROPOSE, create("eleventh")).await;
    assert!(out.is_error, "{}", out.content);
}

#[tokio::test]
async fn sched_tools_expired_proposals_free_the_slot_and_cannot_be_approved() {
    let rig = Rig::new().await;
    for i in 0..10 {
        let out = rig.call(SCHEDULE_PROPOSE, create(&format!("p{i}"))).await;
        assert!(!out.is_error, "{i}: {}", out.content);
    }
    let old = rig.pending(&rig.agent).await;
    rig.clock
        .advance(chrono::Duration::hours(24) + chrono::Duration::minutes(1));

    // Even before the sweep, expired proposals no longer count.
    let out = rig.call(SCHEDULE_PROPOSE, create("fresh")).await;
    assert!(!out.is_error, "{}", out.content);

    // Approving an expired proposal applies nothing.
    let svc = rig.svc(&rig.agent);
    let outcome = svc
        .approve(old[0].id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            ProposalOutcome::Expired(_) | ProposalOutcome::AlreadyClosed(_)
        ),
        "{outcome:?}"
    );
    assert_eq!(outcome.proposal().status, ProposalStatus::Expired);
    assert!(svc.list(&rig.agent.id).await.unwrap().is_empty());

    // After the tick sweep, only the fresh proposal is pending and listed.
    rig.scheduler.tick().await.unwrap();
    rig.scheduler.wait_idle().await;
    let pending = rig.pending(&rig.agent).await;
    assert_eq!(pending.len(), 1);
    let list = rig.call(SCHEDULE_LIST, json!({})).await;
    for p in &old {
        assert!(!proposal_id_in(&list.content, p), "{}", list.content);
    }
    assert!(
        proposal_id_in(&list.content, &pending[0]),
        "{}",
        list.content
    );
}

// ---------------------------------------------------------------------------
// Approved DM schedules: delivery and no fallback
// ---------------------------------------------------------------------------

async fn approved_dm_schedule(rig: &Rig) -> ScheduleId {
    let out = rig
        .call(
            SCHEDULE_PROPOSE,
            json!({"kind": "create", "cron": "0 9 * * *", "timezone": "Asia/Taipei",
                   "prompt": "dm digest", "delivery": "direct_message"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let p = rig.pending(&rig.agent).await.remove(0);
    let outcome = rig
        .svc(&rig.agent)
        .approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    match outcome {
        ProposalOutcome::Approved { proposal, .. } => proposal.result_schedule.unwrap(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn sched_tools_approved_dm_schedule_delivers_to_requester_only() {
    let rig = Rig::new().await;
    let id = approved_dm_schedule(&rig).await;
    let info = rig
        .svc(&rig.agent)
        .list(&rig.agent.id)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == id)
        .unwrap();
    assert_eq!(info.created_by, ALICE, "created for the requester");

    rig.provider.push_response(text_response("your digest"));
    // 09:00 Asia/Taipei is 01:00 UTC.
    rig.clock.advance(chrono::Duration::hours(2));
    rig.scheduler.tick().await.unwrap();
    rig.scheduler.wait_idle().await;
    let sent = rig.channel.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    match &sent[0].0 {
        OutboundTarget::DirectMessage { user_id, .. } => assert_eq!(user_id, ALICE),
        other => panic!("expected a DM, got {other:?}"),
    }
}

#[tokio::test]
async fn sched_tools_failed_dm_never_falls_back_to_a_channel() {
    let rig = Rig::new().await;
    let id = approved_dm_schedule(&rig).await;
    rig.channel
        .fail_direct_messages(Some("Cannot send messages to this user (50007)"));
    rig.provider.push_response(text_response("your digest"));
    rig.clock.advance(chrono::Duration::hours(2));
    rig.scheduler.tick().await.unwrap();
    rig.scheduler.wait_idle().await;

    let sent = rig.channel.sent.lock().unwrap().clone();
    assert!(
        sent.is_empty(),
        "nothing may be posted anywhere when the DM fails: {sent:?}"
    );
    // The failure is visible to the agent's list.
    let list = rig.call(SCHEDULE_LIST, json!({})).await;
    assert!(list.content.contains(&id.to_string()), "{}", list.content);
    assert!(list.content.contains("delivery failed"), "{}", list.content);
}
