//! gvisor-sandbox 4.2 / 4.3: containers left behind are removed when an
//! agent or a tenant is deleted (selected by tenant-id / agent-key, never by
//! slug), and periodically while the platform runs (only this instance's
//! containers of runs that are no longer active, and only once they are old
//! enough).
//!
//! The first half uses the in-memory sandbox; the Docker tests at the end
//! skip when no engine is reachable.

use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing, RunOutcome, RunResult,
};
use agents_core::agent::Effort;
use agents_core::config::{PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::sandbox::{NetworkMode, SandboxError, SandboxSession, ToolSandbox};
use agents_core::testing_tool_sandbox::FakeToolSandbox;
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

/// Delegates to [`FakeToolSandbox`] and records, for every deletion
/// cleanup, how many sessions were still running when it was called (the
/// cleanup must come after the runs were cancelled and stopped).
#[derive(Clone, Default)]
struct Recording {
    fake: FakeToolSandbox,
    live_at_cleanup: Arc<Mutex<Vec<usize>>>,
}

#[async_trait]
impl ToolSandbox for Recording {
    async fn start(
        &self,
        agent: &AgentSpec,
        run_id: RunId,
        network: NetworkMode,
    ) -> Result<Box<dyn SandboxSession>, SandboxError> {
        self.fake.start(agent, run_id, network).await
    }

    async fn health_check(&self) -> Result<(), SandboxError> {
        self.fake.health_check().await
    }

    async fn remove_run(&self, agent: &AgentSpec, run_id: RunId) -> Result<(), SandboxError> {
        self.fake.remove_run(agent, run_id).await
    }

    async fn remove_by_agent(
        &self,
        tenant: TenantId,
        key: AgentKey,
    ) -> Result<usize, SandboxError> {
        self.live_at_cleanup
            .lock()
            .unwrap()
            .push(self.fake.live_sessions());
        self.fake.remove_by_agent(tenant, key).await
    }

    async fn remove_by_tenant(&self, tenant: TenantId) -> Result<usize, SandboxError> {
        self.live_at_cleanup
            .lock()
            .unwrap()
            .push(self.fake.live_sessions());
        self.fake.remove_by_tenant(tenant).await
    }

    async fn sweep_orphans(
        &self,
        is_active: &(dyn Fn(RunId) -> bool + Send + Sync),
        min_age: Duration,
    ) -> Result<usize, SandboxError> {
        self.fake.sweep_orphans(is_active, min_age).await
    }
}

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
                    run_timeout: Duration::from_secs(60),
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

    fn spawn(&self, agent: &AgentSpec, text: &str) -> tokio::task::JoinHandle<RunOutcome> {
        let runner = self.runner.clone();
        let agent = agent.clone();
        let text = text.to_owned();
        tokio::spawn(async move {
            let target = ConversationTarget::New {
                channel_kind: "discord".into(),
                conversation_key: format!("c-{}", RunId::new()),
            };
            runner
                .run(&agent, target, text, MessageContext::default())
                .await
        })
    }

    /// Starts a run that runs one tool (so it has a container) and then
    /// hangs in its second model call.
    fn hanging_run(&self, agent: &AgentSpec) -> tokio::task::JoinHandle<RunOutcome> {
        self.provider.push_response(tool_use_response(&[(
            "t",
            "bash",
            json!({"command": "echo hi"}),
        )]));
        self.provider.push_hang();
        self.spawn(agent, "work")
    }
}

