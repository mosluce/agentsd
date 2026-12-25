//! Acceptance tests (multi-tenancy wave 2, track C, round 1): the tenant
//! aware runner, black-box through the public API.
//!
//! Covers agent-runtime "全域併發上限" / "超過月度額度不開始執行",
//! usage-metering "價格表缺少模型" / "每租戶月度額度", tenant-management
//! "營運者停權與恢復租戶" / "刪除租戶", design D5 / D9 / D13 and tasks
//! 4.1-4.5: cross-tenant isolation, concurrency and quota edges,
//! cancellation cleanup, and no secret reaching logs, the model or the
//! sandbox.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing, RunOutcome, RunResult,
};
use agents_core::agent::Effort;
use agents_core::config::{PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::sandbox::NetworkMode;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentKey, AgentSpec, ResourceLimits, RunId, TenantId};
use agents_model::{CreateOutcome, MessagesRequest, MessagesResponse, ModelProvider, ProviderKind};
use agents_scheduler::ScheduledRunner;
use agents_store::{
    AgentDefinition, MasterKey, NewBot, Schedule, ScheduleId, SecretString, Store, UsageRecord,
};
use agents_tenancy::{
    AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter, TenantEvent, tenant_dir,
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
}

impl Default for RigOpts {
    fn default() -> Self {
        Self {
            global: 10,
            per_tenant: 10,
            quota: BIG_QUOTA,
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
        let quota = Arc::new(QuotaTracker::new(store.clone(), opts.quota));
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

fn usage_row(agent: AgentKey, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: "anthropic".into(),
        model: MODEL.into(),
        input_tokens: 1,
        output_tokens: 1,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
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

// ------------------------------------------------ concurrency (spec D9)

/// agent-runtime「達到併發上限」: global 2, three conversations.
#[tokio::test]
async fn spec_global_limit_two_three_conversations() {
    let gate = Gate::new();
    let rig = Rig::new(
        Arc::new(gate.clone()),
        RigOpts {
            global: 2,
            per_tenant: 10,
            ..RigOpts::default()
        },
    )
    .await;
    let x = rig.agent(rig.a, "x").await;
    let y = rig.agent(rig.b, "y").await;
    let h1 = rig.spawn(&x, "c1", "m1");
    let h2 = rig.spawn(&x, "c2", "m2");
    let h3 = rig.spawn(&y, "c3", "m3");
    until("two runs in flight", || gate.active() == 2).await;
    settle().await;
    assert_eq!(gate.active(), 2, "the third run must wait");
    assert_eq!(gate.calls().len(), 2);
    gate.release(1);
    until("third run started", || gate.calls().len() == 3).await;
    gate.release(2);
    for h in [h1, h2, h3] {
        assert!(finish(h).await.result.is_success());
    }
    assert_eq!(gate.max_active(), 2);
}

/// agent-runtime「一個租戶達到自己的上限」: per tenant 1, global 4.
#[tokio::test]
async fn spec_tenant_at_own_limit_does_not_block_other_tenant() {
    let gate = Gate::new();
    let rig = Rig::new(
        Arc::new(gate.clone()),
        RigOpts {
            global: 4,
            per_tenant: 1,
            ..RigOpts::default()
        },
    )
    .await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    let first = rig.spawn(&xa, "a1", "first-of-A");
    until("A's first run", || gate.calls_with("first-of-A") == 1).await;
    let second_a = rig.spawn(&xa, "a2", "second-of-A");
    settle().await;
    let run_b = rig.spawn(&xb, "b1", "only-of-B");
    until("B started immediately", || {
        gate.calls_with("only-of-B") == 1
    })
    .await;
    settle().await;
    assert_eq!(
        gate.calls_with("second-of-A"),
        0,
        "A's second request waits for A's first run"
    );
    // Finish B's run first: A's second must still wait for A's own slot.
    // (Both calls are blocked on the same semaphore; release one at a time
    // and check which one is still waiting.)
    gate.release(2);
    until("A's second started after a slot freed", || {
        gate.calls_with("second-of-A") == 1
    })
    .await;
    gate.release(1);
    for h in [first, second_a, run_b] {
        assert!(finish(h).await.result.is_success());
    }
}

/// A limit lowered by the operator (store + LimitsChanged event) applies to
/// runs that start later; raising it admits waiting runs.
#[tokio::test]
async fn operator_limit_change_applies_via_tenant_event() {
    let gate = Gate::new();
    let rig = Rig::new(
        Arc::new(gate.clone()),
        RigOpts {
            global: 10,
            per_tenant: 3,
            ..RigOpts::default()
        },
    )
    .await;
    let x = rig.agent(rig.a, "x").await;
    // Touch the tenant once so its semaphore exists with the default.
    gate.release(1);
    assert!(rig.run(&x, "warm", "warm").await.result.is_success());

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
    let h1 = rig.spawn(&x, "c1", "one");
    let h2 = rig.spawn(&x, "c2", "two");
    until("one run", || gate.active() == 1).await;
    settle().await;
    assert_eq!(gate.active(), 1, "lowered limit of 1 applies");

    assert!(
        rig.store
            .operator()
            .set_max_concurrent_runs(rig.a, Some(2))
            .await
            .unwrap()
    );
    rig.runner
        .handle_tenant_event(TenantEvent::LimitsChanged { tenant_id: rig.a })
        .await;
    until("raised limit admits the waiting run", || gate.active() == 2).await;
    gate.release(2);
    assert!(finish(h1).await.result.is_success());
    assert!(finish(h2).await.result.is_success());
}

/// Queued runs of the same conversation key in two tenants do not
/// serialize against each other (the key includes the tenant).
#[tokio::test]
async fn same_conversation_key_in_two_tenants_runs_in_parallel() {
    let gate = Gate::new();
    let rig = Rig::new(Arc::new(gate.clone()), RigOpts::default()).await;
    let xa = rig.agent(rig.a, "assistant").await;
    let xb = rig.agent(rig.b, "assistant").await;
    let ha = rig.spawn(&xa, "chan-1", "from-A");
    let hb = rig.spawn(&xb, "chan-1", "from-B");
    until("both runs in flight", || gate.active() == 2).await;
    gate.release(2);
    assert!(finish(ha).await.result.is_success());
    assert!(finish(hb).await.result.is_success());
}

// ---------------------------------------------- cross-tenant isolation

/// A foreign agent key (another tenant's agent) never runs.
#[tokio::test]
async fn foreign_agent_key_is_refused_without_model_or_sandbox() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let xa = rig.agent(rig.a, "x").await;
    fake.push_response(text_response("must not be produced"));
    let out = finish(rig.spawn_key(rig.b, xa.key, "c", "hi")).await;
    assert!(!out.result.is_success(), "{:?}", out.result);
    assert_eq!(out.model_calls, 0);
    assert_eq!(fake.request_count(), 0);
    assert!(rig.sandbox.started().is_empty());
    assert_eq!(rig.month_calls(rig.a).await, 0);
    assert_eq!(rig.month_calls(rig.b).await, 0);
    // A random, unknown key is refused the same way.
    let out = finish(rig.spawn_key(rig.a, AgentKey::random(), "c", "hi")).await;
    assert!(!out.result.is_success());
    assert_eq!(fake.request_count(), 0);
}

/// The same slug in two tenants: each run uses its own tenant's definition,
/// workspace and usage.
#[tokio::test]
async fn same_slug_two_tenants_use_own_definition_workspace_and_usage() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let mut da = def("assistant");
    da.instructions = "INSTRUCTIONS-OF-TENANT-A".into();
    let mut db = def("assistant");
    db.instructions = "INSTRUCTIONS-OF-TENANT-B".into();
    let xa = rig.directory.create(rig.a, da).await.unwrap();
    let xb = rig.directory.create(rig.b, db).await.unwrap();
    assert_ne!(xa.key, xb.key);
    assert_ne!(xa.workspace_dir, xb.workspace_dir);
    assert!(!xa.workspace_dir.starts_with(&xb.workspace_dir));
    assert!(!xb.workspace_dir.starts_with(&xa.workspace_dir));
    assert!(
        xa.workspace_dir
            .starts_with(tenant_dir(rig.dir.path(), rig.a))
    );
    assert!(
        xb.workspace_dir
            .starts_with(tenant_dir(rig.dir.path(), rig.b))
    );

    fake.push_response(text_response("a"));
    assert!(rig.run(&xb, "c", "q").await.result.is_success());
    // The request built for B's agent carries only B's instructions.
    let reqs = fake.requests();
    let sys = serde_json::to_string(&reqs[0].system).unwrap();
    assert!(sys.contains("INSTRUCTIONS-OF-TENANT-B"), "{sys}");
    assert!(!sys.contains("INSTRUCTIONS-OF-TENANT-A"), "{sys}");
    assert_eq!(rig.month_calls(rig.b).await, 1);
    assert_eq!(rig.month_calls(rig.a).await, 0);

    // Usage by agent of B names only B's agent key, with the slug snapshot.
    let now = chrono::Utc::now();
    let by_agent = rig
        .store
        .tenant(rig.b)
        .usage_by_agent(now - chrono::Duration::hours(1), now)
        .await
        .unwrap();
    assert_eq!(by_agent.len(), 1);
    assert_eq!(by_agent[0].agent_key, xb.key);
    assert_eq!(
        by_agent[0].agent_slug.as_ref().map(AgentId::as_str),
        Some("assistant")
    );
}

/// A change made while a run is in progress only affects runs started
/// later; the run in progress keeps its definition for its later calls.
#[tokio::test]
async fn change_during_a_run_applies_to_later_runs_only() {
    let gate = Gate::new();
    let rig = Rig::new(Arc::new(gate.clone()), RigOpts::default()).await;
    let mut d = def("x");
    d.instructions = "OLD-INSTRUCTIONS".into();
    let x = rig.directory.create(rig.a, d).await.unwrap();
    gate.script(tool_use_response(&[(
        "t1",
        "bash",
        json!({"command": "ls"}),
    )]));
    gate.script(text_response("done"));
    let h = rig.spawn(&x, "c", "go");
    until("first call", || gate.calls().len() == 1).await;
    let mut d = def("x");
    d.instructions = "NEW-INSTRUCTIONS".into();
    rig.directory
        .update(rig.a, x.key, d)
        .await
        .unwrap()
        .unwrap();
    gate.release(2);
    assert!(finish(h).await.result.is_success());
    let calls = gate.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|c| c.contains("OLD-INSTRUCTIONS")));
    gate.release(1);
    assert!(rig.run(&x, "c2", "again").await.result.is_success());
    let last = gate.calls().pop().unwrap();
    assert!(last.contains("NEW-INSTRUCTIONS"));
    assert!(!last.contains("OLD-INSTRUCTIONS"));
}

