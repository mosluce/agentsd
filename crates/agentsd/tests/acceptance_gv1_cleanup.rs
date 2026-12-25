//! Acceptance (gvisor-sandbox track C, round 1): labels and cleanup, judged
//! against specs agent-management "刪除後不留下 sandbox" and agent-runtime
//! "執行結束不留下 sandbox", design D4 / D5 and tasks 4.1-4.3.
//!
//! Black-box: only the public API of `agentsd`, `agents-tenancy`,
//! `agents-sandbox` and `agents-core` is used. The in-memory part uses a
//! gated fake sandbox (start / stop can be held open) to check the
//! active-run bookkeeping; the Docker part (skipped without an engine) uses
//! the real `DockerToolSandbox` and checks containers with the docker CLI.

use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing, RunOutcome, RunResult,
};
use agents_core::agent::Effort;
use agents_core::config::{Config, PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxError, SandboxSession, Termination, ToolExecOutput,
    ToolSandbox,
};
use agents_core::{AgentId, AgentKey, AgentSpec, ResourceLimits, RunId, TenantId};
use agents_store::{AgentDefinition, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter, TenantEvent};
use agentsd::runner::{AgentRunner, RunnerDeps};
use agentsd::sweep::{ORPHAN_MIN_AGE, SweepSettings, run_orphan_sweep};
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::watch;

const MODEL: &str = "claude-opus-5-5";

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: MODEL.into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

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

// ------------------------------------------------------------ gated fake

#[derive(Default)]
struct GateState {
    /// Run ids passed to `start`, in order.
    starts: Vec<RunId>,
    /// Run ids whose session's `stop` returned.
    stopped: Vec<RunId>,
    /// Run ids whose session's `stop` was entered.
    stopping: Vec<RunId>,
    removed_agents: Vec<(TenantId, AgentKey)>,
    removed_tenants: Vec<TenantId>,
    /// For every sweep: (run id, reported active) for every started run.
    sweeps: Vec<Vec<(RunId, bool)>>,
    sweep_ages: Vec<Duration>,
    /// When set, `sweep_orphans` fails.
    sweep_fails: bool,
}

/// A fake sandbox whose `start` and session `stop` can be held until a gate
/// opens. Gates default to open.
#[derive(Clone)]
struct Gated {
    state: Arc<Mutex<GateState>>,
    start_gate: watch::Sender<bool>,
    stop_gate: watch::Sender<bool>,
}

impl Gated {
    fn new() -> Self {
        Self {
            state: Arc::default(),
            start_gate: watch::channel(true).0,
            stop_gate: watch::channel(true).0,
        }
    }

    fn s(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn hold_start(&self, hold: bool) {
        self.start_gate.send_replace(!hold);
    }

    fn hold_stop(&self, hold: bool) {
        self.stop_gate.send_replace(!hold);
    }
}

struct GatedSession {
    run_id: RunId,
    state: Arc<Mutex<GateState>>,
    stop_gate: watch::Receiver<bool>,
}

#[async_trait]
impl SandboxSession for GatedSession {
    async fn exec(
        &self,
        _cmd: ExecRequest,
        _timeout: Duration,
    ) -> Result<ToolExecOutput, SandboxError> {
        Ok(ToolExecOutput {
            exit_code: Some(0),
            stdout: b"ok\n".to_vec(),
            stderr: vec![],
            termination: Termination::Exited,
            truncated: false,
        })
    }

    async fn stop(self: Box<Self>) -> Result<(), SandboxError> {
        self.state.lock().unwrap().stopping.push(self.run_id);
        let mut gate = self.stop_gate.clone();
        let _ = gate.wait_for(|open| *open).await;
        self.state.lock().unwrap().stopped.push(self.run_id);
        Ok(())
    }
}

#[async_trait]
impl ToolSandbox for Gated {
    async fn start(
        &self,
        _agent: &AgentSpec,
        run_id: RunId,
        _network: NetworkMode,
    ) -> Result<Box<dyn SandboxSession>, SandboxError> {
        self.s().starts.push(run_id);
        let mut gate = self.start_gate.subscribe();
        let _ = gate.wait_for(|open| *open).await;
        Ok(Box::new(GatedSession {
            run_id,
            state: self.state.clone(),
            stop_gate: self.stop_gate.subscribe(),
        }))
    }

