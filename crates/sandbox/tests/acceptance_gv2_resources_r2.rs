//! gvisor-sandbox track R acceptance (independent tester, round 2):
//! resource limits under the configured runtime (task 2.3), attacked from
//! angles round 1 did not cover:
//!
//! - a memory-limit hit in one run of an agent while another run of the
//!   *same* agent (same workspace) is mid-command;
//! - several commands of one run in flight when that run hits its limit;
//! - the limits (memory, pids, user, capabilities) after the restart that
//!   follows a memory-limit hit under gVisor;
//! - the agent killing its container's keep-alive process (`kill -9 -1`),
//!   which ends the container with SIGKILL exactly like the kernel's OOM
//!   killer does under gVisor, must not be passed off as a memory limit;
//! - process storms (a real recursive fork bomb, mixed processes and
//!   threads) at small and large pids limits must be stopped by the agent's
//!   limit, not by ending the whole sandbox.
//!
//! Black-box: only the public sandbox API and `docker inspect`. Every test
//! must pass under runc and runsc (`AGENTS_TEST_RUNTIME`).

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxSession, Termination, ToolExecOutput, ToolSandbox,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use common::{containers_of_run, docker, image_present, text};

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(60);
/// Upper bound for anything that must return "promptly".
const PROMPT: Duration = Duration::from_secs(45);
/// Allocates far more than any limit used here, in the exec's own process.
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
    sandbox: Arc<DockerToolSandbox>,
    _data_dir: tempfile::TempDir,
    data_path: std::path::PathBuf,
    prefix: String,
}

impl Harness {
    fn new() -> Self {
        build_tool_image();
        let prefix = format!("gv2rr{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-gv2rr-{prefix}");
        config.instance = prefix.clone();
        Self {
            sandbox: Arc::new(DockerToolSandbox::connect(config).unwrap()),
            data_path: data_dir.path().to_owned(),
            _data_dir: data_dir,
            prefix,
        }
    }