async fn until(what: &str, limit: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + limit;
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn finish(h: tokio::task::JoinHandle<RunOutcome>) -> RunOutcome {
    tokio::time::timeout(Duration::from_secs(30), h)
        .await
        .expect("run finished")
        .unwrap()
}

// ------------------------------------------------------- 4.2 (in memory)

#[tokio::test]
async fn deleting_an_agent_cleans_up_by_tenant_and_key_after_its_runs_stopped() {
    let sandbox = Recording::default();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let wa = rig.agent(rig.a, "writer").await;
    let wb = rig.agent(rig.b, "writer").await;
    let h = rig.hanging_run(&wa);
    until("container started", Duration::from_secs(5), || {
        sandbox.fake.live_sessions() == 1
    })
    .await;

    assert!(rig.directory.delete(rig.a, wa.key).await.unwrap());
    assert_eq!(finish(h).await.result, RunResult::Stopped);
    assert_eq!(sandbox.fake.removed_agents(), vec![(rig.a, wa.key)]);
    assert_eq!(*sandbox.live_at_cleanup.lock().unwrap(), vec![0]);
    assert!(sandbox.fake.removed_tenants().is_empty());
    assert_ne!(wa.key, wb.key);
}

#[tokio::test]
async fn deleting_a_tenant_cleans_up_by_tenant_on_every_path() {
    let sandbox = Recording::default();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let wa = rig.agent(rig.a, "writer").await;
    rig.agent(rig.b, "writer").await;
    let h = rig.hanging_run(&wa);
    until("container started", Duration::from_secs(5), || {
        sandbox.fake.live_sessions() == 1
    })
    .await;

    // Console path: the directory removes the tenant.
    rig.directory.remove_tenant(rig.a).await;
    assert_eq!(finish(h).await.result, RunResult::Stopped);
    assert_eq!(sandbox.fake.removed_tenants(), vec![rig.a]);
    assert_eq!(*sandbox.live_at_cleanup.lock().unwrap(), vec![0]);

    // CLI / polled event path.
    rig.runner
        .handle_tenant_event(TenantEvent::Deleted { tenant_id: rig.a })
        .await;
    let removed = sandbox.fake.removed_tenants();
    assert!(removed.len() >= 2, "{removed:?}");
    assert!(removed.iter().all(|t| *t == rig.a), "never tenant B");
    assert!(sandbox.fake.removed_agents().is_empty());
}

#[tokio::test]
async fn finishing_an_interrupted_tenant_deletion_cleans_up_its_containers() {
    let sandbox = Recording::default();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    rig.agent(rig.a, "writer").await;
    rig.agent(rig.b, "writer").await;
    rig.store.operator().mark_deleting(rig.a).await.unwrap();

    agentsd::app::finish_pending_deletions(&rig.store, &rig.directory).await;
    assert_eq!(sandbox.fake.removed_tenants(), vec![rig.a]);
}

#[tokio::test]
async fn agent_deleted_by_another_process_is_cleaned_up_on_its_event() {
    let sandbox = Recording::default();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let wa = rig.agent(rig.a, "writer").await;
    let wb = rig.agent(rig.b, "writer").await;
    assert!(rig.store.tenant(rig.a).delete_agent(wa.key).await.unwrap());

    rig.runner
        .handle_tenant_event(TenantEvent::AgentChanged {
            tenant_id: rig.a,
            key: wa.key,
        })
        .await;
    assert_eq!(sandbox.fake.removed_agents(), vec![(rig.a, wa.key)]);

    // An agent that still exists is only reloaded.
    rig.runner
        .handle_tenant_event(TenantEvent::AgentChanged {
            tenant_id: rig.b,
            key: wb.key,
        })
        .await;
    assert_eq!(sandbox.fake.removed_agents().len(), 1);
}

// ------------------------------------------------------- 4.3 (in memory)

#[tokio::test]
async fn sweep_treats_only_registered_runs_as_active() {
    let sandbox = Recording::default();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let w = rig.agent(rig.a, "writer").await;

    // A finished run: its container was started and stopped.
    rig.provider.push_response(tool_use_response(&[(
        "t",
        "bash",
        json!({"command": "true"}),
    )]));
    rig.provider.push_response(text_response("done"));
    assert!(finish(rig.spawn(&w, "x")).await.result.is_success());
    let finished = sandbox.fake.started()[0].run_id;

    // A run in progress.
    let h = rig.hanging_run(&w);
    until("second container started", Duration::from_secs(5), || {
        sandbox.fake.started().len() == 2
    })
    .await;
    let running = sandbox.fake.started()[1].run_id;
    assert!(rig.runner.is_run_active(running));
    assert!(!rig.runner.is_run_active(finished));
    assert_eq!(rig.runner.active_run_ids().len(), 1);

    rig.runner.sweep_orphans(ORPHAN_MIN_AGE).await.unwrap();
    let sweeps = sandbox.fake.sweeps();
    assert_eq!(sweeps.len(), 1);
    assert_eq!(sweeps[0].min_age, Duration::from_secs(120));
    assert_eq!(sweeps[0].active, vec![(finished, false), (running, true)]);

    // Once the run ended (sandbox stopped), it is no longer active.
    rig.shutdown.send_replace(true);
    finish(h).await;
    assert_eq!(sandbox.fake.live_sessions(), 0);
    assert!(!rig.runner.is_run_active(running));
    rig.runner.sweep_orphans(ORPHAN_MIN_AGE).await.unwrap();
    assert_eq!(
        sandbox.fake.sweeps()[1].active,
        vec![(finished, false), (running, false)]
    );
}

#[tokio::test]
async fn sweep_ticks_at_the_configured_interval_until_stopped() {
    let sandbox = Recording::default();
    let rig = Rig::new(Arc::new(sandbox.clone())).await;
    let settings = SweepSettings {
        interval: Duration::from_millis(50),
        min_age: Duration::from_secs(7),
    };
    let (stop, stop_rx) = watch::channel(false);
    let task = tokio::spawn(run_orphan_sweep(rig.runner.clone(), settings, async move {
        let mut rx = stop_rx;
        let _ = rx.wait_for(|s| *s).await;
    }));
    // No sweep right at start (the startup cleanup just ran).
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(sandbox.fake.sweeps().is_empty());
    until("three sweeps", Duration::from_secs(5), || {
        sandbox.fake.sweeps().len() >= 3
    })
    .await;
    assert!(
        sandbox
            .fake
            .sweeps()
            .iter()
            .all(|s| s.min_age == Duration::from_secs(7))
    );
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("sweep stops")
        .unwrap();
    let n = sandbox.fake.sweeps().len();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(sandbox.fake.sweeps().len(), n);

    let defaults = SweepSettings::from_config(&Default::default());
    assert_eq!(defaults.interval, Duration::from_secs(300));
    assert_eq!(defaults.min_age, Duration::from_secs(120));
}

// ---------------------------------------------------------------- Docker

mod docker {
    use super::*;
    use agents_sandbox::{
        DockerToolSandbox, LABEL_AGENT_KEY, LABEL_INSTANCE, LABEL_RUN, LABEL_TENANT, SandboxConfig,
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

    /// Container ids carrying every `label=value` filter.
    fn containers(filters: &[(&str, String)]) -> Vec<String> {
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

    /// Removes every container of the test's instances.
    struct Cleanup(Vec<String>);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            for instance in &self.0 {
                for id in containers(&[(LABEL_INSTANCE, instance.clone())]) {
                    let _ = Command::new("docker").args(["rm", "-f", &id]).output();
                }
            }
        }
    }

    fn sandbox(data_dir: &std::path::Path) -> (Arc<DockerToolSandbox>, String) {
        let instance = format!("orph{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir);
        config.runtime = agents_sandbox::test_runtime();
        config.instance = instance.clone();
        (
            Arc::new(DockerToolSandbox::connect(config).unwrap()),
            instance,
        )
    }

    /// A container left behind by `run_id` of `agent` (its session is
    /// leaked, so nothing removes it on drop).
    async fn leftover(sandbox: &DockerToolSandbox, agent: &AgentSpec, run_id: RunId) {
        let session = sandbox
            .start(agent, run_id, NetworkMode::None)
            .await
            .unwrap();
        std::mem::forget(session);
    }

    #[tokio::test]
    async fn deleting_one_tenants_writer_leaves_the_other_tenants_writer() {
        if !docker_available() {
            eprintln!("skipping: Docker not reachable");
            return;
        }
        ensure_image();
        let data = tempfile::tempdir().unwrap();
        let (docker, instance) = sandbox(data.path());
        let _cleanup = Cleanup(vec![instance.clone()]);
        let rig = Rig::new(docker.clone()).await;
        let wa = rig.agent(rig.a, "writer").await;
        let oa = rig.agent(rig.a, "other").await;
        let wb = rig.agent(rig.b, "writer").await;
        for agent in [&wa, &oa, &wb] {
            leftover(&docker, agent, RunId::new()).await;
        }
        let of_agent = |a: &AgentSpec| {
            containers(&[
                (LABEL_INSTANCE, instance.clone()),
                (LABEL_TENANT, a.tenant_id.to_string()),
                (LABEL_AGENT_KEY, a.key.to_string()),
            ])
            .len()
        };
        assert_eq!((of_agent(&wa), of_agent(&oa), of_agent(&wb)), (1, 1, 1));

        // Tenant A deletes its `writer`: only that container goes.
        assert!(rig.directory.delete(rig.a, wa.key).await.unwrap());
        assert_eq!((of_agent(&wa), of_agent(&oa), of_agent(&wb)), (0, 1, 1));

        // Tenant A is deleted: all of A's containers go, none of B's.
        leftover(&docker, &oa, RunId::new()).await;
        assert_eq!(of_agent(&oa), 2);
        rig.directory.remove_tenant(rig.a).await;
        rig.store.tenant(rig.a).delete_tenant().await.unwrap();
        rig.runner
            .handle_tenant_event(TenantEvent::Deleted { tenant_id: rig.a })
            .await;
        let of_tenant = |t: TenantId| {
            containers(&[
                (LABEL_INSTANCE, instance.clone()),
                (LABEL_TENANT, t.to_string()),
            ])
            .len()
        };
        assert_eq!(of_tenant(rig.a), 0);
        assert_eq!(of_tenant(rig.b), 1);
        assert_eq!(of_agent(&wb), 1);
    }

    #[tokio::test]
    async fn a_late_container_of_a_finished_run_is_removed_by_one_sweep_tick() {
        if !docker_available() {
            eprintln!("skipping: Docker not reachable");
            return;
        }
        ensure_image();
        let data = tempfile::tempdir().unwrap();
        let (docker, instance) = sandbox(data.path());
        let (other, other_instance) = sandbox(data.path());
        let _cleanup = Cleanup(vec![instance.clone(), other_instance.clone()]);
        let rig = Rig::new(docker.clone()).await;
        let worker = rig.agent(rig.a, "worker").await;
        let late = rig.agent(rig.a, "late").await;

        // A run in progress, with its container.
        let h = rig.hanging_run(&worker);
        let worker_containers = || {
            containers(&[
                (LABEL_INSTANCE, instance.clone()),
                (LABEL_AGENT_KEY, worker.key.to_string()),
            ])
        };
        until("worker container", Duration::from_secs(60), || {
            worker_containers().len() == 1
        })
        .await;
        until(
            "second model call in flight",
            Duration::from_secs(60),
            || rig.provider.remaining() == 0,
        )
        .await;

        // The engine creates a container for a run that already ended,
        // plus one of another instance sharing the engine. One tick (no age
        // threshold) removes exactly the late one.
        let first = RunId::new();
        leftover(&docker, &late, first).await;
        leftover(&other, &late, RunId::new()).await;
        assert_eq!(containers(&[(LABEL_RUN, first.to_string())]).len(), 1);
        assert_eq!(rig.runner.sweep_orphans(Duration::ZERO).await.unwrap(), 1);
        assert!(containers(&[(LABEL_RUN, first.to_string())]).is_empty());
        assert_eq!(worker_containers().len(), 1, "active run kept");
        assert_eq!(
            containers(&[(LABEL_INSTANCE, other_instance.clone())]).len(),
            1,
            "other instance kept"
        );

        // The periodic task, with the age threshold.
        let finished = RunId::new();
        leftover(&docker, &late, finished).await;
        let late_containers = || containers(&[(LABEL_RUN, finished.to_string())]);
        assert_eq!(late_containers().len(), 1);

        let min_age = Duration::from_secs(2);
        let (stop, stop_rx) = watch::channel(false);
        let sweep = tokio::spawn(run_orphan_sweep(
            rig.runner.clone(),
            SweepSettings {
                interval: Duration::from_millis(200),
                min_age,
            },
            async move {
                let mut rx = stop_rx;
                let _ = rx.wait_for(|s| *s).await;
            },
        ));
        // Younger than `min_age` (creation times have 1 s resolution, so it
        // is at most 1 s old here): kept.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(late_containers().len(), 1, "fresh container kept");
        until("late container removed", Duration::from_secs(15), || {
            late_containers().is_empty()
        })
        .await;
        // A few more ticks: the active run and the other instance are kept.
        tokio::time::sleep(min_age + Duration::from_millis(600)).await;
        assert_eq!(worker_containers().len(), 1, "active run kept");
        assert_eq!(
            containers(&[(LABEL_INSTANCE, other_instance.clone())]).len(),
            1,
            "other instance kept"
        );
        stop.send_replace(true);
        sweep.await.unwrap();

        // The run in progress still ends normally and removes its container.
        rig.shutdown.send_replace(true);
        finish(h).await;
        assert!(worker_containers().is_empty());
    }
}
