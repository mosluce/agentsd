//! The tool sandbox runs under the configured container runtime
//! (gvisor-sandbox tasks 2.1 / 2.2).
//!
//! The runtime comes from `AGENTS_TEST_RUNTIME` (default `runc`, see
//! [`agents_sandbox::test_runtime`]). With `runsc` the test proves the
//! container really runs under gVisor: the kernel log is gVisor's and
//! `/proc/version` is not the host's. Skipped when no Docker engine is
//! reachable.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Once;
use std::time::Duration;

use agents_core::RunId;
use agents_core::sandbox::{ExecRequest, NetworkMode, Termination, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use common::{containers_of_run, image_present, text};

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(60);

fn docker_available() -> bool {
    Command::new("docker")
        .arg("info")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn build_tool_image() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        if image_present(TOOL_IMAGE) {
            return;
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        let status = Command::new("docker")
            .args(["build", "-q", "-t", TOOL_IMAGE])
            .arg(&dir)
            .status();
        assert!(
            status.is_ok_and(|s| s.success()),
            "cannot build {TOOL_IMAGE}; run `docker build -t {TOOL_IMAGE} images/tools`"
        );
    });
}

/// Removes every container of the test's instance, also when it fails.
struct Cleanup(String);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let label = format!("label={LABEL_INSTANCE}={}", self.0);
        let ids = Command::new("docker")
            .args(["ps", "-aq", "--filter", &label])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        for id in ids.split_whitespace() {
            let _ = Command::new("docker").args(["rm", "-f", id]).output();
        }
    }
}

#[tokio::test]
async fn sandbox_runs_under_the_configured_runtime() {
    if !docker_available() {
        eprintln!("skipped: no Docker engine reachable");
        return;
    }
    build_tool_image();
    let runtime = agents_sandbox::test_runtime();
    let prefix = format!("gv{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let _cleanup = Cleanup(prefix.clone());
    let data_dir = tempfile::tempdir().unwrap();
    let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
    config.runtime = runtime.clone();
    config.instance = prefix.clone();
    let sandbox = DockerToolSandbox::connect(config).unwrap();

    let registered = sandbox.registered_runtimes().await.unwrap();
    assert!(
        registered.contains(&runtime),
        "runtime {runtime} not registered in the engine (registered: {registered:?}); \
         for runsc run scripts/gvisor-install.sh"
    );

    let mut agent = agent_spec(&format!("{prefix}-a"));
    agent.workspace_dir = data_dir.path().join("agents").join("a").join("workspace");
    let run = RunId::new();
    let session = sandbox.start(&agent, run, NetworkMode::None).await.unwrap();

    // The engine created the container with the configured runtime.
    let ids = containers_of_run(run);
    assert_eq!(ids.len(), 1, "{ids:?}");
    let out = Command::new("docker")
        .args(["inspect", "-f", "{{.HostConfig.Runtime}}", &ids[0]])
        .output()
        .unwrap();
    assert_eq!(text(&out.stdout).trim(), runtime);

    let exec = |script: &'static str| {
        let session = &session;
        async move {
            let out = session
                .exec(ExecRequest::shell(script), EXEC_TIMEOUT)
                .await
                .unwrap();
            assert_eq!(out.termination, Termination::Exited, "{script}");
            (
                out.exit_code,
                text(&out.stdout),
                text(&out.stderr).trim().to_owned(),
            )
        }
    };
    let (_, dmesg, dmesg_err) = exec("dmesg 2>&1").await;
    let (code, version, err) = exec("cat /proc/version").await;
    assert_eq!(code, Some(0), "{err}");
    let host_version = std::fs::read_to_string("/proc/version").ok();

    if runtime == "runsc" {
        assert!(
            dmesg.contains("gVisor"),
            "dmesg inside the sandbox does not mention gVisor: {dmesg}{dmesg_err}"
        );
        if let Some(host) = &host_version {
            assert_ne!(
                version.trim(),
                host.trim(),
                "/proc/version inside the sandbox is the host's"
            );
        }
    } else {
        assert!(!dmesg.contains("gVisor"), "{dmesg}");
    }
    eprintln!(
        "runtime {runtime}: /proc/version in the sandbox: {}",
        version.trim()
    );

    session.stop().await.unwrap();
    assert!(containers_of_run(run).is_empty());
}