/// A disabled agent does not run.
#[tokio::test]
async fn disabled_agent_does_not_call_the_model() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let x = rig.agent(rig.a, "x").await;
    assert!(
        rig.directory
            .set_disabled(rig.a, x.key, true)
            .await
            .unwrap()
    );
    fake.push_response(text_response("never"));
    let out = rig.run(&x, "c", "hi").await;
    assert!(!out.result.is_success());
    assert_eq!(fake.request_count(), 0);
    assert!(rig.sandbox.started().is_empty());
}

// ------------------------------------------------------------- quota

/// Spend exactly equal to the quota blocks new runs: no model call, no
/// sandbox, the quota message; other tenants are unaffected.
#[tokio::test]
async fn spend_exactly_at_quota_blocks_next_run_of_that_tenant_only() {
    let fake = FakeProvider::new();
    let rig = Rig::new(
        Arc::new(fake.clone()),
        RigOpts {
            quota: CALL_COST,
            ..RigOpts::default()
        },
    )
    .await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    fake.push_response(text_response("first"));
    assert!(rig.run(&xa, "c", "one").await.result.is_success());
    let spent = rig
        .store
        .tenant(rig.a)
        .month_usage(chrono::Utc::now())
        .await
        .unwrap()
        .cost_micros;
    assert_eq!(spent, CALL_COST, "fixture: spend equals the quota exactly");

    fake.push_response(text_response("must not be produced"));
    let out = rig.run(&xa, "c", "two").await;
    assert!(
        matches!(out.result, RunResult::QuotaExhausted { .. }),
        "{:?}",
        out.result
    );
    assert_eq!(fake.request_count(), 1);
    assert_eq!(rig.sandbox.started().len(), 0);
    assert_eq!(text_of(&out), messages::TENANT_QUOTA_EXHAUSTED);
    assert_eq!(
        rig.month_calls(rig.a).await,
        1,
        "no usage for a refused run"
    );

    // Tenant B has its own quota.
    assert!(rig.run(&xb, "c", "b").await.result.is_success());
    assert_eq!(fake.request_count(), 2);
}

