//! gvisor-sandbox task 4.5 acceptance (independent tester, round 1): the
//! agent ending its own container from inside must not be reported as a
//! memory-limit hit, while a real memory-limit hit still must be.
//!
//! Angles attacked here (beyond `keep_alive_kill.rs` and
//! `acceptance_gv2_resources_r2.rs`):
//!
//! - killing only the keep-alive process (by pid, with SIGKILL, SIGTERM or
//!   SIGHUP), in the middle of a command and as its last action;
//! - killing the init (`kill -9 1`) in the middle of a command (the docs
//!   claim this is recognised);
//! - `kill -9 -1` while another command of the same run is in flight;
//! - `kill -9 -1` after an earlier memory-limit hit of the same container
//!   (runc keeps `OOMKilled` sticky for the container's life);
//! - repeated and concurrent memory-limit hits: under gVisor each one must
//!   be reported as such on the first try (no retry that could hide a
//!   memory-limit hit misread as a keep-alive kill);
//! - memory-limit hits caused by child processes of the command.
//!
//! Black-box: only the public sandbox API and the Docker CLI. Every test
//! must pass under runc and runsc (`AGENTS_TEST_RUNTIME`).

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Once;
use std::time::Duration;

use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxError, SandboxSession, Termination, ToolExecOutput,
    ToolSandbox,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SANDBOX_ENDED_NOTE, SandboxConfig};
use common::{containers_of_run, docker, image_present, text, wait_until};

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(60);
const PROMPT: Duration = Duration::from_secs(45);
/// Allocates far more than any limit used here, in one process.
const HOG: &str = "b=[bytearray(1<<20) for _ in range(2048)]";
/// Prints the pid of the container's keep-alive process (`sleep infinity`).
const KEEP_ALIVE_PID: &str = "for p in /proc/[0-9]*; do \
    if [ \"$(tr '\\0' ' ' < $p/cmdline 2>/dev/null)\" = 'sleep infinity ' ]; then \
    echo ${p#/proc/}; fi; done";

fn gvisor() -> bool {
    agents_sandbox::test_runtime() == "runsc"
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
        let prefix = format!("gv3k{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-gv3k-{prefix}");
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
        let _ = Command::new("docker")
            .args(["network", "rm", &self.sandbox.config().network])
            .output();
    }
}

async fn try_exec(
    session: &dyn SandboxSession,
    req: ExecRequest,
) -> Result<ToolExecOutput, SandboxError> {
    tokio::time::timeout(PROMPT * 2, session.exec(req, EXEC_TIMEOUT))
        .await
        .expect("exec did not return")
}

async fn exec(session: &dyn SandboxSession, req: ExecRequest) -> ToolExecOutput {
    try_exec(session, req).await.unwrap()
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

/// Not reported as a memory-limit hit. An error of the exec itself (the
/// container stopped under it for a reason that is not the memory limit)
/// is acceptable too.
fn not_memory_limit(out: &Result<ToolExecOutput, SandboxError>, what: &str) {
    let runtime = agents_sandbox::test_runtime();
    match out {
        Ok(o) => eprintln!(
            "[{runtime}] {what}: {:?} {:?} stderr: {}",
            o.termination,
            o.exit_code,
            text(&o.stderr).trim()
        ),
        Err(e) => eprintln!("[{runtime}] {what}: error: {e}"),
    }
    let Ok(out) = out else {
        return;
    };
    assert_ne!(
        out.termination,
        Termination::ResourceLimit,
        "{what}: {out:?}"
    );
    let stderr = text(&out.stderr);
    assert!(!stderr.contains("memory limit"), "{what}: {stderr}");
}

/// A memory-limit hit, reported as such.
fn memory_limit(out: &ToolExecOutput, what: &str) {
    assert_eq!(
        out.termination,
        Termination::ResourceLimit,
        "{what}: stdout: {}\nstderr: {}\n{out:?}",
        text(&out.stdout),
        text(&out.stderr)
    );
}

/// The next command runs, sees the workspace, and is not told about a
/// memory limit.
async fn healthy_after(session: &dyn SandboxSession, what: &str) {
    let next = sh(session, "cat /workspace/keep").await;
    not_memory_limit(&Ok(next.clone()), what);
    assert_eq!(ok(&next), "kept\n", "{what}");
}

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

/// A memory-limit hit of the exec's own process. Under runc Docker
/// occasionally misses the OOM event and the existing tests retry; under
/// gVisor there is no retry: a memory-limit hit misread as a keep-alive
/// kill (`Exited`, 137) must not be hidden.
async fn oom(session: &dyn SandboxSession) -> ToolExecOutput {
    let tries = if gvisor() { 1 } else { 3 };
    let mut last = None;
    for _ in 0..tries {
        let out = exec(session, ExecRequest::new(["python3", "-c", HOG])).await;
        let engine_missed = out.termination == Termination::Exited && out.exit_code == Some(137);
        last = Some(out);
        if !engine_missed {
            break;
        }
    }
    last.unwrap()
}

/// Killing only the keep-alive process, by pid, with several signals, in
/// the middle of a command: never a memory limit, and the next command
/// works with the workspace intact.
#[tokio::test]
async fn killing_the_keep_alive_by_pid_mid_command_is_not_a_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("pid", 256);
    let (_run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    for signal in ["KILL", "TERM", "HUP"] {
        let pid = ok(&sh(&*session, KEEP_ALIVE_PID).await);
        let pid = pid.trim();
        assert!(
            !pid.is_empty() && pid.parse::<u32>().is_ok(),
            "keep-alive pid: {pid:?}"
        );
        let out = try_exec(
            &*session,
            ExecRequest::shell(format!("kill -{signal} {pid}; sleep 5; echo after")),
        )
        .await;
        not_memory_limit(&out, &format!("SIG{signal} mid-command"));
        healthy_after(&*session, &format!("after SIG{signal}")).await;
    }
    session.stop().await.unwrap();
}

/// Killing only the keep-alive process as the last thing a command does:
/// the command returns before the container stops.
#[tokio::test]
async fn killing_the_keep_alive_by_pid_as_last_action_is_not_a_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("pidlast", 256);
    let (run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    for round in 0..2 {
        let pid = ok(&sh(&*session, KEEP_ALIVE_PID).await);
        let out = try_exec(
            &*session,
            ExecRequest::shell(format!("kill -9 {}", pid.trim())),
        )
        .await;
        not_memory_limit(&out, &format!("round {round}"));
        wait_stopped(run).await;
        healthy_after(&*session, &format!("round {round}")).await;
    }
    session.stop().await.unwrap();
}

/// `kill -9 1` followed by more work in the same command. Under gVisor the
/// init dies (the docs say this is recognised when it is not the command's
/// last action); under runc the kernel ignores it.
#[tokio::test]
async fn killing_the_init_mid_command_is_not_a_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("init", 256);
    let (_run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    let out = try_exec(
        &*session,
        ExecRequest::shell("kill -9 1; sleep 5; echo after"),
    )
    .await;
    not_memory_limit(&out, "kill -9 1 mid-command");
    healthy_after(&*session, "after kill -9 1").await;
    session.stop().await.unwrap();
}

/// `kill -9 -1` while another command of the same run is in flight: neither
/// command is reported as a memory limit, nor is the next one.
#[tokio::test]
async fn kill_all_with_another_command_in_flight_is_not_a_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("flight", 256);
    let (_run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    let long = try_exec(&*session, ExecRequest::shell("sleep 20; echo late"));
    let killer = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        try_exec(&*session, ExecRequest::shell("kill -9 -1; sleep 3")).await
    };
    let (long, killer) = tokio::join!(long, killer);
    not_memory_limit(&long, "in-flight command");
    not_memory_limit(&killer, "killer");
    if let Ok(long) = &long {
        assert!(!text(&long.stdout).contains("late"), "{long:?}");
    }
    healthy_after(&*session, "after concurrent kill").await;
    session.stop().await.unwrap();
}

