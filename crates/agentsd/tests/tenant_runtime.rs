//! Multi-tenancy 4.2-4.5: the runner with tenants — specs from the agent
//! directory, platform and per-tenant concurrency limits, monthly quota,
//! model availability at run time, cancellation on agent deletion and
//! tenant suspension / deletion.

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
use agents_core::{AgentId, AgentSpec, ResourceLimits, TenantId};
use agents_model::{CreateOutcome, MessagesRequest, ModelProvider, ProviderKind, Usage};
use agents_store::{AgentDefinition, Store};
use agents_tenancy::{
    AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter, TenantEvent, tenant_dir,
};
use agentsd::messages;
use agentsd::runner::{AgentRunner, RunnerDeps};
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{Semaphore, watch};

const MODEL: &str = "claude-opus-5-5";

/// A provider whose calls block until the test releases them; records
/// concurrency and what each call was about.
struct GateState {
    active: AtomicUsize,
    max_active: AtomicUsize,
    /// System prompt + messages JSON of each call, in arrival order.
    calls: Mutex<Vec<String>>,
    release: Semaphore,
}

#[derive(Clone)]
struct GateProvider(Arc<GateState>);

impl Default for GateProvider {
    fn default() -> Self {
        Self(Arc::new(GateState {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
            release: Semaphore::new(0),
        }))
    }
}

struct Active(Arc<GateState>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl GateProvider {
    fn active(&self) -> usize {
        self.0.active.load(Ordering::SeqCst)
    }
    fn max_active(&self) -> usize {
        self.0.max_active.load(Ordering::SeqCst)
    }
    fn calls(&self) -> Vec<String> {
        self.0.calls.lock().unwrap().clone()
    }
    fn started_with(&self, marker: &str) -> bool {
        self.calls().iter().any(|c| c.contains(marker))
    }
    fn release(&self, n: usize) {
        self.0.release.add_permits(n);
    }
}

#[async_trait]
impl ModelProvider for GateProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        let n = self.0.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.max_active.fetch_max(n, Ordering::SeqCst);
        let _active = Active(self.0.clone());
        self.0.calls.lock().unwrap().push(format!(
            "{}\n{}",
            serde_json::to_string(&req.system).unwrap(),
            serde_json::to_string(&req.messages).unwrap()
        ));
        self.0.release.acquire().await.unwrap().forget();
        let resp = text_response("ok");
        let usage: Usage = resp.usage;
        CreateOutcome {
            result: Ok(resp),
            attempts: vec![usage],
        }
    }
}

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

/// Cost of one scripted response (100 in / 10 out tokens).
const CALL_COST: u64 = 600;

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

impl Rig {
    async fn new(provider: Arc<dyn ModelProvider>, global: usize, per_tenant: usize) -> Self {
        Self::with_quota(provider, global, per_tenant, 50_000_000).await
    }

