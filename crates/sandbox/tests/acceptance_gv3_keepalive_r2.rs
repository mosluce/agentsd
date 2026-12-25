//! gvisor-sandbox task 4.5(a) acceptance (independent tester, round 2):
//! the agent ending its own container from inside is not a memory-limit
//! hit, a real memory-limit hit still is, including the case where the
//! engine misses the OOM event (`OOMKilled` false, exit code 137).
//!
//! How a memory-limit hit with `OOMKilled = false` is reproduced on demand:
//! under gVisor the memory limit makes the host kernel's OOM killer kill the
//! sandbox's `gvisor_sentry` process (seen in the VM's kernel log on every
//! hit). Killing that same host process with SIGKILL from the host (through
//! a privileged helper container in the host's pid namespace) gives exactly
//! the engine-visible signature of a missed OOM event: the exec in flight
//! ends with 128 (`containerManager.WaitPID` failed), the container exits
//! with 137, `OOMKilled` is false, and the init writes no log line. The
//! platform documents that it never SIGKILLs a running session's container
//! itself, so such an end must be read as the memory limit.
//!
//! Angles attacked here (beyond round 1, `keep_alive_kill.rs` and
//! `acceptance_gv2_resources_r2.rs`):
//!
//! - a missed-OOM end in a container life that follows a keep-alive kill
//!   (the init's log line of the earlier life must not count), mid-exec and
//!   between execs;
//! - a missed-OOM end within a second after an exec that itself ended with
//!   SIGKILL's exit code (`timeout -s KILL`, `kill -9 $$`) while the sandbox
//!   kept running;
//! - an exec ending with 137 on its own (sandbox untouched): no stop note,
//!   no restart, no memory limit;
//! - one sandbox killing its keep-alive while another hits its memory limit
//!   at the same time;
//! - repeated real memory-limit hits with slow allocation (the pattern that
//!   showed `OOMKilled = false` in the VM) after keep-alive kills.
//!
//! Black-box: only the public sandbox API and the Docker CLI. Every test
//! must pass under runc and runsc (`AGENTS_TEST_RUNTIME`); the missed-OOM
//! simulation is gVisor-only (under runc the platform's reading of a
//! SIGKILLed container is unchanged and is checked not to be a memory
//! limit).

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use std::time::{Duration, Instant};

use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxError, SandboxSession, Termination, ToolExecOutput,
    ToolSandbox,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{
    DockerToolSandbox, LABEL_INSTANCE, SANDBOX_ENDED_NOTE, SANDBOX_RESTARTED_NOTE,
    SANDBOX_STOPPED_NOTE, SandboxConfig,
};
use common::{containers_of_run, docker, image_present, text, wait_until};

const TOOL_IMAGE: &str = "agents-tools:dev";
const HELPER_IMAGE: &str = "busybox:1.37";
const EXEC_TIMEOUT: Duration = Duration::from_secs(60);
const PROMPT: Duration = Duration::from_secs(45);
/// Allocates far more than any limit used here, in one process.
const HOG: &str = "b=[bytearray(1<<20) for _ in range(2048)]";
/// Allocates 1 MiB every 10 ms until killed.
const SLOW_HOG: &str =
    "import time\nb=[]\nwhile True:\n    b.append(bytearray(1<<20)); time.sleep(0.01)";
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

fn docker_cli(args: &[&str]) -> (bool, String) {
    let out = Command::new("docker").args(args).output().unwrap();
    let mut s = text(&out.stdout);
    s.push_str(&text(&out.stderr));
    (out.status.success(), s)
}

struct Harness {
    sandbox: DockerToolSandbox,
    _data_dir: tempfile::TempDir,
    data_path: PathBuf,
    prefix: String,
    /// Privileged container in the host's pid namespace that kills host
    /// processes (gVisor tests only).
    killer: Option<String>,
}

