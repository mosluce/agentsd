//! Acceptance tests (multi-tenancy wave 2, track C, round 2): the tenant
//! aware runner, black-box through the public API.
//!
//! Round 2 focuses on edges round 1 did not reach: suspension / resumption
//! round trips, cancellation of runs queued behind a conversation, permits
//! freed by cancellation, lowering limits while runs are in flight,
//! waiters of a saturated tenant vs. the global limit, quota crossed by
//! parallel runs, UTC month rollover through the runner, provider-specific
//! price availability, stale specs, foreign `AgentChanged` events and the
//! bot token across the whole tenant lifecycle.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{
    FakeProvider, response, text_response, tool_use, tool_use_response,
};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing, RunOutcome, RunResult,
};
use agents_core::agent::Effort;
use agents_core::config::{PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::sandbox::NetworkMode;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentKey, AgentSpec, ResourceLimits, TenantId};
use agents_model::{
    CreateOutcome, MessagesRequest, MessagesResponse, ModelProvider, ProviderKind, StopReason,
};
use agents_scheduler::ScheduledRunner;
use agents_store::{AgentDefinition, MasterKey, NewBot, Schedule, ScheduleId, SecretString, Store};
use agents_tenancy::{
    AgentDirectory, DirectoryConfig, Now, QuotaTracker, RunLimiter, TenantEvent, agent_dir,
    tenant_dir,
};
use agentsd::messages;
use agentsd::runner::{AgentRunner, RunnerDeps};
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{Semaphore, watch};

const MODEL: &str = "claude-opus-5-5";
/// Cost of one scripted response of the fake provider (100 in / 10 out
/// tokens at 4 / 20 USD per Mtok).
const CALL_COST: u64 = 600;
const BIG_QUOTA: u64 = 50_000_000;
const BOT_TOKEN: &str = "MTA5ODc2NTQzMjE.Gx-acceptance.bot-token-SECRET-do-not-leak";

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
        instructions: format!("You are agent {slug}."),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

// --------------------------------------------------------------- providers

struct GateState {
    active: AtomicUsize,
    max_active: AtomicUsize,
    calls: Mutex<Vec<String>>,
    script: Mutex<VecDeque<MessagesResponse>>,
    release: Semaphore,
}

/// A provider whose calls block until the test releases them. Each call
/// returns the next scripted response (or a plain text reply).
#[derive(Clone)]
struct Gate(Arc<GateState>);

impl Gate {
    fn new() -> Self {
        Self(Arc::new(GateState {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
            script: Mutex::new(VecDeque::new()),
            release: Semaphore::new(0),
        }))
    }
    fn active(&self) -> usize {
        self.0.active.load(Ordering::SeqCst)
    }
    fn max_active(&self) -> usize {
        self.0.max_active.load(Ordering::SeqCst)
    }
    fn calls(&self) -> Vec<String> {
        self.0.calls.lock().unwrap().clone()
    }
    fn calls_with(&self, marker: &str) -> usize {
        self.calls().iter().filter(|c| c.contains(marker)).count()
    }
    fn release(&self, n: usize) {
        self.0.release.add_permits(n);
    }
    fn script(&self, r: MessagesResponse) {
        self.0.script.lock().unwrap().push_back(r);
    }
}

struct ActiveGuard(Arc<GateState>);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ModelProvider for Gate {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        let n = self.0.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.max_active.fetch_max(n, Ordering::SeqCst);
        let _g = ActiveGuard(self.0.clone());
        self.0.calls.lock().unwrap().push(format!(
            "{}\n{}",
            serde_json::to_string(&req.system).unwrap(),
            serde_json::to_string(&req.messages).unwrap()
        ));
        self.0.release.acquire().await.unwrap().forget();
        let resp = self
            .0
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| text_response("ok"));
        let usage = resp.usage;
        CreateOutcome {
            result: Ok(resp),
            attempts: vec![usage],
        }
    }
}