/// agent-runtime「執行中達到額度」: the quota is reached by the second model
/// call while the model still wants tools: no third call, the container is
/// removed, both calls are metered.
#[tokio::test]
async fn quota_reached_mid_run_stops_before_next_call_and_cleans_up() {
    let fake = FakeProvider::new();
    let rig = Rig::new(
        Arc::new(fake.clone()),
        RigOpts {
            quota: 2 * CALL_COST,
            ..RigOpts::default()
        },
    )
    .await;
    let x = rig.agent(rig.a, "x").await;
    fake.push_response(tool_use_response(&[(
        "t1",
        "bash",
        json!({"command": "ls"}),
    )]));
    fake.push_response(tool_use_response(&[(
        "t2",
        "bash",
        json!({"command": "pwd"}),
    )]));
    fake.push_response(text_response("third call must not happen"));
    let out = rig.run(&x, "c", "go").await;
    assert!(
        matches!(out.result, RunResult::QuotaExhausted { .. }),
        "{:?}",
        out.result
    );
    assert_eq!(fake.request_count(), 2, "no model call after the quota");
    assert_eq!(out.model_calls, 2);
    assert_eq!(rig.month_calls(rig.a).await, 2);
    assert_eq!(rig.sandbox.live_sessions(), 0, "container removed");
    assert!(rig.sandbox.dropped_without_stop().is_empty());
    let text = text_of(&out);
    assert!(
        text.contains("quota"),
        "the reply explains the quota: {text}"
    );
}