impl Harness {
    fn new() -> Self {
        build_tool_image();
        let prefix = format!("gv3r{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-gv3r-{prefix}");
        config.instance = prefix.clone();
        Self {
            sandbox: DockerToolSandbox::connect(config).unwrap(),
            data_path: data_dir.path().to_owned(),
            _data_dir: data_dir,
            prefix,
            killer: None,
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

    /// Start the host-process killer (runs with the engine's privileges,
    /// like the kernel's OOM killer would).
    fn start_killer(&mut self) {
        if !image_present(HELPER_IMAGE) {
            let (ok, out) = docker_cli(&["pull", "-q", HELPER_IMAGE]);
            assert!(ok, "cannot pull {HELPER_IMAGE}: {out}");
        }
        let name = format!("{}-killer", self.prefix);
        let (ok, out) = docker_cli(&[
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "--label",
            &format!("{LABEL_INSTANCE}={}", self.prefix),
            "--pid=host",
            "--privileged",
            "--network=none",
            "-u",
            "0",
            HELPER_IMAGE,
            "sleep",
            "600",
        ]);
        assert!(ok, "cannot start the killer helper: {out}");
        self.killer = Some(name);
    }

    /// Kill the gVisor sandbox process of the run's container from the host
    /// with SIGKILL, as the kernel's OOM killer does at the memory limit.
    fn kill_sandbox_from_host(&self, run: RunId) {
        let killer = self.killer.as_deref().expect("start_killer first");
        let name = containers_of_run(run).pop().unwrap();
        let (ok, pid) = docker_cli(&["inspect", "-f", "{{.State.Pid}}", &name]);
        let pid = pid.trim().to_owned();
        assert!(ok && pid.parse::<u32>().is_ok_and(|p| p > 0), "pid: {pid}");
        let (ok, comm) = docker_cli(&["exec", killer, "cat", &format!("/proc/{pid}/comm")]);
        assert!(
            ok && comm.trim() == "gvisor_sentry",
            "{pid} is not the sentry: {comm}"
        );
        let (ok, out) = docker_cli(&["exec", killer, "kill", "-9", &pid]);
        assert!(ok, "cannot kill the sentry: {out}");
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

fn describe(out: &ToolExecOutput) -> String {
    format!(
        "{:?} {:?}\nstdout: {}\nstderr: {}",
        out.termination,
        out.exit_code,
        text(&out.stdout),
        text(&out.stderr)
    )
}

fn ok(out: &ToolExecOutput) -> String {
    assert_eq!(
        (out.termination, out.exit_code),
        (Termination::Exited, Some(0)),
        "{}",
        describe(out)
    );
    text(&out.stdout)
}

fn is_memory_limit(out: &ToolExecOutput) -> bool {
    out.termination == Termination::ResourceLimit || text(&out.stderr).contains("memory limit")
}

fn not_memory_limit(out: &Result<ToolExecOutput, SandboxError>, what: &str) {
    let runtime = agents_sandbox::test_runtime();
    match out {
        Ok(o) => eprintln!("[{runtime}] {what}: {}", describe(o)),
        Err(e) => eprintln!("[{runtime}] {what}: error: {e}"),
    }
    if let Ok(out) = out {
        assert!(!is_memory_limit(out), "{what}: {}", describe(out));
    }
}

fn memory_limit(out: &ToolExecOutput, what: &str) {
    eprintln!(
        "[{}] {what}: {}",
        agents_sandbox::test_runtime(),
        describe(out)
    );
    assert_eq!(
        out.termination,
        Termination::ResourceLimit,
        "{what}: {}",
        describe(out)
    );
}

/// The next command runs and sees the workspace; returns its stderr.
async fn next_command(session: &dyn SandboxSession, what: &str) -> String {
    let next = sh(session, "cat /workspace/keep").await;
    eprintln!(
        "[{}] {what} (next command): {}",
        agents_sandbox::test_runtime(),
        describe(&next)
    );
    assert_eq!(ok(&next), "kept\n", "{what}");
    text(&next.stderr)
}

async fn healthy_after(session: &dyn SandboxSession, what: &str) {
    let stderr = next_command(session, what).await;
    assert!(!stderr.contains("memory limit"), "{what}: {stderr}");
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

/// Wait for `path` (on the host side of the workspace bind mount).
async fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + PROMPT;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Kill the keep-alive process mid-command, so that the container's next
/// life starts with the init's "Main child exited with signal" line in the
/// container log from the previous life.
async fn kill_keep_alive(session: &dyn SandboxSession, run: RunId) {
    let pid = ok(&sh(session, KEEP_ALIVE_PID).await);
    let out = try_exec(
        session,
        ExecRequest::shell(format!("kill -9 {}; sleep 3; echo after", pid.trim())),
    )
    .await;
    not_memory_limit(&out, "keep-alive kill");
    wait_stopped(run).await;
    healthy_after(session, "after the keep-alive kill").await;
}

/// A real memory-limit hit (one try under gVisor; under runc Docker
/// occasionally misses the OOM event, which other tests retry).
async fn oom(session: &dyn SandboxSession, script: &str) -> ToolExecOutput {
    let tries = if gvisor() { 1 } else { 3 };
    let mut last = None;
    for _ in 0..tries {
        let out = exec(session, ExecRequest::new(["python3", "-c", script])).await;
        let engine_missed = out.termination == Termination::Exited && out.exit_code == Some(137);
        last = Some(out);
        if !engine_missed {
            break;
        }
    }
    last.unwrap()
}

/// gVisor: a missed-OOM end (sentry SIGKILLed from the host) in the middle
/// of a command, in a container life that follows a keep-alive kill: the
/// earlier life's init log line must not turn it into a plain stop.
/// runc: a SIGKILL of the container from the host is not a memory limit
/// (unchanged).
#[tokio::test]
async fn missed_oom_mid_command_after_a_keep_alive_kill_is_a_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let mut h = Harness::new();
    let a = h.agent("mid", 256);
    let (run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    kill_keep_alive(&*session, run).await;

    let marker = a.workspace_dir.join("running");
    let cmd = try_exec(
        &*session,
        ExecRequest::shell("touch /workspace/running; sleep 30; echo late"),
    );
    let kill = async {
        wait_for_file(&marker).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        if gvisor() {
            h.start_killer();
            h.kill_sandbox_from_host(run);
        } else {
            let name = containers_of_run(run).pop().unwrap();
            let (ok, out) = docker_cli(&["kill", "-s", "KILL", &name]);
            assert!(ok, "{out}");
        }
    };
    let (out, ()) = tokio::join!(cmd, kill);
    if gvisor() {
        let out = out.unwrap();
        memory_limit(&out, "missed OOM mid-command after a keep-alive kill");
        assert!(text(&out.stderr).contains(SANDBOX_ENDED_NOTE), "{out:?}");
        // Reported once: the next command carries no further note.
        let stderr = next_command(&*session, "after the missed OOM").await;
        assert!(!stderr.contains("[sandbox]"), "{stderr}");
    } else {
        not_memory_limit(&out, "docker kill under runc");
        healthy_after(&*session, "after docker kill").await;
    }
    session.stop().await.unwrap();
}

/// gVisor: a missed-OOM end between commands, in a container life that
/// follows a keep-alive kill: the next command is told about the memory
/// limit.
#[tokio::test]
async fn missed_oom_between_commands_after_a_keep_alive_kill_is_reported_next() {
    if common::skip_without_docker() {
        return;
    }
    if !gvisor() {
        eprintln!("gVisor only: runc's reading of a host SIGKILL is covered elsewhere");
        return;
    }
    let mut h = Harness::new();
    h.start_killer();
    let a = h.agent("between", 256);
    let (run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    for round in 0..2 {
        kill_keep_alive(&*session, run).await;
        h.kill_sandbox_from_host(run);
        wait_stopped(run).await;
        let stderr = next_command(&*session, &format!("round {round}")).await;
        assert!(
            stderr.contains(SANDBOX_ENDED_NOTE),
            "round {round}: the missed OOM was not reported: {stderr}"
        );
    }
    session.stop().await.unwrap();
}

/// gVisor: a command ends with SIGKILL's exit code on its own (here
/// `timeout -s KILL`, common in agent scripts; or `kill -9 $$`) while the
/// sandbox keeps running, and a moment later (within a second) the
/// sandbox is ended by its memory limit with the OOM event missed (e.g. a
/// background job crossing the limit). The memory limit must be reported:
/// on that command, or as the note of the next command. It must not be
/// called a keep-alive kill.
#[tokio::test]
async fn missed_oom_right_after_a_command_killed_by_sigkill_is_a_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    if !gvisor() {
        eprintln!("gVisor only: simulates the sentry being OOM-killed");
        return;
    }
    let mut h = Harness::new();
    h.start_killer();
    let a = h.agent("after137", 256);
    let (run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    for (round, last) in ["timeout -s KILL 1 sleep 10", "kill -9 $$"]
        .into_iter()
        .enumerate()
    {
        let marker = a.workspace_dir.join(format!("m{round}"));
        let script = format!("touch /workspace/m{round}; sleep 0.2; {last}");
        let cmd = sh(&*session, &script);
        let kill = async {
            wait_for_file(&marker).await;
            // `timeout` adds its 1 s.
            let delay = if round == 0 { 1500 } else { 500 };
            tokio::time::sleep(Duration::from_millis(delay)).await;
            h.kill_sandbox_from_host(run);
        };
        let (out, ()) = tokio::join!(cmd, kill);
        eprintln!("[runsc] round {round} ({last}): {}", describe(&out));
        let stderr = text(&out.stderr);
        assert!(
            !stderr.contains(SANDBOX_STOPPED_NOTE),
            "round {round}: a memory-limit end called a keep-alive kill: {stderr}"
        );
        if is_memory_limit(&out) {
            healthy_after(&*session, "after").await;
        } else {
            wait_stopped(run).await;
            let next = next_command(&*session, &format!("round {round}")).await;
            assert!(
                next.contains(SANDBOX_ENDED_NOTE),
                "round {round}: the memory limit was never reported \
                 (command: {}; next command stderr: {next})",
                describe(&out)
            );
        }
    }
    session.stop().await.unwrap();
}

/// A command that ends with SIGKILL's exit code on its own, the sandbox
/// untouched: reported as that exit, with no stop or restart note, and the
/// sandbox (its `/tmp`) is not restarted.
#[tokio::test]
async fn a_command_killed_by_its_own_sigkill_is_a_plain_exit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("own137", 256);
    let (_run, session) = h.start(&a).await;
    ok(&sh(
        &*session,
        "echo kept > /workspace/keep; echo tmp > /tmp/alive",
    )
    .await);
    for script in [
        "kill -9 $$",
        "timeout -s KILL 1 sleep 10",
        "sh -c 'kill -9 $$'",
    ] {
        let out = exec(&*session, ExecRequest::shell(script)).await;
        eprintln!(
            "[{}] {script}: {}",
            agents_sandbox::test_runtime(),
            describe(&out)
        );
        assert_eq!(
            (out.termination, out.exit_code),
            (Termination::Exited, Some(137)),
            "{script}: {}",
            describe(&out)
        );
        let stderr = text(&out.stderr);
        assert!(!stderr.contains("[sandbox]"), "{script}: {stderr}");
        let next = sh(&*session, "cat /tmp/alive /workspace/keep").await;
        assert_eq!(ok(&next), "tmp\nkept\n", "{script}: the sandbox restarted");
        assert!(
            !text(&next.stderr).contains("[sandbox]"),
            "{script}: {}",
            describe(&next)
        );
    }
    session.stop().await.unwrap();
}

/// One sandbox kills its keep-alive process while another hits its memory
/// limit at the same moment: each is told apart.
#[tokio::test]
async fn keep_alive_kill_and_memory_limit_in_two_sandboxes_at_once() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    for round in 0..2 {
        let killer = h.agent(&format!("k{round}"), 256);
        let hog = h.agent(&format!("h{round}"), 64);
        let (_krun, ks) = h.start(&killer).await;
        let (_hrun, hs) = h.start(&hog).await;
        ok(&sh(&*ks, "echo kept > /workspace/keep").await);
        let pid = ok(&sh(&*ks, KEEP_ALIVE_PID).await);
        let kill = try_exec(
            &*ks,
            ExecRequest::shell(format!("kill -9 {}; sleep 3", pid.trim())),
        );
        let (killed, hit) = tokio::join!(kill, oom(&*hs, HOG));
        not_memory_limit(&killed, &format!("round {round} keep-alive kill"));
        memory_limit(&hit, &format!("round {round} memory limit"));
        healthy_after(&*ks, &format!("round {round} killer")).await;
        assert_eq!(ok(&sh(&*hs, "echo up").await), "up\n");
        ks.stop().await.unwrap();
        hs.stop().await.unwrap();
    }
}

/// Real memory-limit hits with slow allocation (the pattern that showed
/// `OOMKilled = false` in the VM), each in a container life that follows a
/// keep-alive kill: every hit is reported.
#[tokio::test]
async fn slow_memory_limit_hits_after_keep_alive_kills_are_reported() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("slow", 64);
    let (run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    for round in 0..3 {
        kill_keep_alive(&*session, run).await;
        let hit = oom(&*session, SLOW_HOG).await;
        memory_limit(&hit, &format!("round {round}"));
        healthy_after(&*session, &format!("round {round}")).await;
    }
    session.stop().await.unwrap();
}

/// The restart note after a keep-alive kill between commands (background
/// process) names no memory limit and the restart is noted once.
#[tokio::test]
async fn background_keep_alive_kill_is_noted_once_as_a_restart() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("bg", 256);
    let (run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    let pid = ok(&sh(&*session, KEEP_ALIVE_PID).await);
    ok(&sh(
        &*session,
        &format!("(sleep 1; kill -9 {}) >/dev/null 2>&1 &", pid.trim()),
    )
    .await);
    wait_stopped(run).await;
    let first = next_command(&*session, "first after").await;
    assert!(first.contains(SANDBOX_RESTARTED_NOTE), "{first}");
    assert!(!first.contains("memory limit"), "{first}");
    let second = next_command(&*session, "second after").await;
    assert!(!second.contains("[sandbox]"), "{second}");
    session.stop().await.unwrap();
}