// --------------------------------------------------------------------- rig

struct Rig {
    dir: tempfile::TempDir,
    store: Store,
    directory: Arc<AgentDirectory>,
    runner: Arc<AgentRunner>,
    sandbox: FakeToolSandbox,
    _shutdown: watch::Sender<bool>,
    a: TenantId,
    b: TenantId,
}

struct RigOpts {
    global: usize,
    per_tenant: usize,
    quota: u64,
    now: Option<Now>,
}

impl Default for RigOpts {
    fn default() -> Self {
        Self {
            global: 10,
            per_tenant: 10,
            quota: BIG_QUOTA,
            now: None,
        }
    }
}

impl Rig {
    async fn new(provider: Arc<dyn ModelProvider>, opts: RigOpts) -> Self {
        Self::build(provider, opts, |_, _, _| async {}).await
    }

    /// `before` runs against the store after the tenants exist and before
    /// the directory, quota tracker, limiter and runner are built (i.e.
    /// "before the daemon started").
    async fn build<F, Fut>(provider: Arc<dyn ModelProvider>, opts: RigOpts, before: F) -> Self
    where
        F: FnOnce(Store, TenantId, TenantId) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let a = store.operator().create_tenant("A", "oa").await.unwrap().id;
        let b = store.operator().create_tenant("B", "ob").await.unwrap().id;
        before(store.clone(), a, b).await;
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
        let quota = Arc::new(match opts.now {
            Some(now) => QuotaTracker::with_clock(store.clone(), opts.quota, now),
            None => QuotaTracker::new(store.clone(), opts.quota),
        });
        quota.rebuild().await.unwrap();
        let limiter = Arc::new(RunLimiter::new(store.clone(), opts.global, opts.per_tenant));
        let sandbox = FakeToolSandbox::new();
        let (shutdown, shutdown_rx) = watch::channel(false);
        let runner = AgentRunner::new(RunnerDeps {
            agent_loop: AgentLoop::new(
                provider,
                store.clone(),
                pricing(),
                LoopLimits {
                    run_timeout: Duration::from_secs(30),
                    ..LoopLimits::default()
                },
            ),
            store: store.clone(),
            directory: directory.clone(),
            quota,
            limiter,
            sandbox: Arc::new(sandbox.clone()),
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
            image_generation: None,
            sandbox_tools: agents_agent_loop::tools::sandbox_tools(),
            shutdown: shutdown_rx,
        });
        Self {
            dir,
            store,
            directory,
            runner,
            sandbox,
            _shutdown: shutdown,
            a,
            b,
        }
    }

    async fn agent(&self, tenant: TenantId, slug: &str) -> AgentSpec {
        self.directory.create(tenant, def(slug)).await.unwrap()
    }

    fn spawn_key(
        &self,
        tenant: TenantId,
        key: AgentKey,
        conversation: &str,
        text: &str,
    ) -> tokio::task::JoinHandle<RunOutcome> {
        let runner = self.runner.clone();
        let target = ConversationTarget::Continue {
            channel_kind: "discord".into(),
            conversation_key: conversation.into(),
        };
        let text = text.to_owned();
        tokio::spawn(async move {
            runner
                .run_agent(tenant, key, target, text, MessageContext::default())
                .await
        })
    }

    fn spawn(
        &self,
        agent: &AgentSpec,
        conversation: &str,
        text: &str,
    ) -> tokio::task::JoinHandle<RunOutcome> {
        self.spawn_key(agent.tenant_id, agent.key, conversation, text)
    }

    async fn run(&self, agent: &AgentSpec, conversation: &str, text: &str) -> RunOutcome {
        finish(self.spawn(agent, conversation, text)).await
    }

    async fn month_calls(&self, tenant: TenantId) -> u64 {
        self.store
            .tenant(tenant)
            .month_usage(chrono::Utc::now())
            .await
            .unwrap()
            .calls
    }
}