/// Spend recorded before the daemon started counts against the quota.
#[tokio::test]
async fn spend_from_before_startup_counts() {
    let fake = FakeProvider::new();
    let rig = Rig::build(
        Arc::new(fake.clone()),
        RigOpts {
            quota: 1_000,
            ..RigOpts::default()
        },
        |store, a, _| async move {
            let key = store.tenant(a).create_agent(def("old")).await.unwrap().key;
            store
                .tenant(a)
                .record_usage(&usage_row(key, 1_000))
                .await
                .unwrap();
        },
    )
    .await;
    let x = rig
        .directory
        .by_slug(rig.a, &AgentId::new("old").unwrap())
        .unwrap();
    fake.push_response(text_response("never"));
    let out = rig.run(&x, "c", "hi").await;
    assert!(
        matches!(out.result, RunResult::QuotaExhausted { .. }),
        "{:?}",
        out.result
    );
    assert_eq!(fake.request_count(), 0);
}

/// The operator raising an exhausted tenant's quota lets it run again
/// right away; lowering another's to its spend blocks it.
#[tokio::test]
async fn operator_quota_change_applies_immediately() {
    let fake = FakeProvider::new();
    let rig = Rig::new(
        Arc::new(fake.clone()),
        RigOpts {
            quota: CALL_COST,
            ..RigOpts::default()
        },
    )
    .await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    fake.push_response(text_response("1"));
    assert!(rig.run(&xa, "c", "1").await.result.is_success());
    assert!(matches!(
        rig.run(&xa, "c", "2").await.result,
        RunResult::QuotaExhausted { .. }
    ));

    rig.store
        .operator()
        .set_monthly_quota(rig.a, Some(BIG_QUOTA))
        .await
        .unwrap();
    // The event the daemon gets from the store's log.
    let events = rig.store.operator().events_after(0, 100).await.unwrap();
    let ev = events
        .iter()
        .rev()
        .find_map(TenantEvent::from_store)
        .expect("a runtime event for the quota change");
    assert_eq!(ev, TenantEvent::LimitsChanged { tenant_id: rig.a });
    rig.runner.handle_tenant_event(ev).await;
    fake.push_response(text_response("3"));
    assert!(rig.run(&xa, "c", "3").await.result.is_success());

    // Lowering B's quota to 0 blocks it.
    rig.store
        .operator()
        .set_monthly_quota(rig.b, Some(0))
        .await
        .unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::LimitsChanged { tenant_id: rig.b })
        .await;
    fake.push_response(text_response("never"));
    let before = fake.request_count();
    assert!(matches!(
        rig.run(&xb, "c", "b").await.result,
        RunResult::QuotaExhausted { .. }
    ));
    assert_eq!(fake.request_count(), before);
}