    async fn with_quota(
        provider: Arc<dyn ModelProvider>,
        global: usize,
        per_tenant: usize,
        quota: u64,
    ) -> Self {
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
        let quota = Arc::new(QuotaTracker::new(store.clone(), quota));
        let limiter = Arc::new(RunLimiter::new(store.clone(), global, per_tenant));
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

    fn spawn(
        &self,
        agent: &AgentSpec,
        conversation: &str,
        text: &str,
    ) -> tokio::task::JoinHandle<RunOutcome> {
        let runner = self.runner.clone();
        let agent = agent.clone();
        let target = ConversationTarget::Continue {
            channel_kind: "discord".into(),
            conversation_key: conversation.into(),
        };
        let text = text.to_owned();
        tokio::spawn(async move {
            runner
                .run(&agent, target, text, MessageContext::default())
                .await
        })
    }

    async fn run(&self, agent: &AgentSpec, conversation: &str, text: &str) -> RunOutcome {
        self.spawn(agent, conversation, text).await.unwrap()
    }
}

/// Polls `cond` for up to 5 seconds.
async fn until(what: &str, cond: impl Fn() -> bool) {
    for _ in 0..500 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}

/// Gives queued tasks a chance to (wrongly) start.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

async fn finish(h: tokio::task::JoinHandle<RunOutcome>) -> RunOutcome {
    tokio::time::timeout(Duration::from_secs(5), h)
        .await
        .expect("run finished")
        .unwrap()
}

// ------------------------------------------------------------ 4.2 limits

#[tokio::test]
async fn global_limit_two_three_conversations() {
    // Spec "達到併發上限": global limit 2, three conversations at once.
    let gate = GateProvider::default();
    let rig = Rig::new(Arc::new(gate.clone()), 2, 10).await;
    let x = rig.agent(rig.a, "x").await;
    let y = rig.agent(rig.b, "y").await;
    let h1 = rig.spawn(&x, "c1", "m-one");
    let h2 = rig.spawn(&x, "c2", "m-two");
    let h3 = rig.spawn(&y, "c3", "m-three");
    until("two runs active", || gate.active() == 2).await;
    settle().await;
    assert_eq!(gate.active(), 2);
    assert_eq!(gate.calls().len(), 2, "the third waits");
    gate.release(1);
    until("third run started", || gate.calls().len() == 3).await;
    gate.release(2);
    for h in [h1, h2, h3] {
        assert!(finish(h).await.result.is_success());
    }
    assert_eq!(gate.max_active(), 2);
}

#[tokio::test]
async fn a_tenant_at_its_limit_does_not_block_another() {
    // Spec "一個租戶達到自己的上限": per tenant 1, global 4.
    let gate = GateProvider::default();
    let rig = Rig::new(Arc::new(gate.clone()), 4, 1).await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    let a1 = rig.spawn(&xa, "a1", "first-of-a");
    until("A's first run", || gate.started_with("first-of-a")).await;
    let a2 = rig.spawn(&xa, "a2", "second-of-a");
    let b1 = rig.spawn(&xb, "b1", "first-of-b");
    until("B starts right away", || gate.started_with("first-of-b")).await;
    settle().await;
    assert!(!gate.started_with("second-of-a"), "A's second run waits");
    // Finish whichever runs hold the gate until A's second one starts.
    gate.release(1);
    until("A's second run after a slot of A frees", || {
        gate.started_with("second-of-a")
    })
    .await;
    gate.release(2);
    for h in [a1, a2, b1] {
        assert!(finish(h).await.result.is_success());
    }
}

#[tokio::test]
async fn changing_a_tenants_limit_takes_effect_for_waiting_runs() {
    let gate = GateProvider::default();
    let rig = Rig::new(Arc::new(gate.clone()), 10, 1).await;
    let x = rig.agent(rig.a, "x").await;
    let h1 = rig.spawn(&x, "c1", "run-1");
    until("first run", || gate.started_with("run-1")).await;
    let h2 = rig.spawn(&x, "c2", "run-2");
    settle().await;
    assert!(!gate.started_with("run-2"));

    // The operator raises the tenant's limit; the event reaches the runner.
    rig.store
        .operator()
        .set_max_concurrent_runs(rig.a, Some(2))
        .await
        .unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::LimitsChanged { tenant_id: rig.a })
        .await;
    until("second run admitted", || gate.started_with("run-2")).await;
    assert_eq!(gate.active(), 2);
    gate.release(2);
    finish(h1).await;
    finish(h2).await;

    // Lowering it back to 1 applies too.
    rig.store
        .operator()
        .set_max_concurrent_runs(rig.a, Some(1))
        .await
        .unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::LimitsChanged { tenant_id: rig.a })
        .await;
    let h3 = rig.spawn(&x, "c3", "run-3");
    let h4 = rig.spawn(&x, "c4", "run-4");
    until("one run", || gate.active() == 1).await;
    settle().await;
    assert_eq!(gate.active(), 1);
    gate.release(2);
    finish(h3).await;
    finish(h4).await;
}