async fn until(what: &str, cond: impl Fn() -> bool) {
    for _ in 0..500 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

async fn finish(h: tokio::task::JoinHandle<RunOutcome>) -> RunOutcome {
    tokio::time::timeout(Duration::from_secs(10), h)
        .await
        .expect("run finished in time")
        .unwrap()
}

fn text_of(out: &RunOutcome) -> String {
    messages::outcome_text(out, Duration::from_secs(60))
}

/// Starts a run that has a container and hangs in its second model call.
async fn hanging_run(
    rig: &Rig,
    fake: &FakeProvider,
    agent: &AgentSpec,
    conv: &str,
) -> tokio::task::JoinHandle<RunOutcome> {
    fake.push_response(tool_use_response(&[(
        "t1",
        "bash",
        json!({"command": "ls"}),
    )]));
    fake.push_hang();
    let started = rig.sandbox.started().len();
    let h = rig.spawn(agent, conv, "work");
    until("container started", || {
        rig.sandbox.started().len() > started
    })
    .await;
    until("second model call in flight", || fake.remaining() == 0).await;
    h
}

fn bump_now(offset: Arc<Mutex<chrono::Duration>>) -> Now {
    Arc::new(move || chrono::Utc::now() + *offset.lock().unwrap())
}

/// A `Write` sink shared with the test.
#[derive(Clone, Default)]
struct LogSink(Arc<Mutex<Vec<u8>>>);

impl io::Write for LogSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl LogSink {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

fn schedule_for(tenant: TenantId, agent: &AgentSpec) -> Schedule {
    Schedule {
        id: ScheduleId(uuid::Uuid::new_v4()),
        tenant_id: tenant,
        agent_key: agent.key,
        cron: "0 9 * * *".into(),
        timezone: "UTC".into(),
        prompt: "daily".into(),
        channel_kind: "discord".into(),
        channel_key: "123".into(),
        paused: false,
        next_run_at: chrono::Utc::now(),
        created_by: "u".into(),
        created_at: chrono::Utc::now(),
    }
}

// ------------------------------------------------ suspension round trip

/// tenant-management: a resumed tenant runs again; a `Resumed` event alone
/// (the store still says suspended) does not let it run (fail closed).
#[tokio::test]
async fn resume_requires_store_status_and_event() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let x = rig.agent(rig.a, "x").await;

    assert!(rig.store.operator().suspend(rig.a).await.unwrap());
    rig.runner
        .handle_tenant_event(TenantEvent::Suspended { tenant_id: rig.a })
        .await;
    fake.push_response(text_response("never"));
    let out = rig.run(&x, "c", "hi").await;
    assert!(!out.result.is_success(), "{:?}", out.result);
    assert_eq!(fake.request_count(), 0);

    // A stray Resumed event while the store still says suspended.
    rig.runner
        .handle_tenant_event(TenantEvent::Resumed { tenant_id: rig.a })
        .await;
    let out = rig.run(&x, "c", "hi").await;
    assert!(
        !out.result.is_success(),
        "suspended in the store but ran: {:?}",
        out.result
    );
    assert_eq!(fake.request_count(), 0);
    assert!(rig.sandbox.started().is_empty());

    // Real resumption.
    assert!(rig.store.operator().resume(rig.a).await.unwrap());
    rig.runner
        .handle_tenant_event(TenantEvent::Resumed { tenant_id: rig.a })
        .await;
    let out = rig.run(&x, "c", "hi").await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(fake.request_count(), 1);
}

/// Suspending tenant A does not stop or refuse tenant B.
#[tokio::test]
async fn suspending_one_tenant_leaves_the_other_running() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    let hb = hanging_run(&rig, &fake, &xb, "c").await;
    assert!(rig.store.operator().suspend(rig.a).await.unwrap());
    rig.runner
        .handle_tenant_event(TenantEvent::Suspended { tenant_id: rig.a })
        .await;
    settle().await;
    assert!(!hb.is_finished(), "B's run must survive A's suspension");
    assert_eq!(rig.sandbox.live_sessions(), 1);
    let out = rig.run(&xa, "c", "hi").await;
    assert!(!out.result.is_success());
    rig.runner
        .handle_tenant_event(TenantEvent::Suspended { tenant_id: rig.b })
        .await;
    assert_eq!(finish(hb).await.result, RunResult::Stopped);
    assert_eq!(rig.sandbox.live_sessions(), 0);
}