/// tenant-quota-topup 3.2, agent-runtime「月度額度用完改用加購」: an
/// exhausted tenant runs again once the operator tops it up (store write +
/// `QuotaChanged` event, as `agentsd tenant topup` does); runs stop again
/// when the top-up is spent too.
#[tokio::test]
async fn operator_topup_lets_an_exhausted_tenant_run_until_it_is_spent() {
    let fake = FakeProvider::new();
    let rig = Rig::new(
        Arc::new(fake.clone()),
        RigOpts {
            quota: CALL_COST,
            ..RigOpts::default()
        },
    )
    .await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    fake.push_response(text_response("1"));
    assert!(rig.run(&xa, "c", "1").await.result.is_success());
    assert!(matches!(
        rig.run(&xa, "c", "2").await.result,
        RunResult::QuotaExhausted { .. }
    ));

    let cursor = rig.store.operator().latest_event_id().await.unwrap();
    rig.store
        .operator()
        .add_quota_entry(rig.a, i64::try_from(CALL_COST).unwrap(), "test top-up")
        .await
        .unwrap()
        .unwrap();
    let events = rig
        .store
        .operator()
        .events_after(cursor, 100)
        .await
        .unwrap();
    let ev = events
        .iter()
        .find_map(TenantEvent::from_store)
        .expect("a runtime event for the top-up");
    assert_eq!(ev, TenantEvent::LimitsChanged { tenant_id: rig.a });
    rig.runner.handle_tenant_event(ev).await;

    fake.push_response(text_response("on top-up"));
    let out = rig.run(&xa, "c", "3").await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(text_of(&out), "on top-up");

    // The top-up is spent now: refused without a model call.
    fake.push_response(text_response("never"));
    let before = fake.request_count();
    let out = rig.run(&xa, "c", "4").await;
    assert!(matches!(out.result, RunResult::QuotaExhausted { .. }));
    assert_eq!(text_of(&out), messages::TENANT_QUOTA_EXHAUSTED);
    assert_eq!(fake.request_count(), before);

    // Tenant B never got a top-up.
    fake.push_response(text_response("b1"));
    assert!(rig.run(&xb, "c", "b1").await.result.is_success());
    assert!(matches!(
        rig.run(&xb, "c", "b2").await.result,
        RunResult::QuotaExhausted { .. }
    ));
}

/// A scheduled run of an exhausted tenant is not run and reports the quota.
#[tokio::test]
async fn scheduled_run_with_exhausted_quota_is_not_run() {
    let fake = FakeProvider::new();
    let rig = Rig::new(
        Arc::new(fake.clone()),
        RigOpts {
            quota: 0,
            ..RigOpts::default()
        },
    )
    .await;
    let x = rig.agent(rig.a, "x").await;
    let schedule = Schedule {
        id: ScheduleId(uuid::Uuid::new_v4()),
        tenant_id: rig.a,
        agent_key: x.key,
        cron: "0 9 * * *".into(),
        timezone: "UTC".into(),
        prompt: "daily report".into(),
        channel_kind: "discord".into(),
        channel_key: "123".into(),
        paused: false,
        next_run_at: chrono::Utc::now(),
        created_by: "u".into(),
        created_at: chrono::Utc::now(),
    };
    fake.push_response(text_response("never"));
    let run = ScheduledRunner::run(rig.runner.as_ref(), &x, &schedule).await;
    assert!(!run.succeeded);
    assert!(run.detail.contains("quota"), "{}", run.detail);
    assert_eq!(fake.request_count(), 0);
    assert!(rig.sandbox.started().is_empty());
}