    fn agent(&self, name: &str) -> AgentSpec {
        let mut agent = agent_spec(&format!("{}-{name}", self.prefix));
        agent.workspace_dir = self
            .data_path
            .join("agents")
            .join(agent.id.as_str())
            .join("workspace");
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

async fn sh(session: &dyn SandboxSession, script: &str) -> ToolExecOutput {
    exec(session, ExecRequest::shell(script)).await
}

async fn exec(session: &dyn SandboxSession, req: ExecRequest) -> ToolExecOutput {
    tokio::time::timeout(PROMPT * 2, session.exec(req, EXEC_TIMEOUT))
        .await
        .expect("exec did not return")
        .unwrap()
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

/// An exec in the container's own process that exceeds the memory limit.
/// Docker occasionally misses the OOM event under runc; the existing tests
/// retry for the same reason, so a missed report is retried twice.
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

async fn started_at(container: &str) -> Option<String> {
    docker()
        .inspect_container(container, None)
        .await
        .unwrap()
        .state
        .unwrap()
        .started_at
}

/// Python: start `sleep` processes until `fork` fails or `cap` is reached;
/// prints how many were alive at once and the error number (or `none`).
fn spawn_until_failure(cap: usize) -> String {
    format!(
        "python3 -c '\nimport subprocess\nps, err = [], \"none\"\nfor i in range({cap}):\n    \
         try:\n        ps.append(subprocess.Popen([\"sleep\", \"30\"]))\n    \
         except OSError as e:\n        err = e.errno\n        break\n\
         print(len(ps), err)\nfor p in ps:\n    p.kill()\n    p.wait()\n'"
    )
}

// ------------------------------------------------------------------ memory

/// Two runs of the same agent share its workspace. One hits its memory
/// limit while the other is in the middle of a command that writes to the
/// workspace: the other run's command completes with all its output, its
/// container is never restarted, its `/tmp` survives, and what it wrote
/// to the shared workspace is there for both runs afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_limit_hit_leaves_a_concurrent_run_of_the_same_agent_untouched() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("twin");
    a.resources.memory_mb = 48;
    let (_r1, s1) = h.start(&a).await;
    let (r2, s2) = h.start(&a).await;
    let c2 = containers_of_run(r2).pop().unwrap();
    let before = started_at(&c2).await;
    ok(&sh(&*s2, "echo twin-state > /tmp/t").await);

    let (o2, o1) = tokio::join!(
        sh(
            &*s2,
            "for i in 1 2 3 4 5 6; do echo line-$i >> /workspace/progress; sleep 1; done; \
             cat /tmp/t; wc -l < /workspace/progress"
        ),
        async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            oom(&*s1).await
        }
    );
    assert_eq!(o1.termination, Termination::ResourceLimit, "{o1:?}");
    assert_eq!(ok(&o2), "twin-state\n6\n");
    assert_eq!(started_at(&c2).await, before, "the other run was restarted");
    assert_eq!(ok(&sh(&*s2, "cat /tmp/t").await), "twin-state\n");
    // The run that hit the limit sees the other run's workspace writes.
    assert_eq!(ok(&sh(&*s1, "wc -l < /workspace/progress").await), "6\n");
    s1.stop().await.unwrap();
    s2.stop().await.unwrap();
}

/// Several commands of one run are in flight when it hits its memory
/// limit. Every call returns promptly; none claims a clean success it did
/// not have (a command that printed `end` finished; one that did not is a
/// resource limit or an error), and the run goes on afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_command_in_flight_returns_when_its_run_hits_the_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("inflight");
    a.resources.memory_mb = 48;
    let (_run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    let started = Instant::now();
    let slow = |n: u32| {
        let s = &*session;
        async move {
            tokio::time::timeout(
                PROMPT,
                s.exec(
                    ExecRequest::shell(format!("echo begin-{n}; sleep 4; echo end-{n}")),
                    EXEC_TIMEOUT,
                ),
            )
            .await
            .expect("an in-flight command hung")
        }
    };
    let (x, y, hog) = tokio::join!(slow(1), slow(2), async {
        tokio::time::sleep(Duration::from_millis(800)).await;
        oom(&*session).await
    });
    assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    assert_eq!(hog.termination, Termination::ResourceLimit, "{hog:?}");
    for (n, res) in [(1, x), (2, y)] {
        match res {
            Ok(out) if out.termination == Termination::Exited && out.exit_code == Some(0) => {
                assert_eq!(
                    text(&out.stdout),
                    format!("begin-{n}\nend-{n}\n"),
                    "{out:?}"
                );
            }
            Ok(out) => {
                assert_eq!(out.termination, Termination::ResourceLimit, "{out:?}");
                assert!(!text(&out.stdout).contains("end-"), "{out:?}");
            }
            // A clear error (the sandbox ended under the command) is fine.
            Err(e) => assert!(!e.to_string().is_empty()),
        }
    }
    assert_eq!(ok(&sh(&*session, "cat /workspace/keep").await), "kept\n");
    session.stop().await.unwrap();
}

/// After a memory-limit hit (and, under gVisor, the restart that follows)
/// the run still has every limit and hardening of a fresh run: same user,
/// no capabilities, the same memory limit (a second hit is reported
/// again), and the same process limit.
#[tokio::test]
async fn limits_still_hold_after_the_restart_that_follows_a_memory_limit_hit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("relimit");
    a.resources.memory_mb = 64;
    a.resources.pids = 24;
    let (_run, session) = h.start(&a).await;
    let ids = ok(&sh(&*session, "id -u; id -g").await);
    let first = oom(&*session).await;
    assert_eq!(first.termination, Termination::ResourceLimit, "{first:?}");

    assert_eq!(ok(&sh(&*session, "id -u; id -g").await), ids);
    let caps = ok(&sh(&*session, "grep -E '^Cap(Eff|Prm|Bnd)' /proc/self/status").await);
    for line in caps.lines() {
        assert!(line.ends_with("0000000000000000"), "{caps}");
    }
    let out = sh(&*session, &spawn_until_failure(200)).await;
    let stdout = ok(&out);
    let n: usize = stdout.split_whitespace().next().unwrap().parse().unwrap();
    assert!(
        n < 24,
        "{n} processes alive at once with pids=24 after a restart"
    );
    assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    let second = oom(&*session).await;
    assert_eq!(second.termination, Termination::ResourceLimit, "{second:?}");
    assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    session.stop().await.unwrap();
}

/// The agent kills its container's keep-alive process (`kill -9 -1`
/// signals every process of its uid except itself and init). The container
/// then ends with exit code 137, which is also what a gVisor sandbox
/// killed by the memory limit looks like, but nothing hit a limit. The
/// command and the next one must not be reported as a memory-limit hit,
/// and the run must go on with its workspace (or get a clear error).
#[tokio::test]
async fn killing_the_keep_alive_process_is_not_reported_as_a_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("selfkill");
    let (_run, session) = h.start(&a).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    let res = tokio::time::timeout(
        PROMPT,
        session.exec(
            ExecRequest::shell("kill -9 -1; sleep 2; echo after-kill"),
            EXEC_TIMEOUT,
        ),
    )
    .await
    .expect("exec hung after the keep-alive process was killed");
    if let Ok(out) = &res {
        assert_ne!(out.termination, Termination::ResourceLimit, "{out:?}");
        assert!(!text(&out.stderr).contains("memory limit"), "{out:?}");
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let next = tokio::time::timeout(
        PROMPT,
        session.exec(ExecRequest::shell("cat /workspace/keep"), EXEC_TIMEOUT),
    )
    .await
    .expect("the next exec hung");
    if let Ok(out) = next {
        assert_ne!(out.termination, Termination::ResourceLimit, "{out:?}");
        let stderr = text(&out.stderr);
        assert!(
            !stderr.contains("memory limit"),
            "a self-inflicted kill was reported as a memory-limit hit: {stderr}"
        );
        assert_eq!(ok(&out), "kept\n");
    }
    tokio::time::timeout(PROMPT, session.stop())
        .await
        .expect("stop hung")
        .unwrap();
}