// ------------------------------------------------------- cancellation

/// Deleting an agent also stops a run queued behind another run of the
/// same conversation; the queued run never calls the model or starts a
/// container.
#[tokio::test]
async fn delete_stops_run_queued_behind_same_conversation() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let x = rig.agent(rig.a, "x").await;
    let first = hanging_run(&rig, &fake, &x, "same").await;
    let requests = fake.request_count();
    fake.push_response(text_response("must not be produced"));
    let queued = rig.spawn(&x, "same", "second");
    settle().await;
    assert!(!queued.is_finished(), "fixture: second run waits its turn");
    assert_eq!(fake.request_count(), requests);

    assert!(rig.directory.delete(rig.a, x.key).await.unwrap());
    assert_eq!(finish(first).await.result, RunResult::Stopped);
    let out = finish(queued).await;
    assert_eq!(out.result, RunResult::Stopped);
    assert_eq!(out.model_calls, 0);
    assert_eq!(fake.request_count(), requests, "queued run never called");
    assert_eq!(rig.sandbox.started().len(), 1);
    assert_eq!(rig.sandbox.live_sessions(), 0);
    assert!(rig.sandbox.dropped_without_stop().is_empty());
    assert_eq!(rig.runner.active_runs(), 0);
    assert!(!agent_dir(rig.dir.path(), rig.a, x.key).exists());
}

/// A cancelled run gives back its tenant slot: with a per-tenant limit of
/// 1, another agent of the tenant starts as soon as the first agent is
/// deleted.
#[tokio::test]
async fn cancelled_run_frees_its_tenant_slot() {
    let fake = FakeProvider::new();
    let rig = Rig::new(
        Arc::new(fake.clone()),
        RigOpts {
            per_tenant: 1,
            ..RigOpts::default()
        },
    )
    .await;
    let doomed = rig.agent(rig.a, "doomed").await;
    let other = rig.agent(rig.a, "other").await;
    let h = hanging_run(&rig, &fake, &doomed, "c").await;
    fake.push_response(text_response("other ran"));
    let waiting = rig.spawn(&other, "c", "hi");
    settle().await;
    assert!(!waiting.is_finished(), "fixture: tenant limit of 1 holds");

    assert!(rig.directory.delete(rig.a, doomed.key).await.unwrap());
    assert_eq!(finish(h).await.result, RunResult::Stopped);
    let out = finish(waiting).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(text_of(&out), "other ran");
}

/// Deleting a tenant twice (event replayed by the log poller) is harmless
/// and leaves the other tenant's same-slug agent and files alone.
#[tokio::test]
async fn tenant_deleted_event_is_idempotent_and_scoped() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    std::fs::write(xb.workspace_dir.join("keep.txt"), "b").unwrap();
    let h = hanging_run(&rig, &fake, &xa, "c").await;
    rig.store.tenant(rig.a).delete_tenant().await.unwrap();
    for _ in 0..2 {
        rig.runner
            .handle_tenant_event(TenantEvent::Deleted { tenant_id: rig.a })
            .await;
    }
    assert_eq!(finish(h).await.result, RunResult::Stopped);
    assert_eq!(rig.sandbox.live_sessions(), 0);
    assert!(!tenant_dir(rig.dir.path(), rig.a).exists());
    assert!(xb.workspace_dir.join("keep.txt").is_file());
    assert!(rig.directory.get_in(rig.b, xb.key).is_some());
    // A run with A's stale spec is refused.
    fake.push_response(text_response("never"));
    let before = fake.request_count();
    let out = rig.run(&xa, "c", "hi").await;
    assert!(!out.result.is_success());
    assert_eq!(fake.request_count(), before);
    // B still runs.
    let out = rig.run(&xb, "c", "hi").await;
    assert!(out.result.is_success(), "{:?}", out.result);
}