#[tokio::test]
async fn one_conversation_is_serialized_per_tenant_not_across_tenants() {
    let gate = GateProvider::default();
    let rig = Rig::new(Arc::new(gate.clone()), 10, 10).await;
    // Same slug and conversation key in both tenants.
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    let a1 = rig.spawn(&xa, "same", "a-first");
    until("a-first", || gate.started_with("a-first")).await;
    let a2 = rig.spawn(&xa, "same", "a-second");
    let b1 = rig.spawn(&xb, "same", "b-first");
    until("other tenant's conversation runs", || {
        gate.started_with("b-first")
    })
    .await;
    settle().await;
    assert!(!gate.started_with("a-second"), "same conversation waits");
    gate.release(3);
    for h in [a1, a2, b1] {
        assert!(finish(h).await.result.is_success());
    }
}

// --------------------------------------------- 4.1 / 4.2 spec per run

#[tokio::test]
async fn changes_apply_to_later_runs_only() {
    let gate = GateProvider::default();
    let rig = Rig::new(Arc::new(gate.clone()), 10, 10).await;
    let x = rig.agent(rig.a, "writer").await;
    let h1 = rig.spawn(&x, "c", "before-change");
    until("first run", || gate.started_with("before-change")).await;

    let mut changed = def("writer");
    changed.instructions = "Always answer in haiku.".into();
    rig.directory
        .update(rig.a, x.key, changed)
        .await
        .unwrap()
        .unwrap();

    gate.release(1);
    assert!(finish(h1).await.result.is_success());
    // The caller still holds the old spec; the run uses the current one.
    let h2 = rig.spawn(&x, "c2", "after-change");
    until("second run", || gate.started_with("after-change")).await;
    gate.release(1);
    finish(h2).await;
    let calls = gate.calls();
    assert!(calls[0].contains("You are writer.") && !calls[0].contains("haiku"));
    assert!(calls[1].contains("Always answer in haiku."), "{}", calls[1]);

    // Disabled after the caller resolved the agent: not run.
    rig.directory
        .set_disabled(rig.a, x.key, true)
        .await
        .unwrap();
    let out = rig.run(&x, "c3", "while-disabled").await;
    assert!(
        matches!(out.result, RunResult::Internal(_)),
        "{:?}",
        out.result
    );
    assert!(!gate.started_with("while-disabled"));
}

#[tokio::test]
async fn same_slug_agents_of_two_tenants_use_separate_workspaces() {
    let rig = Rig::new(Arc::new(FakeProvider::new()), 10, 10).await;
    let xa = rig.agent(rig.a, "assistant").await;
    let xb = rig.agent(rig.b, "assistant").await;
    assert!(
        xa.workspace_dir
            .starts_with(tenant_dir(rig.dir.path(), rig.a))
    );
    assert!(
        xb.workspace_dir
            .starts_with(tenant_dir(rig.dir.path(), rig.b))
    );
    assert!(!xa.workspace_dir.starts_with(&xb.workspace_dir));
    assert!(!xb.workspace_dir.starts_with(&xa.workspace_dir));
}

// ------------------------------------------------------------- 4.3 quota

#[tokio::test]
async fn exhausted_quota_refuses_new_runs_without_model_or_sandbox() {
    let fake = FakeProvider::new();
    let rig = Rig::with_quota(Arc::new(fake.clone()), 10, 10, CALL_COST).await;
    let x = rig.agent(rig.a, "x").await;
    let y = rig.agent(rig.b, "y").await;
    fake.push_response(text_response("first"));
    assert!(rig.run(&x, "c", "hi").await.result.is_success());

    // Spend now equals the quota: refused.
    fake.push_response(text_response("never"));
    let out = rig.run(&x, "c", "again").await;
    assert_eq!(
        out.result,
        RunResult::QuotaExhausted {
            text: String::new()
        }
    );
    assert_eq!(fake.request_count(), 1);
    assert!(rig.sandbox.started().is_empty());
    assert_eq!(
        messages::outcome_text(&out, Duration::from_secs(60)),
        messages::TENANT_QUOTA_EXHAUSTED
    );
    // Another tenant is unaffected.
    assert!(rig.run(&y, "c", "hi").await.result.is_success());

    // The operator raises the quota: runs again.
    rig.store
        .operator()
        .set_monthly_quota(rig.a, Some(10 * CALL_COST))
        .await
        .unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::LimitsChanged { tenant_id: rig.a })
        .await;
    fake.push_response(text_response("back"));
    assert!(rig.run(&x, "c", "and again").await.result.is_success());
}

