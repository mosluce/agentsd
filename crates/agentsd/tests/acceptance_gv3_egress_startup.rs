//! gvisor-sandbox task 4.4 / design D7 acceptance (independent tester,
//! round 1), through the daemon's startup step
//! (`agentsd::app::prepare_sandbox`): when egress is unavailable the log
//! gets **one** ERROR per startup (not one per run), pointing the operator
//! at the firewall script, and agents with internet access run without
//! network; when the probe passes there is no ERROR and egress works.
//!
//! Runs on any Docker engine (macOS OrbStack and the Lima VM); the runtime
//! is `AGENTS_TEST_RUNTIME`.

use std::process::Command;
use std::sync::{Arc, Mutex};

use agents_core::sandbox::{NetworkMode, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{AssumeEgressIsolated, DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};

const TOOL_IMAGE: &str = "agents-tools:dev";

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Logs {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// Lines logged at level ERROR.
fn error_lines(logs: &str) -> Vec<&str> {
    logs.lines()
        .filter(|l| l.split_whitespace().nth(1) == Some("ERROR"))
        .collect()
}

struct Cleanup {
    instance: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let out = Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={LABEL_INSTANCE}={}", self.instance),
            ])
            .output();
        if let Ok(out) = out {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = Command::new("docker").args(["rm", "-f", id]).output();
            }
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.instance])
            .output();
    }
}

fn image_present() -> bool {
    Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success())
}

struct Setup {
    data: tempfile::TempDir,
    instance: String,
    _cleanup: Cleanup,
}

fn setup() -> Option<Setup> {
    if !image_present() {
        eprintln!("SKIPPED: Docker or {TOOL_IMAGE} not available");
        return None;
    }
    let instance = format!("agt1d{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    Some(Setup {
        data: tempfile::tempdir().unwrap(),
        _cleanup: Cleanup {
            instance: instance.clone(),
        },
        instance,
    })
}

impl Setup {
    fn config(&self) -> SandboxConfig {
        let mut c = SandboxConfig::new(TOOL_IMAGE, self.data.path());
        c.runtime = agents_sandbox::test_runtime();
        c.instance = self.instance.clone();
        c.network = self.instance.clone();
        c.platform_port = 18_378;
        c
    }

    fn agent(&self, name: &str) -> AgentSpec {
        let mut a = agent_spec(name);
        a.workspace_dir = self.data.path().join("agents").join(name).join("workspace");
        a
    }
}

async fn network_mode_of(instance: &str, run: RunId) -> String {
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={LABEL_INSTANCE}={instance}"),
            "--filter",
            &format!("label={}={run}", agents_sandbox::LABEL_RUN),
        ])
        .output()
        .unwrap();
    let id = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .expect("the run's container")
        .to_owned();
    let out = Command::new("docker")
        .args(["inspect", "-f", "{{.HostConfig.NetworkMode}}", &id])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Startup plus `runs` egress starts, under a log capture.
async fn startup_and_runs(
    s: &Setup,
    sandbox: &DockerToolSandbox,
    runs: usize,
) -> (String, Vec<String>) {
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    agents_core::testing::ensure_log_capture();
    let guard = tracing::subscriber::set_default(subscriber);
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    agentsd::app::prepare_sandbox(sandbox).await;
    let mut modes = Vec::new();
    for i in 0..runs {
        let agent = s.agent(&format!("gv3d-run{i}"));
        let run = RunId::new();
        let session = sandbox
            .start(&agent, run, NetworkMode::Egress)
            .await
            .expect("an egress run still starts");
        modes.push(network_mode_of(&s.instance, run).await);
        session.stop().await.unwrap();
    }
    drop(guard);
    let text = logs.text();
    eprintln!("--- logs ---\n{text}---");
    (text, modes)
}

/// No host firewall for this network: the real probe fails; one ERROR for
/// the whole startup, naming the fix; every run gets no network.
#[tokio::test]
async fn unavailable_egress_logs_one_error_per_startup() {
    let Some(s) = setup() else { return };
    let sandbox = DockerToolSandbox::connect(s.config()).unwrap();
    let (logs, modes) = startup_and_runs(&s, &sandbox, 3).await;
    assert!(modes.iter().all(|m| m == "none"), "{modes:?}");
    let errors = error_lines(&logs);
    assert_eq!(errors.len(), 1, "exactly one ERROR: {errors:#?}");
    assert!(
        errors[0].contains("egress-firewall.sh"),
        "the ERROR names the fix: {}",
        errors[0]
    );
}

/// The probe passes: no ERROR, egress runs are attached to the network.
#[tokio::test]
async fn passing_probe_logs_no_error_and_keeps_egress() {
    let Some(s) = setup() else { return };
    let sandbox = DockerToolSandbox::connect(s.config())
        .unwrap()
        .with_egress_probe(Arc::new(AssumeEgressIsolated));
    let (logs, modes) = startup_and_runs(&s, &sandbox, 2).await;
    assert!(modes.iter().all(|m| *m == s.instance), "{modes:?}");
    assert!(error_lines(&logs).is_empty(), "{logs}");
}

/// The egress network cannot be set up (a network of that name allows
/// inter-container traffic and is in use): egress is unavailable, runs get
/// no network, and the log has one ERROR for the startup, not one per run.
#[tokio::test]
async fn broken_egress_network_logs_one_error_per_startup() {
    let Some(s) = setup() else { return };
    let out = Command::new("docker")
        .args([
            "network",
            "create",
            "--label",
            &format!("{LABEL_INSTANCE}={}", s.instance),
            &s.instance,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = Command::new("docker")
        .args([
            "run",
            "-d",
            "--network",
            &s.instance,
            "--label",
            &format!("{LABEL_INSTANCE}={}", s.instance),
            TOOL_IMAGE,
            "sleep",
            "300",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sandbox = DockerToolSandbox::connect(s.config())
        .unwrap()
        .with_egress_probe(Arc::new(AssumeEgressIsolated));
    let (logs, modes) = startup_and_runs(&s, &sandbox, 3).await;
    assert!(modes.iter().all(|m| m == "none"), "{modes:?}");
    let errors = error_lines(&logs);
    assert_eq!(
        errors.len(),
        1,
        "exactly one ERROR per startup: {errors:#?}"
    );
}