/// A scheduled run holding the spec of an agent deleted since is not run.
#[tokio::test]
async fn scheduled_run_of_deleted_agent_is_not_run() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let x = rig.agent(rig.a, "x").await;
    let schedule = schedule_for(rig.a, &x);
    assert!(rig.directory.delete(rig.a, x.key).await.unwrap());
    fake.push_response(text_response("never"));
    let run = ScheduledRunner::run(rig.runner.as_ref(), &x, &schedule).await;
    assert!(!run.succeeded);
    assert_eq!(fake.request_count(), 0);
    assert!(rig.sandbox.started().is_empty());
    assert!(!x.workspace_dir.exists(), "no workspace recreated");
}

// -------------------------------------------------------- concurrency

/// Lowering a tenant's limit while it has runs in flight: no new run of
/// the tenant starts until it is below the new limit.
#[tokio::test]
async fn lowering_limit_with_runs_in_flight_holds_new_runs() {
    let gate = Gate::new();
    let rig = Rig::new(
        Arc::new(gate.clone()),
        RigOpts {
            per_tenant: 2,
            ..RigOpts::default()
        },
    )
    .await;
    let x = rig.agent(rig.a, "x").await;
    let h1 = rig.spawn(&x, "c1", "one");
    let h2 = rig.spawn(&x, "c2", "two");
    until("two runs in flight", || gate.active() == 2).await;

    assert!(
        rig.store
            .operator()
            .set_max_concurrent_runs(rig.a, Some(1))
            .await
            .unwrap()
    );
    rig.runner
        .handle_tenant_event(TenantEvent::LimitsChanged { tenant_id: rig.a })
        .await;
    let h3 = rig.spawn(&x, "c3", "three");
    settle().await;
    assert_eq!(gate.active(), 2);
    assert_eq!(gate.calls_with("three"), 0);

    // One finishes: still 1 running = new limit, the third must wait.
    gate.release(1);
    until("one run done", || h1.is_finished() || h2.is_finished()).await;
    settle().await;
    assert_eq!(
        gate.calls_with("three"),
        0,
        "the third run started while the tenant was at its lowered limit"
    );
    // The other finishes: now the third may start.
    gate.release(1);
    until("third run starts", || gate.calls_with("three") == 1).await;
    assert_eq!(gate.max_active(), 2);
    gate.release(1);
    assert!(finish(h1).await.result.is_success());
    assert!(finish(h2).await.result.is_success());
    assert!(finish(h3).await.result.is_success());
}

/// Many queued runs of a tenant at its own limit do not hold platform
/// permits: another tenant still starts immediately, and the global limit
/// is never exceeded.
#[tokio::test]
async fn saturated_tenant_waiters_do_not_hold_global_permits() {
    let gate = Gate::new();
    let rig = Rig::new(
        Arc::new(gate.clone()),
        RigOpts {
            global: 2,
            per_tenant: 1,
            ..RigOpts::default()
        },
    )
    .await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    let mut a_runs = vec![rig.spawn(&xa, "a0", "A-0")];
    until("A's first run", || gate.active() == 1).await;
    for i in 1..5 {
        a_runs.push(rig.spawn(&xa, &format!("a{i}"), &format!("A-{i}")));
    }
    settle().await;
    let hb = rig.spawn(&xb, "b", "B-0");
    until("B starts right away", || gate.calls_with("B-0") == 1).await;
    assert_eq!(gate.active(), 2);

    gate.release(10);
    for h in a_runs {
        assert!(finish(h).await.result.is_success());
    }
    assert!(finish(hb).await.result.is_success());
    assert!(gate.max_active() <= 2, "global limit exceeded");
}