// ------------------------------------------------- model availability

/// A model unknown to the catalog: no model call, no usage, no sandbox,
/// the "unavailable" reply; the daemon still accepted the agent.
#[tokio::test]
async fn model_not_in_catalog_replies_unavailable() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let mut d = def("future");
    d.model = "claude-opus-9".into();
    let x = rig.directory.create(rig.a, d).await.unwrap();
    fake.push_response(text_response("never"));
    let out = rig.run(&x, "c", "hi").await;
    assert!(
        matches!(out.result, RunResult::ModelUnavailable { .. }),
        "{:?}",
        out.result
    );
    let text = text_of(&out);
    assert!(text.contains("unavailable"), "{text}");
    assert_eq!(fake.request_count(), 0);
    assert!(rig.sandbox.started().is_empty());
    assert_eq!(rig.month_calls(rig.a).await, 0);
}

/// An unpriced model is unavailable even with an exhausted-free tenant, and
/// does not touch the quota.
#[tokio::test]
async fn unpriced_model_records_no_usage_and_spends_nothing() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let mut d = def("haiku");
    d.model = "claude-haiku-5-5".into();
    let x = rig.directory.create(rig.a, d).await.unwrap();
    for _ in 0..3 {
        let out = rig.run(&x, "c", "hi").await;
        assert!(matches!(out.result, RunResult::ModelUnavailable { .. }));
    }
    assert_eq!(fake.request_count(), 0);
    let state = rig.runner.quota().state(rig.a).await.unwrap();
    assert_eq!(state.spent_micros, 0);
}

// ------------------------------------------------------ cancellation

/// Deleting one agent stops only its runs: another agent of the same
/// tenant and the same-slug agent of another tenant keep running.
#[tokio::test]
async fn deleting_an_agent_cancels_only_that_agents_runs() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let doomed = rig.agent(rig.a, "x").await;
    let sibling = rig.agent(rig.a, "y").await;
    let twin = rig.agent(rig.b, "x").await;
    let h_doomed = hanging_run(&rig, &fake, &doomed, "c").await;
    let h_sibling = hanging_run(&rig, &fake, &sibling, "c").await;
    let h_twin = hanging_run(&rig, &fake, &twin, "c").await;
    assert_eq!(rig.sandbox.live_sessions(), 3);

    assert!(rig.directory.delete(rig.a, doomed.key).await.unwrap());
    let out = finish(h_doomed).await;
    assert_eq!(out.result, RunResult::Stopped);
    assert_eq!(
        rig.sandbox.live_sessions(),
        2,
        "only the deleted agent's container went"
    );
    settle().await;
    assert!(!h_sibling.is_finished(), "sibling agent keeps running");
    assert!(!h_twin.is_finished(), "same slug in tenant B keeps running");
    assert!(twin.workspace_dir.is_dir());
    assert!(sibling.workspace_dir.is_dir());
    assert!(!doomed.workspace_dir.exists());

    // Clean up the remaining runs via tenant events.
    rig.runner
        .handle_tenant_event(TenantEvent::Suspended { tenant_id: rig.a })
        .await;
    rig.runner
        .handle_tenant_event(TenantEvent::Suspended { tenant_id: rig.b })
        .await;
    assert_eq!(finish(h_sibling).await.result, RunResult::Stopped);
    assert_eq!(finish(h_twin).await.result, RunResult::Stopped);
    assert_eq!(rig.sandbox.live_sessions(), 0);
    assert_eq!(rig.runner.active_runs(), 0);
}