/// A memory-limit hit first (runc keeps the engine's `OOMKilled` set for the
/// container's life; gVisor restarts the container), then `kill -9 -1`: the
/// kill is not reported as a second memory-limit hit, mid-command or as the
/// last action.
#[tokio::test]
async fn kill_all_after_a_memory_limit_hit_is_not_a_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("afteroom", 64);
    let (run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    let hit = oom(&*session).await;
    memory_limit(&hit, "first hit");

    let out = try_exec(&*session, ExecRequest::shell("kill -9 -1; sleep 3")).await;
    not_memory_limit(&out, "kill -9 -1 mid-command after a hit");
    healthy_after(&*session, "after the mid-command kill").await;

    let hit = oom(&*session).await;
    memory_limit(&hit, "second hit");
    let out = try_exec(&*session, ExecRequest::shell("kill -9 -1")).await;
    not_memory_limit(&out, "kill -9 -1 as last action after a hit");
    wait_stopped(run).await;
    healthy_after(&*session, "after the last-action kill").await;
    session.stop().await.unwrap();
}

/// Memory-limit hits alternating with keep-alive kills, several times in
/// one run: every hit is reported, every kill is not.
#[tokio::test]
async fn alternating_kills_and_memory_limit_hits_are_told_apart() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("alt", 64);
    let (_run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    for round in 0..3 {
        let hit = oom(&*session).await;
        memory_limit(&hit, &format!("round {round} hit"));
        let out = try_exec(&*session, ExecRequest::shell("kill -9 -1; sleep 3")).await;
        not_memory_limit(&out, &format!("round {round} kill"));
        healthy_after(&*session, &format!("round {round}")).await;
    }
    session.stop().await.unwrap();
}

/// Several sandboxes hit their memory limit at the same time (a loaded
/// host): each hit is reported.
#[tokio::test]
async fn concurrent_memory_limit_hits_are_each_reported() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut sessions = Vec::new();
    for i in 0..4 {
        let a = h.agent(&format!("conc{i}"), 64);
        sessions.push(h.start(&a).await.1);
    }
    let hits = futures::future::join_all(sessions.iter().map(|s| oom(&**s))).await;
    for (i, hit) in hits.iter().enumerate() {
        memory_limit(hit, &format!("sandbox {i}"));
    }
    for s in sessions {
        s.stop().await.unwrap();
    }
}

/// Under gVisor a memory-limit hit caused by child processes of the
/// command (two hogs in the background, the shell waiting) ends the
/// sandbox and is reported as such. Under runc only a hog dies and the
/// command goes on; it must then not be a memory-limit report of the kill
/// that follows.
#[tokio::test]
async fn memory_limit_hit_of_child_processes_is_reported() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("child", 64);
    let (_run, session) = h.start(&a).await;
    let script = format!("python3 -c '{HOG}' & python3 -c '{HOG}' & wait; sleep 2; echo after");
    let out = exec(&*session, ExecRequest::shell(script)).await;
    if gvisor() {
        memory_limit(&out, "children");
        let stderr = text(&out.stderr);
        assert!(stderr.contains(SANDBOX_ENDED_NOTE), "{stderr}");
    } else {
        assert_eq!(text(&out.stdout), "after\n", "{out:?}");
    }
    assert_eq!(ok(&sh(&*session, "echo up").await), "up\n");
    session.stop().await.unwrap();
}