// -------------------------------------------------------------- quota

/// Two parallel runs of one tenant both passed the check and are in their
/// first model call when the quota is reached (the first recorded call
/// reaches it): neither makes another model call, both containers are
/// removed, tenant B is unaffected. (The calls already in flight are the
/// documented overshoot bound.)
#[tokio::test]
async fn quota_crossed_by_parallel_runs_stops_both() {
    let gate = Gate::new();
    let rig = Rig::new(
        Arc::new(gate.clone()),
        RigOpts {
            quota: CALL_COST,
            ..RigOpts::default()
        },
    )
    .await;
    let x = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    for id in ["t1", "t2"] {
        gate.script(tool_use_response(&[(id, "bash", json!({"command": "ls"}))]));
    }
    let h1 = rig.spawn(&x, "c1", "one");
    let h2 = rig.spawn(&x, "c2", "two");
    until("both first calls in flight", || gate.active() == 2).await;
    gate.release(2);
    let o1 = finish(h1).await;
    let o2 = finish(h2).await;
    for o in [&o1, &o2] {
        assert!(
            matches!(o.result, RunResult::QuotaExhausted { .. }),
            "{:?}",
            o.result
        );
    }
    assert_eq!(gate.calls().len(), 2, "no model call after the quota");
    assert_eq!(rig.month_calls(rig.a).await, 2);
    assert_eq!(rig.sandbox.live_sessions(), 0);
    assert!(rig.sandbox.dropped_without_stop().is_empty());

    gate.release(1);
    assert!(rig.run(&xb, "c", "b").await.result.is_success());
}

/// agent-runtime「執行中達到額度」: the reply carries the text the model
/// produced before the stop and explains the quota.
#[tokio::test]
async fn quota_stop_mid_run_keeps_produced_text() {
    let fake = FakeProvider::new();
    let rig = Rig::new(
        Arc::new(fake.clone()),
        RigOpts {
            quota: CALL_COST,
            ..RigOpts::default()
        },
    )
    .await;
    let x = rig.agent(rig.a, "x").await;
    fake.push_response(response(
        vec![
            json!({"type": "text", "text": "PARTIAL-ANSWER-SO-FAR"}),
            tool_use("t1", "bash", json!({"command": "ls"})),
        ],
        StopReason::ToolUse,
    ));
    fake.push_response(text_response("must not be produced"));
    let out = rig.run(&x, "c", "go").await;
    assert!(
        matches!(out.result, RunResult::QuotaExhausted { .. }),
        "{:?}",
        out.result
    );
    assert_eq!(fake.request_count(), 1);
    let text = text_of(&out);
    assert!(text.contains("PARTIAL-ANSWER-SO-FAR"), "{text}");
    assert!(text.to_lowercase().contains("quota"), "{text}");
    assert!(text.is_ascii(), "bot replies stay English: {text}");
    assert_eq!(rig.sandbox.live_sessions(), 0);
}

/// usage-metering「跨月重置」through the runner: an exhausted tenant runs
/// again once the UTC month changes.
#[tokio::test]
async fn month_rollover_lets_exhausted_tenant_run_again() {
    let offset = Arc::new(Mutex::new(chrono::Duration::zero()));
    let fake = FakeProvider::new();
    // billing-accounts: cycles follow the account's anchor day; anchor A's
    // account on the 1st (before the tracker loads) so its cycle ends with
    // the UTC month.
    let rig = Rig::build(
        Arc::new(fake.clone()),
        RigOpts {
            quota: CALL_COST,
            now: Some(bump_now(offset.clone())),
            ..RigOpts::default()
        },
        |store, a, _| async move {
            let account = store.operator().payer_account(a).await.unwrap().unwrap();
            assert!(
                store
                    .billing()
                    .set_anchor(account, 1, chrono::Utc::now())
                    .await
                    .unwrap()
            );
        },
    )
    .await;
    let x = rig.agent(rig.a, "x").await;
    fake.push_response(text_response("1"));
    assert!(rig.run(&x, "c", "1").await.result.is_success());
    assert!(matches!(
        rig.run(&x, "c", "2").await.result,
        RunResult::QuotaExhausted { .. }
    ));
    // Move the tracker's clock into the next UTC month.
    let now = chrono::Utc::now();
    let next = agents_store::usage::next_month_start(now);
    *offset.lock().unwrap() = (next - now) + chrono::Duration::minutes(1);
    fake.push_response(text_response("3"));
    let out = rig.run(&x, "c", "3").await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(fake.request_count(), 2);
}