    async fn health_check(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn remove_by_agent(
        &self,
        tenant: TenantId,
        key: AgentKey,
    ) -> Result<usize, SandboxError> {
        self.s().removed_agents.push((tenant, key));
        Ok(0)
    }

    async fn remove_by_tenant(&self, tenant: TenantId) -> Result<usize, SandboxError> {
        self.s().removed_tenants.push(tenant);
        Ok(0)
    }

    async fn sweep_orphans(
        &self,
        is_active: &(dyn Fn(RunId) -> bool + Send + Sync),
        min_age: Duration,
    ) -> Result<usize, SandboxError> {
        let (starts, fails) = {
            let s = self.s();
            (s.starts.clone(), s.sweep_fails)
        };
        let seen = starts.into_iter().map(|r| (r, is_active(r))).collect();
        let mut s = self.s();
        s.sweeps.push(seen);
        s.sweep_ages.push(min_age);
        if fails {
            return Err(SandboxError::Unavailable("engine down".into()));
        }
        Ok(0)
    }
}

// ------------------------------------------------------------------ rig

struct Rig {
    _dir: tempfile::TempDir,
    store: Store,
    directory: Arc<AgentDirectory>,
    runner: Arc<AgentRunner>,
    provider: FakeProvider,
    shutdown: watch::Sender<bool>,
    a: TenantId,
    b: TenantId,
}

impl Rig {
    async fn new(sandbox: Arc<dyn ToolSandbox>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let a = store.operator().create_tenant("A", "oa").await.unwrap().id;
        let b = store.operator().create_tenant("B", "ob").await.unwrap().id;
        let directory = Arc::new(
            AgentDirectory::load(
                store.clone(),
                DirectoryConfig {
                    data_dir: dir.path().to_path_buf(),
                    default_resources: ResourceLimits {
                        cpus: 0.5,
                        memory_mb: 256,
                        pids: 64,
                    },
                },
            )
            .await
            .unwrap(),
        );
        let provider = FakeProvider::new();
        let (shutdown, shutdown_rx) = watch::channel(false);
        let runner = AgentRunner::new(RunnerDeps {
            agent_loop: AgentLoop::new(
                Arc::new(provider.clone()),
                store.clone(),
                pricing(),
                LoopLimits {
                    run_timeout: Duration::from_secs(120),
                    ..LoopLimits::default()
                },
            ),
            store: store.clone(),
            directory: directory.clone(),
            quota: Arc::new(QuotaTracker::new(store.clone(), 50_000_000)),
            limiter: Arc::new(RunLimiter::new(store.clone(), 10, 10)),
            sandbox,
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
            image_generation: None,
            sandbox_tools: agents_agent_loop::tools::sandbox_tools(),
            shutdown: shutdown_rx,
        });
        Self {
            _dir: dir,
            store,
            directory,
            runner,
            provider,
            shutdown,
            a,
            b,
        }
    }

    async fn agent(&self, tenant: TenantId, slug: &str) -> AgentSpec {
        self.directory.create(tenant, def(slug)).await.unwrap()
    }

    fn spawn(&self, agent: &AgentSpec) -> tokio::task::JoinHandle<RunOutcome> {
        let runner = self.runner.clone();
        let agent = agent.clone();
        tokio::spawn(async move {
            let target = ConversationTarget::New {
                channel_kind: "discord".into(),
                conversation_key: format!("c-{}", RunId::new()),
            };
            runner
                .run(&agent, target, "go".into(), MessageContext::default())
                .await
        })
    }

    /// Script: one bash tool call, then a final text answer.
    fn script_tool_then_done(&self) {
        self.provider.push_response(tool_use_response(&[(
            "t1",
            "bash",
            json!({"command": "echo hi"}),
        )]));
        self.provider.push_response(text_response("done"));
    }