#[tokio::test]
async fn reaching_the_quota_mid_run_stops_before_the_next_model_call() {
    // Spec "執行中達到額度": the second call reaches the quota while the
    // model still wants a tool.
    let fake = FakeProvider::new();
    let rig = Rig::with_quota(Arc::new(fake.clone()), 10, 10, 2 * CALL_COST).await;
    let x = rig.agent(rig.a, "x").await;
    let bash = || tool_use_response(&[("t", "bash", json!({"command": "ls"}))]);
    fake.push_response(bash());
    fake.push_response(bash());
    fake.push_response(bash());
    let out = rig.run(&x, "c", "work").await;
    assert!(
        matches!(out.result, RunResult::QuotaExhausted { .. }),
        "{:?}",
        out.result
    );
    assert_eq!(out.model_calls, 2);
    assert_eq!(fake.request_count(), 2);
    assert_eq!(fake.remaining(), 1);
    // The run's container was removed.
    assert_eq!(rig.sandbox.started().len(), 1);
    assert_eq!(rig.sandbox.live_sessions(), 0);
    let usage = rig
        .store
        .tenant(rig.a)
        .month_usage(chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(usage.calls, 2);
    assert_eq!(usage.cost_micros, 2 * CALL_COST);
}

// -------------------------------------------------- 4.4 model availability

#[tokio::test]
async fn unpriced_model_replies_unavailable_without_usage() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), 10, 10).await;
    let mut d = def("haiku");
    d.model = "claude-haiku-5-5".into(); // in the catalog, not priced
    let x = rig.directory.create(rig.a, d).await.unwrap();
    fake.push_response(text_response("never"));
    let out = rig.run(&x, "c", "hi").await;
    assert!(matches!(out.result, RunResult::ModelUnavailable { .. }));
    assert_eq!(
        messages::outcome_text(&out, Duration::from_secs(60)),
        messages::MODEL_NOT_AVAILABLE
    );
    assert_eq!(fake.request_count(), 0);
    assert!(rig.sandbox.started().is_empty());
    let usage = rig
        .store
        .tenant(rig.a)
        .month_usage(chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(usage.calls, 0);

    // Switching to a priced model makes the agent usable again.
    rig.directory
        .update(rig.a, x.key, def("haiku"))
        .await
        .unwrap()
        .unwrap();
    fake.push_response(text_response("now"));
    assert!(rig.run(&x, "c", "hi").await.result.is_success());
}

// ------------------------------------------------------ 4.5 cancellation