// -------------------------------------------------- model availability

/// A model priced only for another provider is unavailable with the
/// provider in use: no model call, no usage, no container, English reply.
#[tokio::test]
async fn model_priced_for_other_provider_only_is_unavailable() {
    // The price table only has Anthropic prices; the provider is Bedrock.
    let fake = FakeProvider::with_kind(ProviderKind::Bedrock);
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let x = rig.agent(rig.a, "x").await;
    fake.push_response(text_response("never"));
    let out = rig.run(&x, "c", "hi").await;
    assert!(
        matches!(out.result, RunResult::ModelUnavailable { .. }),
        "{:?}",
        out.result
    );
    assert_eq!(fake.request_count(), 0);
    assert!(rig.sandbox.started().is_empty());
    assert_eq!(rig.month_calls(rig.a).await, 0);
    let text = text_of(&out);
    assert!(text.is_ascii() && text.contains("unavailable"), "{text}");
}

/// The model is checked against the definition at run start, not the spec
/// the caller holds: switching the agent to an unknown model makes the next
/// run unavailable even with a stale spec, and switching back works.
#[tokio::test]
async fn model_check_uses_current_definition() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let stale = rig.agent(rig.a, "x").await;
    let mut d = def("x");
    d.model = "claude-opus-9".into();
    rig.directory
        .update(rig.a, stale.key, d)
        .await
        .unwrap()
        .unwrap();
    fake.push_response(text_response("ok"));
    let out = rig.run(&stale, "c", "hi").await;
    assert!(
        matches!(out.result, RunResult::ModelUnavailable { .. }),
        "{:?}",
        out.result
    );
    assert_eq!(fake.request_count(), 0);
    rig.directory
        .update(rig.a, stale.key, def("x"))
        .await
        .unwrap()
        .unwrap();
    let out = rig.run(&stale, "c", "hi").await;
    assert!(out.result.is_success(), "{:?}", out.result);
}

// ------------------------------------------- external changes / events

/// An `AgentChanged` event naming tenant B with tenant A's agent key must
/// not drop or alter A's agent.
#[tokio::test]
async fn foreign_agent_changed_event_does_not_touch_other_tenant() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let xa = rig.agent(rig.a, "x").await;
    rig.runner
        .handle_tenant_event(TenantEvent::AgentChanged {
            tenant_id: rig.b,
            key: xa.key,
        })
        .await;
    assert_eq!(rig.directory.get_in(rig.a, xa.key).as_ref(), Some(&xa));
    assert!(rig.directory.get_in(rig.b, xa.key).is_none());
    assert!(rig.directory.list(rig.b).is_empty());
    assert!(xa.workspace_dir.is_dir());
    fake.push_response(text_response("ok"));
    assert!(rig.run(&xa, "c", "hi").await.result.is_success());
    // Running A's key as tenant B is still refused.
    let out = finish(rig.spawn_key(rig.b, xa.key, "c", "hi")).await;
    assert!(!out.result.is_success());
}