/// A foreign tenant cannot delete (and so cannot cancel) another tenant's
/// agent.
#[tokio::test]
async fn delete_with_foreign_tenant_does_not_cancel_or_remove() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let xa = rig.agent(rig.a, "x").await;
    let h = hanging_run(&rig, &fake, &xa, "c").await;
    assert!(!rig.directory.delete(rig.b, xa.key).await.unwrap());
    settle().await;
    assert!(!h.is_finished(), "A's run must not be cancelled by B");
    assert_eq!(rig.sandbox.live_sessions(), 1);
    assert!(xa.workspace_dir.is_dir());
    assert!(rig.directory.get_in(rig.a, xa.key).is_some());
    rig.runner
        .handle_tenant_event(TenantEvent::Suspended { tenant_id: rig.a })
        .await;
    assert_eq!(finish(h).await.result, RunResult::Stopped);
}

/// Suspending a tenant also cancels runs still waiting for a slot.
#[tokio::test]
async fn suspend_cancels_runs_waiting_for_a_tenant_slot() {
    let fake = FakeProvider::new();
    let rig = Rig::new(
        Arc::new(fake.clone()),
        RigOpts {
            per_tenant: 1,
            ..RigOpts::default()
        },
    )
    .await;
    let x = rig.agent(rig.a, "x").await;
    let running = hanging_run(&rig, &fake, &x, "c1").await;
    fake.push_response(text_response("must not be produced"));
    let waiting = rig.spawn(&x, "c2", "waiting");
    settle().await;
    assert!(!waiting.is_finished());

    rig.runner
        .handle_tenant_event(TenantEvent::Suspended { tenant_id: rig.a })
        .await;
    assert_eq!(finish(running).await.result, RunResult::Stopped);
    assert_eq!(finish(waiting).await.result, RunResult::Stopped);
    assert_eq!(fake.dropped_hangs(), 1);
    assert_eq!(rig.sandbox.live_sessions(), 0);
    assert_eq!(
        rig.sandbox.started().len(),
        1,
        "the waiting run never started a container"
    );
    assert_eq!(rig.runner.active_runs(), 0);
}

/// The whole operator flow of deleting a tenant: store deletion, then the
/// Deleted event from the log. Runs stop, containers and files go, usage
/// stays for the operator.
#[tokio::test]
async fn tenant_deletion_flow_from_store_event() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), RigOpts::default()).await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    let h = hanging_run(&rig, &fake, &xa, "c").await;

    let cursor = rig.store.operator().latest_event_id().await.unwrap();
    rig.store.tenant(rig.a).delete_tenant().await.unwrap();
    let events = rig
        .store
        .operator()
        .events_after(cursor, 100)
        .await
        .unwrap();
    let mapped: Vec<TenantEvent> = events.iter().filter_map(TenantEvent::from_store).collect();
    assert!(
        mapped.contains(&TenantEvent::Deleted { tenant_id: rig.a }),
        "{mapped:?}"
    );
    for ev in mapped {
        rig.runner.handle_tenant_event(ev).await;
    }
    assert_eq!(finish(h).await.result, RunResult::Stopped);
    assert_eq!(rig.sandbox.live_sessions(), 0);
    assert!(!tenant_dir(rig.dir.path(), rig.a).exists());
    assert!(rig.directory.list(rig.a).is_empty());
    // Usage of the deleted tenant is kept for the operator (the first call
    // of the hanging run was metered).
    let now = chrono::Utc::now();
    let by_tenant = rig
        .store
        .operator()
        .usage_by_tenant(now - chrono::Duration::hours(1), now)
        .await
        .unwrap();
    assert!(by_tenant.iter().any(|(t, s)| *t == rig.a && s.calls >= 1));
    // Tenant B is untouched.
    fake.push_response(text_response("b"));
    assert!(rig.run(&xb, "c", "b").await.result.is_success());
}