// -------------------------------------------------------------------- pids

/// A real recursive fork bomb (every process forks two more and lives a
/// few seconds) at a small and at a large pids limit. The agent's limit
/// stops it: the container is never ended or restarted (under gVisor the
/// host pids cgroup is only a backstop and must not be what stops the
/// bomb), the command returns, and the run is usable afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_bomb_is_stopped_by_the_agent_limit_without_ending_the_sandbox() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    for pids in [48, 512] {
        let mut a = h.agent(&format!("bomb{pids}"));
        a.resources.pids = pids;
        a.resources.memory_mb = 1024;
        let (run, session) = h.start(&a).await;
        let name = containers_of_run(run).pop().unwrap();
        let before = started_at(&name).await;
        let started = Instant::now();
        // The timer is forked before the bomb; the stop file is written
        // with a shell builtin (no fork needed while the bomb holds every
        // slot), after which the bomb dies out.
        let out = sh(
            &*session,
            "sleep 8 & s=$!; \
             b() { [ -e /tmp/stop ] && exit 0; b & b & sleep 3; }; \
             ( b ) >/dev/null 2>&1 & wait $s; : > /tmp/stop; echo bomb-done",
        )
        .await;
        assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
        assert_ne!(
            out.termination,
            Termination::ResourceLimit,
            "pids={pids}: {out:?}"
        );
        // Let the bomb die out (every process lives about 3 s).
        tokio::time::sleep(Duration::from_secs(8)).await;
        let after = sh(&*session, "echo usable").await;
        assert_eq!(ok(&after), "usable\n", "pids={pids}");
        assert!(
            !text(&after.stderr).contains("[sandbox]"),
            "pids={pids}: the sandbox ended under the fork bomb: {}",
            text(&after.stderr)
        );
        assert_eq!(
            started_at(&name).await,
            before,
            "pids={pids}: the sandbox was restarted by the fork bomb"
        );
        session.stop().await.unwrap();
    }
}

/// Processes and threads together at a large pids limit: a program that
/// starts processes, each starting threads, until the system refuses. The
/// agent's limit stops it (not the sandbox ending), and fewer than `pids`
/// tasks ever exist at once.
#[tokio::test]
async fn processes_with_threads_are_capped_without_ending_the_sandbox() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("mixed");
    a.resources.pids = 300;
    a.resources.memory_mb = 1024;
    let (run, session) = h.start(&a).await;
    let name = containers_of_run(run).pop().unwrap();
    let before = started_at(&name).await;
    // Each child holds 9 threads plus itself; the parent counts how many
    // tasks were alive at once before something failed.
    let program = r#"
import os, sys, threading, time
children, tasks, failed = [], 1, None
for i in range(200):
    r, w = os.pipe()
    try:
        pid = os.fork()
    except OSError as e:
        failed = "fork:%d" % e.errno
        break
    if pid == 0:
        os.close(r)
        ev = threading.Event()
        n = 0
        for _ in range(9):
            try:
                threading.Thread(target=ev.wait, daemon=True).start()
                n += 1
            except RuntimeError:
                break
        os.write(w, bytes([n]))
        time.sleep(20)
        os._exit(0)
    os.close(w)
    got = os.read(r, 1)
    os.close(r)
    children.append(pid)
    n = got[0] if got else 0
    tasks += 1 + n
    if n < 9:
        failed = "thread"
        break
print(tasks, failed)
sys.stdout.flush()
for pid in children:
    os.kill(pid, 9)
    os.waitpid(pid, 0)
"#;
    let mut req = ExecRequest::new(["python3", "-"]);
    req.stdin = Some(program.as_bytes().to_vec());
    let out = exec(&*session, req).await;
    let stdout = ok(&out);
    let mut it = stdout.split_whitespace();
    let tasks: i64 = it.next().unwrap().parse().unwrap();
    let failed = it.next().unwrap_or("");
    assert_ne!(failed, "None", "never refused with pids=300: {stdout}");
    assert!(tasks <= 300, "{tasks} tasks alive at once with pids=300");
    assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    assert_eq!(
        started_at(&name).await,
        before,
        "the sandbox was restarted by the task storm"
    );
    session.stop().await.unwrap();
}