/// Changes made by another process (directly in the store) reach the
/// runner through `AgentChanged`: a new agent becomes runnable, a deleted
/// one stops being runnable.
#[tokio::test]
async fn external_agent_changes_apply_via_event() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let record = rig
        .store
        .tenant(rig.a)
        .create_agent(def("ext"))
        .await
        .unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::AgentChanged {
            tenant_id: rig.a,
            key: record.key,
        })
        .await;
    let spec = rig
        .directory
        .by_slug(rig.a, &AgentId::new("ext").unwrap())
        .expect("externally created agent is visible after the event");
    assert_eq!(spec.key, record.key);
    assert!(
        spec.workspace_dir
            .starts_with(tenant_dir(rig.dir.path(), rig.a))
    );
    fake.push_response(text_response("ok"));
    assert!(rig.run(&spec, "c", "hi").await.result.is_success());

    assert!(
        rig.store
            .tenant(rig.a)
            .delete_agent(record.key)
            .await
            .unwrap()
    );
    rig.runner
        .handle_tenant_event(TenantEvent::AgentChanged {
            tenant_id: rig.a,
            key: record.key,
        })
        .await;
    assert!(rig.directory.get_in(rig.a, record.key).is_none());
    fake.push_response(text_response("never"));
    let before = fake.request_count();
    let out = rig.run(&spec, "c", "hi").await;
    assert!(!out.result.is_success());
    assert_eq!(fake.request_count(), before);
}

// ------------------------------------------------------------ secrets

/// The bot token stays out of logs through the whole tenant lifecycle
/// (bot registered and replaced, agent created / updated / deleted,
/// limits changed, suspended, resumed, deleted), and out of everything the
/// directory exposes.
#[tokio::test]
async fn bot_token_absent_from_logs_across_tenant_lifecycle() {
    let sink = LogSink::default();
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(subscriber);

    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let master = MasterKey::from_bytes(&[9u8; 32]).unwrap();
    let new_bot = |token: &str| NewBot {
        application_id: "111".into(),
        bot_user_id: "222".into(),
        bot_name: "acme-bot".into(),
        token: SecretString::new(token),
    };
    let second = format!("{BOT_TOKEN}-rotated");
    let mut events = rig.directory.subscribe();
    rig.store
        .tenant(rig.a)
        .set_bot(&master, &new_bot(BOT_TOKEN))
        .await
        .unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::BotChanged { tenant_id: rig.a })
        .await;
    let x = rig.agent(rig.a, "x").await;
    let mut d = def("x");
    d.instructions = "updated".into();
    rig.directory.update(rig.a, x.key, d).await.unwrap();
    rig.store
        .tenant(rig.a)
        .set_bot(&master, &new_bot(&second))
        .await
        .unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::BotChanged { tenant_id: rig.a })
        .await;
    fake.push_response(text_response("ok"));
    let ok = rig.run(&x, "c", "hi").await;
    rig.runner
        .handle_tenant_event(TenantEvent::LimitsChanged { tenant_id: rig.a })
        .await;
    rig.runner
        .handle_tenant_event(TenantEvent::AgentChanged {
            tenant_id: rig.a,
            key: x.key,
        })
        .await;
    rig.runner
        .handle_tenant_event(TenantEvent::Suspended { tenant_id: rig.a })
        .await;
    rig.runner
        .handle_tenant_event(TenantEvent::Resumed { tenant_id: rig.a })
        .await;
    let listed = format!("{:?}", rig.directory.list(rig.a));
    let dir_dbg = format!("{:?}", rig.directory);
    rig.directory.delete(rig.a, x.key).await.unwrap();
    rig.store.tenant(rig.a).delete_tenant().await.unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::Deleted { tenant_id: rig.a })
        .await;
    let mut seen = Vec::new();
    while let Ok(ev) = events.try_recv() {
        seen.push(format!("{ev:?}"));
    }
    let logs = sink.text();
    assert!(!logs.is_empty());
    for (what, hay) in [
        ("logs", &logs),
        ("directory list", &listed),
        ("directory debug", &dir_dbg),
        ("directory events", &seen.join("\n")),
        ("outcome", &format!("{ok:?}")),
    ] {
        assert!(
            !hay.contains("bot-token-SECRET"),
            "bot token leaked into {what}"
        );
    }
}