    /// Script: one bash tool call, then a model call that never returns.
    fn script_tool_then_hang(&self) {
        self.provider.push_response(tool_use_response(&[(
            "t1",
            "bash",
            json!({"command": "echo hi"}),
        )]));
        self.provider.push_hang();
    }
}

async fn until(what: &str, limit: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + limit;
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn finish(h: tokio::task::JoinHandle<RunOutcome>) -> RunOutcome {
    tokio::time::timeout(Duration::from_secs(60), h)
        .await
        .expect("run finished in time")
        .unwrap()
}

// ------------------------------------------- 4.3: the active run id set

/// "added when a run's sandbox may start": while the engine is still
/// creating the container, the run is active and a sweep must see it so.
#[tokio::test]
async fn run_is_active_while_its_sandbox_start_is_in_flight() {
    let sandbox = Gated::new();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let w = rig.agent(rig.a, "writer").await;
    sandbox.hold_start(true);
    rig.script_tool_then_done();
    let h = rig.spawn(&w);
    until("start entered", Duration::from_secs(10), || {
        !sandbox.s().starts.is_empty()
    })
    .await;
    let run = sandbox.s().starts[0];
    assert!(rig.runner.is_run_active(run), "start in flight => active");
    assert!(rig.runner.active_run_ids().contains(&run));

    rig.runner.sweep_orphans(ORPHAN_MIN_AGE).await.unwrap();
    assert_eq!(sandbox.s().sweeps.last().unwrap(), &vec![(run, true)]);

    sandbox.hold_start(false);
    let out = finish(h).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert!(!rig.runner.is_run_active(run));
    assert!(rig.runner.active_run_ids().is_empty());
}

/// "removed after LazySandbox::stop completes": while the container is
/// being removed, the run is still active (a sweep must not race the
/// run's own removal and count it as an orphan in between).
#[tokio::test]
async fn run_stays_active_until_its_sandbox_stop_completed() {
    let sandbox = Gated::new();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let w = rig.agent(rig.a, "writer").await;
    sandbox.hold_stop(true);
    rig.script_tool_then_done();
    let h = rig.spawn(&w);
    until("stop entered", Duration::from_secs(10), || {
        !sandbox.s().stopping.is_empty()
    })
    .await;
    let run = sandbox.s().starts[0];
    // Give the runner a chance to (wrongly) drop the run early.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(sandbox.s().stopped.is_empty());
    assert!(
        rig.runner.is_run_active(run),
        "run must stay active while its sandbox is being stopped"
    );
    rig.runner.sweep_orphans(ORPHAN_MIN_AGE).await.unwrap();
    assert_eq!(sandbox.s().sweeps.last().unwrap(), &vec![(run, true)]);

    sandbox.hold_stop(false);
    let out = finish(h).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(sandbox.s().stopped, vec![run]);
    assert!(!rig.runner.is_run_active(run));
    rig.runner.sweep_orphans(ORPHAN_MIN_AGE).await.unwrap();
    assert_eq!(sandbox.s().sweeps.last().unwrap(), &vec![(run, false)]);
}

/// A cancelled run (agent deleted) stays active until its container is
/// stopped, and becomes inactive afterwards; other runs are unaffected.
#[tokio::test]
async fn cancelled_run_leaves_the_active_set_only_after_stop_and_others_stay() {
    let sandbox = Gated::new();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let wa = rig.agent(rig.a, "writer").await;
    let wb = rig.agent(rig.b, "writer").await;

    rig.script_tool_then_hang();
    let ha = rig.spawn(&wa);
    until("A started", Duration::from_secs(10), || {
        sandbox.s().starts.len() == 1 && rig.provider.remaining() == 0
    })
    .await;
    let run_a = sandbox.s().starts[0];
    rig.script_tool_then_hang();
    let hb = rig.spawn(&wb);
    until("B started", Duration::from_secs(10), || {
        sandbox.s().starts.len() == 2 && rig.provider.remaining() == 0
    })
    .await;
    let run_b = sandbox.s().starts[1];

    sandbox.hold_stop(true);
    let directory = rig.directory.clone();
    let (a, key) = (rig.a, wa.key);
    let del = tokio::spawn(async move { directory.delete(a, key).await });
    until("A stopping", Duration::from_secs(10), || {
        sandbox.s().stopping.contains(&run_a)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rig.runner.is_run_active(run_a), "still stopping");
    assert!(
        sandbox.s().removed_agents.is_empty(),
        "label cleanup must come after the run's container was stopped"
    );
    sandbox.hold_stop(false);
    assert!(del.await.unwrap().unwrap());
    assert_eq!(finish(ha).await.result, RunResult::Stopped);
    assert!(!rig.runner.is_run_active(run_a));
    assert!(rig.runner.is_run_active(run_b), "tenant B's run untouched");
    assert_eq!(sandbox.s().removed_agents, vec![(rig.a, wa.key)]);
    assert!(sandbox.s().removed_tenants.is_empty());

    rig.shutdown.send_replace(true);
    finish(hb).await;
}

// --------------------------------------- 4.2: every deletion path, scoped

/// Same slug in two tenants: deleting A's `writer` through every path
/// selects by (tenant A, A's key), never by slug, never tenant B.
#[tokio::test]
async fn every_deletion_path_cleans_only_the_deleted_tenant_or_agent() {
    let sandbox = Gated::new();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let wa = rig.agent(rig.a, "writer").await;
    let wb = rig.agent(rig.b, "writer").await;
    assert_ne!(wa.key, wb.key);

    // Console path: agent.
    assert!(rig.directory.delete(rig.a, wa.key).await.unwrap());
    assert_eq!(sandbox.s().removed_agents, vec![(rig.a, wa.key)]);

    // Deleting an agent that is not the tenant's: no cleanup of B's agent.
    assert!(!rig.directory.delete(rig.a, wb.key).await.unwrap());
    assert!(
        !sandbox.s().removed_agents.contains(&(rig.a, wb.key))
            && !sandbox.s().removed_agents.contains(&(rig.b, wb.key)),
        "a refused cross-tenant delete must not clean B's containers: {:?}",
        sandbox.s().removed_agents
    );

    // Agent deleted by another process (event path).
    let wa2 = rig.agent(rig.a, "writer").await;
    assert!(rig.store.tenant(rig.a).delete_agent(wa2.key).await.unwrap());
    rig.runner
        .handle_tenant_event(TenantEvent::AgentChanged {
            tenant_id: rig.a,
            key: wa2.key,
        })
        .await;
    assert!(sandbox.s().removed_agents.contains(&(rig.a, wa2.key)));

    // Tenant: CLI / event path and the console path.
    rig.runner
        .handle_tenant_event(TenantEvent::Deleted { tenant_id: rig.a })
        .await;
    rig.directory.remove_tenant(rig.a).await;
    let s = sandbox.s();
    assert!(!s.removed_tenants.is_empty());
    assert!(s.removed_tenants.iter().all(|t| *t == rig.a), "never B");
    assert!(
        s.removed_agents.iter().all(|(t, _)| *t == rig.a),
        "never B: {:?}",
        s.removed_agents
    );
}

/// Startup completion of an interrupted tenant deletion removes the
/// tenant's leftovers, and only that tenant's.
#[tokio::test]
async fn startup_completion_of_an_interrupted_deletion_cleans_only_that_tenant() {
    let sandbox = Gated::new();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    rig.agent(rig.a, "writer").await;
    rig.agent(rig.b, "writer").await;
    rig.store.operator().mark_deleting(rig.a).await.unwrap();
    agentsd::app::finish_pending_deletions(&rig.store, &rig.directory).await;
    let s = sandbox.s();
    assert_eq!(s.removed_tenants, vec![rig.a]);
    assert!(s.removed_agents.iter().all(|(t, _)| *t == rig.a));
}

// --------------------------------------------------- 4.3: periodic sweep

async fn stop_on(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|s| *s).await;
}

/// A failing tick (engine unreachable) is retried at the next tick: the
/// sweep keeps running and stops promptly when asked.
#[tokio::test]
async fn sweep_survives_engine_errors_and_stops_on_request() {
    let sandbox = Gated::new();
    sandbox.s().sweep_fails = true;
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(run_orphan_sweep(
        rig.runner.clone(),
        SweepSettings {
            interval: Duration::from_millis(30),
            min_age: Duration::from_secs(5),
        },
        stop_on(rx),
    ));
    until("three failing ticks", Duration::from_secs(5), || {
        sandbox.s().sweeps.len() >= 3
    })
    .await;
    assert!(!task.is_finished(), "an error must not end the sweep");
    sandbox.s().sweep_fails = false;
    let n = sandbox.s().sweeps.len();
    until("tick after recovery", Duration::from_secs(5), || {
        sandbox.s().sweeps.len() > n
    })
    .await;
    assert!(
        sandbox
            .s()
            .sweep_ages
            .iter()
            .all(|a| *a == Duration::from_secs(5))
    );
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("sweep stopped promptly")
        .unwrap();
}

/// A sweep stopped before its first tick never sweeps.
#[tokio::test]
async fn sweep_stopped_before_the_first_tick_does_nothing() {
    let sandbox = Gated::new();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(run_orphan_sweep(
        rig.runner.clone(),
        SweepSettings {
            interval: Duration::from_secs(3600),
            min_age: ORPHAN_MIN_AGE,
        },
        stop_on(rx),
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("stops while waiting for its first tick")
        .unwrap();
    assert!(sandbox.s().sweeps.is_empty());
}

#[test]
fn production_sweep_settings_follow_the_config_and_the_spec_bound() {
    assert_eq!(ORPHAN_MIN_AGE, Duration::from_secs(120));
    let base = "data_dir = \"/var/lib/agents\"\npublic_url = \"https://agents.example.com\"\n\n[runtime_image]\nimage = \"agents-tools:0.1.0\"\n\n[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n";
    let cfg = Config::parse(base).unwrap();
    let s = SweepSettings::from_config(&cfg.sandbox);
    assert_eq!(s.interval, Duration::from_secs(300));
    assert_eq!(s.min_age, ORPHAN_MIN_AGE);
    // Spec: a late container is removed within 10 minutes at the latest.
    for secs in [60u64, 600] {
        let cfg =
            Config::parse(&format!("{base}\n[sandbox]\norphan_sweep_secs = {secs}\n")).unwrap();
        let s = SweepSettings::from_config(&cfg.sandbox);
        assert_eq!(s.interval, Duration::from_secs(secs));
        assert!(s.interval + s.min_age <= Duration::from_secs(12 * 60));
    }
}

#[test]
fn orphan_sweep_secs_rejects_out_of_range_and_bad_types_without_echoing_other_values() {
    let base = "data_dir = \"/srv/very-private-data-dir-xyz\"\npublic_url = \"https://agents.example.com\"\n\n[runtime_image]\nimage = \"agents-tools:0.1.0\"\n\n[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n";
    for bad in ["0", "59", "601", "86400", "-1", "\"300\"", "300.5"] {
        let text = format!("{base}\n[sandbox]\norphan_sweep_secs = {bad}\n");
        let err = Config::parse(&text).expect_err(bad);
        assert!(err.contains("orphan_sweep_secs"), "{bad}: {err}");
        assert!(
            !err.contains("very-private-data-dir-xyz"),
            "{bad}: unrelated value echoed: {err}"
        );
    }
    let text = format!("{base}\n[sandbox]\nbogus_sweep_key = 1\n");
    let err = Config::parse(&text).expect_err("unknown key");
    assert!(err.contains("bogus_sweep_key"), "{err}");
}

// ---------------------------------------------------------------- Docker

mod docker {
    use super::*;
    use agents_sandbox::{
        DockerToolSandbox, LABEL_AGENT, LABEL_AGENT_KEY, LABEL_INSTANCE, LABEL_MANAGED, LABEL_RUN,
        LABEL_TENANT, SandboxConfig,
    };

    const TOOL_IMAGE: &str = "agents-tools:dev";

    fn docker_available() -> bool {
        Command::new("docker")
            .args(["version", "--format", "{{.Server.Version}}"])
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn ensure_image() {
        let present = Command::new("docker")
            .args(["image", "inspect", TOOL_IMAGE])
            .output()
            .is_ok_and(|o| o.status.success());
        if !present {
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
            let ok = Command::new("docker")
                .args(["build", "-q", "-t", TOOL_IMAGE])
                .arg(&dir)
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "cannot build {TOOL_IMAGE}");
        }
    }

    fn ids(filters: &[(&str, String)]) -> Vec<String> {
        let mut cmd = Command::new("docker");
        cmd.args(["ps", "-aq"]);
        for (k, v) in filters {
            cmd.args(["--filter", &format!("label={k}={v}")]);
        }
        let out = cmd.output().unwrap();
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    fn labels_of(id: &str) -> HashMap<String, String> {
        let out = Command::new("docker")
            .args(["inspect", "--format", "{{json .Config.Labels}}", id])
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Removes every container of the test's instances on drop.
    struct Cleanup(Vec<String>);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            for instance in &self.0 {
                for id in ids(&[(LABEL_INSTANCE, instance.clone())]) {
                    let _ = Command::new("docker").args(["rm", "-f", &id]).output();
                }
            }
        }
    }

    fn sandbox(data_dir: &std::path::Path) -> (Arc<DockerToolSandbox>, String) {
        let instance = format!("gv1c{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir);
        config.runtime = agents_sandbox::test_runtime();
        config.instance = instance.clone();
        (
            Arc::new(DockerToolSandbox::connect(config).unwrap()),
            instance,
        )
    }

    async fn leftover(sb: &DockerToolSandbox, agent: &AgentSpec, run: RunId) {
        let s = sb.start(agent, run, NetworkMode::None).await.unwrap();
        std::mem::forget(s);
    }

    /// Spec scenario "刪除租戶時有殘留 container": tenant A has a leftover
    /// container; tenant B has a run in progress. Deleting A removes A's
    /// container; B's running container is untouched and B's run finishes
    /// normally (its tool calls keep working afterwards).
    #[tokio::test]
    async fn deleting_a_tenant_spares_another_tenants_running_container() {
        if !docker_available() {
            eprintln!("skipping: Docker not reachable");
            return;
        }
        ensure_image();
        let data = tempfile::tempdir().unwrap();
        let (sb, instance) = sandbox(data.path());
        let _cleanup = Cleanup(vec![instance.clone()]);
        let rig = Rig::new(sb.clone()).await;
        let wa = rig.agent(rig.a, "writer").await;
        let wb = rig.agent(rig.b, "writer").await;
        leftover(&sb, &wa, RunId::new()).await;

        // B: first a tool call, then (after the deletion) another tool call
        // and a final answer. The model call in between is held by a gate
        // implemented as a long tool command.
        rig.provider.push_response(tool_use_response(&[(
            "t1",
            "bash",
            json!({"command": "echo one > /workspace/one && sleep 4"}),
        )]));
        rig.provider.push_response(tool_use_response(&[(
            "t2",
            "bash",
            json!({"command": "cat /workspace/one"}),
        )]));
        rig.provider.push_response(text_response("done"));
        let hb = rig.spawn(&wb);
        let of_tenant = |t: TenantId| {
            ids(&[
                (LABEL_INSTANCE, instance.clone()),
                (LABEL_TENANT, t.to_string()),
            ])
        };
        until("B's container", Duration::from_secs(60), || {
            of_tenant(rig.b).len() == 1
        })
        .await;
        let b_container = of_tenant(rig.b);
        assert_eq!(of_tenant(rig.a).len(), 1);

        rig.directory.remove_tenant(rig.a).await;
        rig.store.tenant(rig.a).delete_tenant().await.unwrap();
        rig.runner
            .handle_tenant_event(TenantEvent::Deleted { tenant_id: rig.a })
            .await;
        assert!(of_tenant(rig.a).is_empty(), "A's leftover removed");
        assert_eq!(of_tenant(rig.b), b_container, "B's container untouched");

        let out = finish(hb).await;
        assert!(out.result.is_success(), "B's run: {:?}", out.result);
        assert!(of_tenant(rig.b).is_empty(), "B's run removed its own");
    }

    /// Containers carry tenant-id / agent-key labels; deleting A's `writer`
    /// does not touch B's `writer`, a container of A's `writer` of another
    /// instance sharing the engine, or a container that merely carries the
    /// slug label of `writer`.
    #[tokio::test]
    async fn agent_deletion_selects_by_tenant_and_key_within_the_instance() {
        if !docker_available() {
            eprintln!("skipping: Docker not reachable");
            return;
        }
        ensure_image();
        let data = tempfile::tempdir().unwrap();
        let (sb, instance) = sandbox(data.path());
        let (other, other_instance) = sandbox(data.path());
        let _cleanup = Cleanup(vec![instance.clone(), other_instance.clone()]);
        let rig = Rig::new(sb.clone()).await;
        let wa = rig.agent(rig.a, "writer").await;
        let wb = rig.agent(rig.b, "writer").await;
        let ra = RunId::new();
        leftover(&sb, &wa, ra).await;
        leftover(&sb, &wb, RunId::new()).await;
        leftover(&other, &wa, RunId::new()).await;

        // Labels on the real container.
        let a_ids = ids(&[(LABEL_RUN, ra.to_string())]);
        assert_eq!(a_ids.len(), 1);
        let l = labels_of(&a_ids[0]);
        assert_eq!(l[LABEL_MANAGED], "true");
        assert_eq!(l[LABEL_INSTANCE], instance);
        assert_eq!(l[LABEL_TENANT], rig.a.to_string());
        assert_eq!(l[LABEL_AGENT_KEY], wa.key.to_string());
        assert_eq!(l[LABEL_AGENT], "writer");
        assert_eq!(l[LABEL_RUN], ra.to_string());
        assert_eq!(LABEL_TENANT, "agents-hosting.tenant-id");
        assert_eq!(LABEL_AGENT_KEY, "agents-hosting.agent-key");

        let slug_only = ids(&[
            (LABEL_INSTANCE, instance.clone()),
            (LABEL_AGENT, "writer".into()),
        ]);
        assert_eq!(slug_only.len(), 2, "both tenants' writers share the slug");

        assert!(rig.directory.delete(rig.a, wa.key).await.unwrap());
        let mine = |t: TenantId, k: AgentKey, inst: &str| {
            ids(&[
                (LABEL_INSTANCE, inst.to_owned()),
                (LABEL_TENANT, t.to_string()),
                (LABEL_AGENT_KEY, k.to_string()),
            ])
            .len()
        };
        assert_eq!(mine(rig.a, wa.key, &instance), 0, "A's writer removed");
        assert_eq!(mine(rig.b, wb.key, &instance), 1, "B's writer kept");
        assert_eq!(
            mine(rig.a, wa.key, &other_instance),
            1,
            "other instance kept"
        );
    }

    /// The sweep on a real engine through the runner: a container of a
    /// finished run is removed, the container of a run in progress, of
    /// another instance, and one created by hand without the managed label
    /// are kept, and a fresh one is kept until it is old enough.
    #[tokio::test]
    async fn sweep_through_the_runner_removes_only_stale_containers_of_this_instance() {
        if !docker_available() {
            eprintln!("skipping: Docker not reachable");
            return;
        }
        ensure_image();
        let data = tempfile::tempdir().unwrap();
        let (sb, instance) = sandbox(data.path());
        let (other, other_instance) = sandbox(data.path());
        let _cleanup = Cleanup(vec![instance.clone(), other_instance.clone()]);
        let rig = Rig::new(sb.clone()).await;
        let w = rig.agent(rig.a, "writer").await;

        // A run in progress, with its container.
        rig.script_tool_then_hang();
        let h = rig.spawn(&w);
        until("run's tool call done", Duration::from_secs(60), || {
            rig.provider.remaining() == 0
        })
        .await;
        let active: Vec<RunId> = rig.runner.active_run_ids().into_iter().collect();
        assert_eq!(active.len(), 1);
        let active_c = || ids(&[(LABEL_RUN, active[0].to_string())]);
        until("active container", Duration::from_secs(30), || {
            active_c().len() == 1
        })
        .await;

        // Unmanaged look-alike: same instance and run labels, no managed=true.
        let fake_run = RunId::new();
        let out = Command::new("docker")
            .args([
                "create",
                "--label",
                &format!("{LABEL_INSTANCE}={instance}"),
                "--label",
                &format!("{LABEL_RUN}={fake_run}"),
                TOOL_IMAGE,
                "true",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let unmanaged = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        struct Rm(String);
        impl Drop for Rm {
            fn drop(&mut self) {
                let _ = Command::new("docker").args(["rm", "-f", &self.0]).output();
            }
        }
        let _rm = Rm(unmanaged.clone());

        let stale = RunId::new();
        leftover(&sb, &w, stale).await;
        leftover(&other, &w, RunId::new()).await;

        // Fresh: with the production age threshold nothing is removed.
        assert_eq!(rig.runner.sweep_orphans(ORPHAN_MIN_AGE).await.unwrap(), 0);
        assert_eq!(ids(&[(LABEL_RUN, stale.to_string())]).len(), 1);

        // Old enough (a short injected threshold).
        tokio::time::sleep(Duration::from_secs(3)).await;
        let n = rig
            .runner
            .sweep_orphans(Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(n, 1);
        assert!(ids(&[(LABEL_RUN, stale.to_string())]).is_empty());
        assert_eq!(active_c().len(), 1, "active run kept");
        assert_eq!(
            ids(&[(LABEL_INSTANCE, other_instance.clone())]).len(),
            1,
            "other instance kept"
        );
        let present = Command::new("docker")
            .args(["inspect", &unmanaged])
            .output()
            .unwrap();
        assert!(present.status.success(), "unmanaged container kept");

        rig.shutdown.send_replace(true);
        finish(h).await;
        assert!(active_c().is_empty());
    }
}