/// tenant-management「停權中的租戶 MUST NOT 有任何執行」: a tenant that is
/// suspended (or being deleted) in the database when the daemon starts has
/// no runs, without anyone dispatching an event.
#[tokio::test]
async fn tenant_suspended_before_startup_has_no_runs() {
    let fake = FakeProvider::new();
    let rig = Rig::build(
        Arc::new(fake.clone()),
        RigOpts::default(),
        |store, a, b| async move {
            store.tenant(a).create_agent(def("x")).await.unwrap();
            store.tenant(b).create_agent(def("x")).await.unwrap();
            assert!(store.operator().suspend(a).await.unwrap());
            assert!(store.operator().mark_deleting(b).await.unwrap());
        },
    )
    .await;
    let slug = AgentId::new("x").unwrap();
    fake.push_response(text_response("must not be produced"));
    fake.push_response(text_response("must not be produced"));
    if let Some(xa) = rig.directory.by_slug(rig.a, &slug) {
        let out = rig.run(&xa, "c", "hi").await;
        assert!(
            !out.result.is_success(),
            "suspended tenant ran: {:?}",
            out.result
        );
    }
    if let Some(xb) = rig.directory.by_slug(rig.b, &slug) {
        let out = rig.run(&xb, "c", "hi").await;
        assert!(
            !out.result.is_success(),
            "deleting tenant ran: {:?}",
            out.result
        );
    }
    assert_eq!(
        fake.request_count(),
        0,
        "no model call for a suspended tenant"
    );
    assert!(rig.sandbox.started().is_empty());
}

// ----------------------------------------------------------- secrets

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

/// The tenant's bot token is never seen by the model, the sandbox or the
/// logs, through successful, quota-stopped, unavailable and cancelled runs.
#[tokio::test]
async fn bot_token_never_reaches_model_sandbox_or_logs() {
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
    let rig = Rig::new(
        Arc::new(fake.clone()),
        RigOpts {
            quota: 2 * CALL_COST,
            ..RigOpts::default()
        },
    )
    .await;
    let master = MasterKey::from_bytes(&[7u8; 32]).unwrap();
    rig.store
        .tenant(rig.a)
        .set_bot(
            &master,
            &NewBot {
                application_id: "111".into(),
                bot_user_id: "222".into(),
                bot_name: "acme-bot".into(),
                token: SecretString::new(BOT_TOKEN),
            },
        )
        .await
        .unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::BotChanged { tenant_id: rig.a })
        .await;

    let x = rig.agent(rig.a, "x").await;
    fake.push_response(tool_use_response(&[(
        "t1",
        "bash",
        json!({"command": "env; cat /proc/self/environ"}),
    )]));
    fake.push_response(text_response("done"));
    let ok = rig.run(&x, "c", "print your environment").await;
    assert!(ok.result.is_success());
    // Quota stop (spend is now 2 calls = quota) and model unavailable.
    let quota = rig.run(&x, "c", "again").await;
    let mut d = def("y");
    d.model = "claude-opus-9".into();
    let y = rig.directory.create(rig.a, d).await.unwrap();
    let unavailable = rig.run(&y, "c", "hi").await;
    // A cancelled run.
    rig.store
        .operator()
        .set_monthly_quota(rig.a, Some(BIG_QUOTA))
        .await
        .unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::LimitsChanged { tenant_id: rig.a })
        .await;
    let h = hanging_run(&rig, &fake, &x, "c2").await;
    rig.runner
        .handle_tenant_event(TenantEvent::Suspended { tenant_id: rig.a })
        .await;
    let stopped = finish(h).await;

    let model_input = serde_json::to_string(
        &fake
            .requests()
            .iter()
            .map(|r| {
                (
                    serde_json::to_value(&r.system).unwrap(),
                    serde_json::to_value(&r.messages).unwrap(),
                )
            })
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let execs = format!("{:?}", rig.sandbox.execs());
    let started = format!("{:?}", rig.sandbox.started());
    let outcomes = format!("{ok:?}{quota:?}{unavailable:?}{stopped:?}");
    let replies = [&ok, &quota, &unavailable, &stopped]
        .iter()
        .map(|o| text_of(o))
        .collect::<Vec<_>>()
        .join("\n");
    let logs = sink.text();
    assert!(!logs.is_empty(), "the log capture works");
    for (what, hay) in [
        ("model input", &model_input),
        ("sandbox execs", &execs),
        ("sandbox sessions", &started),
        ("run outcomes", &outcomes),
        ("replies", &replies),
        ("logs", &logs),
    ] {
        assert!(!hay.contains(BOT_TOKEN), "bot token leaked into {what}");
        assert!(
            !hay.contains("bot-token-SECRET"),
            "bot token leaked into {what}"
        );
    }
}
