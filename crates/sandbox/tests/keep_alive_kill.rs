//! The agent killing its container's keep-alive process is not a memory
//! limit (gvisor-sandbox task 4.5), in the variants the round-2 acceptance
//! test does not cover: the kill as the last thing an exec does, from a
//! background process between execs, and a real memory-limit hit after
//! such a kill (it must still be reported, also when the sandbox ends
//! between execs).
//!
//! Every test must pass under runc and runsc (`AGENTS_TEST_RUNTIME`).

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Once;
use std::time::Duration;

use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxSession, Termination, ToolExecOutput, ToolSandbox,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SANDBOX_ENDED_NOTE, SandboxConfig};
use common::{containers_of_run, docker, image_present, text, wait_until};

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(60);
const PROMPT: Duration = Duration::from_secs(45);
const HOG: &str = "b=[bytearray(1<<20) for _ in range(2048)]";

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
            "cannot build {TOOL_IMAGE}"
        );
    });
}

struct Harness {
    sandbox: DockerToolSandbox,
    _data_dir: tempfile::TempDir,
    data_path: std::path::PathBuf,
    prefix: String,
}

impl Harness {
    fn new() -> Self {
        build_tool_image();
        let prefix = format!("ka{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-ka-{prefix}");
        config.instance = prefix.clone();
        Self {
            sandbox: DockerToolSandbox::connect(config).unwrap(),
            data_path: data_dir.path().to_owned(),
            _data_dir: data_dir,
            prefix,
        }
    }

    fn agent(&self, name: &str, memory_mb: u64) -> AgentSpec {
        let mut agent = agent_spec(&format!("{}-{name}", self.prefix));
        agent.workspace_dir = self
            .data_path
            .join("agents")
            .join(agent.id.as_str())
            .join("workspace");
        agent.resources.memory_mb = memory_mb;
        agent
    }

    async fn start(&self, agent: &AgentSpec) -> (RunId, Box<dyn SandboxSession>) {
        let run = RunId::new();
        let session = self
            .sandbox
            .start(agent, run, NetworkMode::None)
            .await
            .unwrap();
        (run, session)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let label = format!("label={LABEL_INSTANCE}={}", self.prefix);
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

async fn exec(session: &dyn SandboxSession, req: ExecRequest) -> ToolExecOutput {
    tokio::time::timeout(PROMPT * 2, session.exec(req, EXEC_TIMEOUT))
        .await
        .expect("exec did not return")
        .unwrap()
}

async fn sh(session: &dyn SandboxSession, script: &str) -> ToolExecOutput {
    exec(session, ExecRequest::shell(script)).await
}

fn ok(out: &ToolExecOutput) -> String {
    assert_eq!(
        (out.termination, out.exit_code),
        (Termination::Exited, Some(0)),
        "stdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

/// Not reported as a memory-limit hit.
fn not_memory_limit(out: &ToolExecOutput) {
    assert_ne!(out.termination, Termination::ResourceLimit, "{out:?}");
    let stderr = text(&out.stderr);
    assert!(!stderr.contains("memory limit"), "{stderr}");
}

/// Wait until the run's container is no longer running.
async fn wait_stopped(run: RunId) {
    let name = containers_of_run(run).pop().unwrap();
    let stopped = wait_until(Duration::from_secs(20), || {
        let name = name.clone();
        async move {
            docker()
                .inspect_container(&name, None)
                .await
                .ok()
                .and_then(|c| c.state)
                .is_some_and(|s| s.running != Some(true))
        }
    })
    .await;
    assert!(stopped.is_ok(), "the container did not stop");
}

/// An exec in the container's own process that exceeds the memory limit.
/// Docker occasionally misses the OOM event under runc; retried like the
/// other memory-limit tests.
async fn oom(session: &dyn SandboxSession) -> ToolExecOutput {
    let mut last = None;
    for _ in 0..3 {
        let out = exec(session, ExecRequest::new(["python3", "-c", HOG])).await;
        let engine_missed = out.termination == Termination::Exited && out.exit_code == Some(137);
        last = Some(out);
        if !engine_missed {
            break;
        }
    }
    last.unwrap()
}

/// `kill -9 -1` is the last thing the command does: the exec returns before
/// the container stops. The next command is not told about a memory limit.
#[tokio::test]
async fn keep_alive_killed_as_the_last_command_is_not_a_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("last", 256);
    let (run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    let out = sh(&*session, "kill -9 -1").await;
    not_memory_limit(&out);
    wait_stopped(run).await;
    let next = sh(&*session, "cat /workspace/keep").await;
    not_memory_limit(&next);
    assert_eq!(ok(&next), "kept\n");
    session.stop().await.unwrap();
}

/// A background process kills the keep-alive process after its exec
/// returned; the next command is not told about a memory limit.
#[tokio::test]
async fn keep_alive_killed_between_execs_is_not_a_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("bg", 256);
    let (run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    ok(&sh(&*session, "(sleep 1; kill -9 -1) >/dev/null 2>&1 &").await);
    wait_stopped(run).await;
    let next = sh(&*session, "cat /workspace/keep").await;
    not_memory_limit(&next);
    assert_eq!(ok(&next), "kept\n");
    session.stop().await.unwrap();
}

/// After the agent killed its keep-alive process (and the container was
/// started again), a real memory-limit hit is still reported: in the exec
/// it happens in, and, under gVisor, when it ends the sandbox between
/// execs (the init's log line of the earlier kill must not count).
#[tokio::test]
async fn memory_limit_after_a_keep_alive_kill_is_still_reported() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("after", 64);
    let (run, session) = h.start(&a).await;
    not_memory_limit(&sh(&*session, "kill -9 -1; sleep 2").await);
    assert_eq!(ok(&sh(&*session, "echo up").await), "up\n");

    let hit = oom(&*session).await;
    assert_eq!(hit.termination, Termination::ResourceLimit, "{hit:?}");
    assert_eq!(ok(&sh(&*session, "echo up").await), "up\n");

    // Again a kill, then a memory-limit hit from the background.
    not_memory_limit(&sh(&*session, "kill -9 -1; sleep 2").await);
    ok(&sh(
        &*session,
        &format!("(sleep 1; python3 -c '{HOG}') >/dev/null 2>&1 &"),
    )
    .await);
    if agents_sandbox::test_runtime() == "runsc" {
        wait_stopped(run).await;
        let next = sh(&*session, "echo next").await;
        assert_eq!(ok(&next), "next\n");
        let stderr = text(&next.stderr);
        assert!(stderr.contains(SANDBOX_ENDED_NOTE), "{stderr}");
    } else {
        // runc: only the background process dies.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(ok(&sh(&*session, "echo next").await), "next\n");
    }
    session.stop().await.unwrap();
}