/// Starts a run that has a container and hangs in its second model call.
async fn hanging_run(
    rig: &Rig,
    fake: &FakeProvider,
    agent: &AgentSpec,
    conv: &str,
) -> tokio::task::JoinHandle<RunOutcome> {
    fake.push_response(tool_use_response(&[(
        "t",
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

#[tokio::test]
async fn deleting_an_agent_stops_its_runs_and_removes_containers() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), 10, 10).await;
    let x = rig.agent(rig.a, "doomed").await;
    let h = hanging_run(&rig, &fake, &x, "c").await;
    // A queued run of the same conversation is cancelled too.
    let queued = rig.spawn(&x, "c", "queued");
    settle().await;

    assert!(rig.directory.delete(rig.a, x.key).await.unwrap());
    // `delete` returned after the runs stopped.
    let out = finish(h).await;
    assert_eq!(out.result, RunResult::Stopped);
    assert_eq!(finish(queued).await.result, RunResult::Stopped);
    assert_eq!(rig.sandbox.live_sessions(), 0, "container removed");
    assert_eq!(rig.sandbox.stopped().len(), 1);
    assert_eq!(fake.dropped_hangs(), 1, "the in-flight call was aborted");
    assert!(!x.workspace_dir.exists());
    assert_eq!(rig.runner.active_runs(), 0);
    // Later runs of the deleted agent are refused.
    assert_eq!(rig.run(&x, "c", "after").await.result, RunResult::Stopped);
    assert_eq!(
        messages::outcome_text(
            &RunOutcome {
                result: RunResult::Stopped,
                conversation_id: None,
                context_lost: false,
                model_calls: 0,
                credential_source: None,
            },
            Duration::from_secs(60)
        ),
        messages::STOPPED
    );
}

#[tokio::test]
async fn suspending_a_tenant_cancels_its_runs_only() {
    let fake_a = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake_a.clone()), 10, 10).await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    let h = hanging_run(&rig, &fake_a, &xa, "c").await;

    rig.runner
        .handle_tenant_event(TenantEvent::Suspended { tenant_id: rig.a })
        .await;
    assert_eq!(finish(h).await.result, RunResult::Stopped);
    assert_eq!(rig.sandbox.live_sessions(), 0);
    // New runs of the suspended tenant are refused; other tenants run.
    assert_eq!(rig.run(&xa, "c", "x").await.result, RunResult::Stopped);
    fake_a.push_response(text_response("b ok"));
    assert!(rig.run(&xb, "c", "x").await.result.is_success());

    rig.runner
        .handle_tenant_event(TenantEvent::Resumed { tenant_id: rig.a })
        .await;
    fake_a.push_response(text_response("a ok"));
    assert!(rig.run(&xa, "c", "x").await.result.is_success());
}

#[tokio::test]
async fn deleting_a_tenant_cancels_runs_and_drops_its_agents_and_files() {
    let fake = FakeProvider::new();
    let rig = Rig::new(Arc::new(fake.clone()), 10, 10).await;
    let xa = rig.agent(rig.a, "x").await;
    let xb = rig.agent(rig.b, "x").await;
    let h = hanging_run(&rig, &fake, &xa, "c").await;

    // The operator deletes the tenant's data, then the event arrives.
    rig.runner
        .handle_tenant_event(TenantEvent::Deleted { tenant_id: rig.a })
        .await;
    assert_eq!(finish(h).await.result, RunResult::Stopped);
    assert_eq!(rig.sandbox.live_sessions(), 0);
    assert!(rig.directory.list(rig.a).is_empty());
    assert!(!tenant_dir(rig.dir.path(), rig.a).exists());
    assert_eq!(rig.run(&xa, "c", "x").await.result, RunResult::Stopped);
    // The other tenant is untouched.
    assert!(xb.workspace_dir.is_dir());
    fake.push_response(text_response("b ok"));
    assert!(rig.run(&xb, "c", "x").await.result.is_success());
}

#[tokio::test]
async fn agent_changed_event_reloads_the_definition() {
    let gate = GateProvider::default();
    let rig = Rig::new(Arc::new(gate.clone()), 10, 10).await;
    let x = rig.agent(rig.a, "x").await;
    // Changed directly in the store (e.g. by another process).
    let mut d = def("x");
    d.instructions = "Reloaded instructions.".into();
    rig.store
        .tenant(rig.a)
        .update_agent(x.key, d)
        .await
        .unwrap()
        .unwrap();
    rig.runner
        .handle_tenant_event(TenantEvent::AgentChanged {
            tenant_id: rig.a,
            key: x.key,
        })
        .await;
    let h = rig.spawn(&x, "c", "go");
    until("run", || gate.calls().len() == 1).await;
    gate.release(1);
    finish(h).await;
    assert!(gate.calls()[0].contains("Reloaded instructions."));
}
