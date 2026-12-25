//! Round-2 black-box acceptance tests of the tool sandbox (agent-tool-loop
//! tasks 5.1-5.5) against a real Docker engine and the tool image
//! `agents-tools:dev` (built from `images/tools` when missing).
//!
//! Focus (complementing `acceptance_tool_sandbox.rs`): exact output-cap
//! boundaries, argv passed literally, per-exec environment, timeout edge
//! cases (zero timeout, daemonised children, a command sabotaging the
//! platform's bookkeeping, fork bombs under the pids limit), sandbox start
//! failures when the engine is unreachable, and secrets never echoed in
//! errors.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxError, SandboxSession, Termination, ToolExecOutput,
    ToolSandbox,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{AssumeEgressIsolated, DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use common::{containers_of_run, image_present, text, wait_until};

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(60);
/// Generous upper bound for "returns promptly".
const PROMPT: Duration = Duration::from_secs(25);

fn ensure_tool_image() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        if image_present(TOOL_IMAGE) {
            return;
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        eprintln!("building {TOOL_IMAGE} from {}", dir.display());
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

struct Harness {
    sandbox: Arc<DockerToolSandbox>,
    data_dir: tempfile::TempDir,
    prefix: String,
}

impl Harness {
    fn new() -> Self {
        ensure_tool_image();
        let prefix = format!("atr{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-atr-{prefix}");
        config.instance = prefix.clone();
        Self {
            // Egress tests of other features run without the host firewall
            // (tests/egress_firewall.rs covers the egress probe itself).
            sandbox: Arc::new(
                DockerToolSandbox::connect(config)
                    .unwrap()
                    .with_egress_probe(Arc::new(AssumeEgressIsolated)),
            ),
            data_dir,
            prefix,
        }
    }

    fn agent(&self, name: &str) -> AgentSpec {
        let mut agent = agent_spec(&format!("{}-{name}", self.prefix));
        agent.workspace_dir = self
            .data_dir
            .path()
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
    session
        .exec(ExecRequest::shell(script), EXEC_TIMEOUT)
        .await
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

/// Count processes inside the container whose command line starts with
/// `prefix` (the image has no `ps`).
async fn count_procs(session: &dyn SandboxSession, prefix: &str) -> usize {
    let out = ok(&sh(
        session,
        &format!(
            "for d in /proc/[0-9]*; do tr '\\0' ' ' < $d/cmdline 2>/dev/null; echo; done \
             | grep -c '^{prefix}' || true"
        ),
    )
    .await);
    out.trim().parse().unwrap()
}

async fn timed_exec(
    session: &dyn SandboxSession,
    req: ExecRequest,
    timeout: Duration,
) -> (ToolExecOutput, Duration) {
    let started = Instant::now();
    let out = tokio::time::timeout(PROMPT * 2, session.exec(req, timeout))
        .await
        .expect("exec did not return")
        .unwrap();
    (out, started.elapsed())
}

// ================================================== output cap (5.3)

/// Output of exactly `max_output_bytes` is kept whole and not flagged; one
/// byte more is cut at the cap and flagged. stdout and stderr count
/// together.
#[tokio::test]
async fn output_cap_boundary_is_exact() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;

    let mut req = ExecRequest::shell("head -c 1000 /dev/zero | tr '\\0' x");
    req.max_output_bytes = 1000;
    let out = session.exec(req.clone(), EXEC_TIMEOUT).await.unwrap();
    assert_eq!(out.stdout.len(), 1000);
    assert!(!out.truncated, "exactly at the cap must not be truncated");

    req.max_output_bytes = 999;
    let out = session.exec(req, EXEC_TIMEOUT).await.unwrap();
    assert_eq!(out.stdout.len(), 999);
    assert!(out.truncated);
    assert_eq!(out.termination, Termination::Exited);
    assert_eq!(out.exit_code, Some(0));

    // 600 bytes on stdout then 400 on stderr: exactly 1000 combined.
    let mut req = ExecRequest::shell(
        "head -c 600 /dev/zero | tr '\\0' o; sleep 0.2; head -c 400 /dev/zero | tr '\\0' e >&2",
    );
    req.max_output_bytes = 1000;
    let out = session.exec(req.clone(), EXEC_TIMEOUT).await.unwrap();
    assert_eq!((out.stdout.len(), out.stderr.len()), (600, 400));
    assert!(!out.truncated);
    req.max_output_bytes = 800;
    let out = session.exec(req, EXEC_TIMEOUT).await.unwrap();
    assert_eq!(out.stdout.len() + out.stderr.len(), 800);
    assert!(out.truncated);
    assert!(out.stdout.iter().all(|b| *b == b'o'));
    assert!(out.stderr.iter().all(|b| *b == b'e'));

    session.stop().await.unwrap();
}

/// The command runs to completion even when its output is truncated (side
/// effects after the cap still happen).
#[tokio::test]
async fn truncated_command_still_completes() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    let mut req = ExecRequest::shell(
        "head -c 500000 /dev/zero | tr '\\0' y; echo done > /workspace/after-cap; exit 7",
    );
    req.max_output_bytes = 10;
    let out = session.exec(req, EXEC_TIMEOUT).await.unwrap();
    assert!(out.truncated);
    assert_eq!(out.stdout, b"yyyyyyyyyy");
    assert_eq!(
        (out.termination, out.exit_code),
        (Termination::Exited, Some(7))
    );
    assert_eq!(
        ok(&sh(&*session, "cat /workspace/after-cap").await),
        "done\n"
    );
    session.stop().await.unwrap();
}

// ===================================================== exec contract

/// argv is passed to the command verbatim: no shell interpretation by the
/// platform's wrapper (quotes, `$`, `;`, empty arguments, newlines,
/// non-ASCII, leading dashes).
#[tokio::test]
async fn argv_is_passed_verbatim() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    let args = [
        "$HOME",
        "; echo pwned",
        "",
        "a b",
        "line\nbreak",
        "'\"`id`\"'",
        "ünïcødé",
        "-n",
        "$(id)",
        "*",
    ];
    let mut argv = vec!["printf".to_owned(), "[%s]".to_owned()];
    argv.extend(args.iter().map(|s| (*s).to_owned()));
    let out = ok(&session
        .exec(ExecRequest::new(argv), EXEC_TIMEOUT)
        .await
        .unwrap());
    let expected: String = args.iter().map(|s| format!("[{s}]")).collect();
    assert_eq!(out, expected);
    assert!(!out.contains("pwned\n") && !out.contains("uid="));
    session.stop().await.unwrap();
}

/// A non-shell argv (no `sh -c`) runs directly, with the requested working
/// directory, and `$0`-style programs see their own argv[0].
#[tokio::test]
async fn direct_argv_and_workdir() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    ok(&sh(
        &*session,
        "mkdir -p sub/dir && printf 'print(1+1)' > sub/dir/x.py",
    )
    .await);
    let mut req = ExecRequest::new(["python3", "x.py"]);
    req.workdir = Some("/workspace/sub/dir".into());
    assert_eq!(ok(&session.exec(req, EXEC_TIMEOUT).await.unwrap()), "2\n");
    let out = ok(&session
        .exec(
            ExecRequest::new(["bash", "-c", "echo \"$0|$1\"", "zero", "one"]),
            EXEC_TIMEOUT,
        )
        .await
        .unwrap());
    assert_eq!(out, "zero|one\n");
    session.stop().await.unwrap();
}

/// Environment variables given to one exec are visible to that command only:
/// not to later execs, not to concurrently running ones and not in the
/// container's main process.
#[tokio::test]
async fn exec_env_is_scoped_to_one_command() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    let session: Arc<dyn SandboxSession> = Arc::from(session);

    // A long-running exec without the variable, started first.
    let bg = {
        let s = session.clone();
        tokio::spawn(async move {
            s.exec(
                ExecRequest::shell("sleep 3; echo ${PER_EXEC_TOKEN-unset}"),
                EXEC_TIMEOUT,
            )
            .await
            .unwrap()
        })
    };
    let mut req = ExecRequest::shell("echo $PER_EXEC_TOKEN; sleep 1");
    req.env = vec![("PER_EXEC_TOKEN".into(), "tok-123-scoped".into())];
    assert_eq!(
        ok(&session.exec(req, EXEC_TIMEOUT).await.unwrap()),
        "tok-123-scoped\n"
    );
    let later = ok(&sh(
        &*session,
        "echo ${PER_EXEC_TOKEN-unset}; tr '\\0' '\\n' < /proc/1/environ | grep -c tok-123 || true",
    )
    .await);
    assert_eq!(later, "unset\n0\n");
    assert_eq!(ok(&bg.await.unwrap()), "unset\n");

    // `Arc<dyn SandboxSession>` cannot be stopped by value; dropping it uses
    // the documented drop cleanup.
    drop(session);
}

/// Request env with the platform's internal marker name must not break the
/// timeout kill (the caller cannot opt out of being killed).
#[tokio::test]
async fn request_env_cannot_defeat_the_timeout_kill() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    let mut req = ExecRequest::shell("sleep 289");
    req.env = vec![
        (agents_sandbox::EXEC_MARKER_ENV.into(), "attacker".into()),
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
    ];
    let (out, elapsed) = timed_exec(&*session, req, Duration::from_secs(2)).await;
    assert_eq!(out.termination, Termination::TimedOut);
    assert!(elapsed < PROMPT, "{elapsed:?}");
    assert_eq!(count_procs(&*session, "sleep 289").await, 0);
    session.stop().await.unwrap();
}

// ========================================================= timeouts

/// A zero timeout returns promptly as TimedOut (or, if the command won the
/// race, a normal exit) and leaves the session usable.
#[tokio::test]
async fn zero_timeout_is_handled() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    let (out, elapsed) =
        timed_exec(&*session, ExecRequest::shell("sleep 288"), Duration::ZERO).await;
    assert_eq!(out.termination, Termination::TimedOut);
    assert!(elapsed < PROMPT, "{elapsed:?}");
    assert_eq!(count_procs(&*session, "sleep 288").await, 0);
    assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    session.stop().await.unwrap();
}

/// Output produced before a timeout is returned with the TimedOut result.
#[tokio::test]
async fn partial_output_survives_a_timeout() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    let (out, _) = timed_exec(
        &*session,
        ExecRequest::shell("echo out-before; echo err-before >&2; exec sleep 287"),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(out.termination, Termination::TimedOut);
    assert_eq!(text(&out.stdout), "out-before\n");
    assert_eq!(text(&out.stderr), "err-before\n");
    session.stop().await.unwrap();
}

/// A child detached with `setsid` (new session, still carrying its
/// environment) is part of the exec and is killed on timeout.
#[tokio::test]
async fn timeout_kills_setsid_children() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    let (out, elapsed) = timed_exec(
        &*session,
        ExecRequest::shell("setsid sleep 286 & nohup sleep 285 >/dev/null 2>&1 & sleep 284"),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(out.termination, Termination::TimedOut);
    assert!(elapsed < PROMPT, "{elapsed:?}");
    for p in ["sleep 286", "sleep 285", "sleep 284"] {
        assert_eq!(
            count_procs(&*session, p).await,
            0,
            "{p} survived the timeout"
        );
    }
    session.stop().await.unwrap();
}

/// Documented limitation: a double-forked child that also cleared its
/// environment cannot be identified. The exec must still return TimedOut
/// promptly, the session stays usable and stop removes the container (and
/// with it the leftover process).
#[tokio::test]
async fn double_forked_env_cleared_child_still_times_out() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a).await;
    let (out, elapsed) = timed_exec(
        &*session,
        ExecRequest::shell("env -i /bin/sh -c '/bin/sleep 283 &'; echo spawned"),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(out.termination, Termination::TimedOut);
    assert!(elapsed < PROMPT, "{elapsed:?}");
    assert_eq!(text(&out.stdout), "spawned\n");
    assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    tokio::time::timeout(PROMPT, session.stop())
        .await
        .expect("stop hung")
        .unwrap();
    assert!(containers_of_run(run).is_empty());
}

/// A command that wipes the platform's bookkeeping in `/tmp` (as a cleanup
/// step such as `find /tmp -mindepth 1 -delete` would) and then runs with a
/// cleared environment must still return TimedOut promptly.
#[tokio::test]
async fn timeout_returns_after_tmp_is_wiped() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    let (out, elapsed) = timed_exec(
        &*session,
        ExecRequest::shell("find /tmp -mindepth 1 -delete; exec env -i /bin/sleep 282"),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(out.termination, Termination::TimedOut);
    assert!(elapsed < PROMPT, "{elapsed:?}");
    assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    session.stop().await.unwrap();
}

/// Contract: "per-exec timeout kills the exec" (docs: commands that clear
/// their environment with `env -i` are still killed). That must not depend
/// on files in the agent-writable `/tmp` surviving the command: a command
/// that cleans `/tmp` and then execs with a cleared environment is still
/// killed.
#[tokio::test]
async fn timeout_kills_env_cleared_command_after_tmp_is_wiped() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    let (out, _) = timed_exec(
        &*session,
        ExecRequest::shell("find /tmp -mindepth 1 -delete; exec env -i /bin/sleep 281"),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(out.termination, Termination::TimedOut);
    assert_eq!(
        count_procs(&*session, "/bin/sleep 281").await,
        0,
        "the timed-out exec is still running inside the container"
    );
    session.stop().await.unwrap();
}

/// A fork bomb is contained by the agent's pids limit: the exec returns
/// promptly (timeout path, even though helper processes may not be
/// spawnable) and stop removes the container.
#[tokio::test]
async fn fork_bomb_is_contained() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("a");
    a.resources.pids = 48;
    a.resources.cpus = 0.5;
    let (run, session) = h.start(&a).await;
    let started = Instant::now();
    let res = tokio::time::timeout(
        PROMPT * 2,
        session.exec(
            ExecRequest::new(["bash", "-c", "b(){ b|b& }; b; sleep 280"]),
            Duration::from_secs(3),
        ),
    )
    .await
    .expect("exec hung on a fork bomb");
    assert!(started.elapsed() < PROMPT * 2, "{:?}", started.elapsed());
    // Ok(TimedOut/Exited) or an error from the engine are all acceptable,
    // as long as the call returned.
    if let Ok(out) = &res {
        assert_ne!(out.termination, Termination::Cancelled);
    }
    tokio::time::timeout(PROMPT, session.stop())
        .await
        .expect("stop hung after a fork bomb")
        .unwrap();
    assert!(containers_of_run(run).is_empty());
}

/// The platform's per-exec bookkeeping does not accumulate in the agent's
/// `/tmp` over many tool calls.
#[tokio::test]
async fn many_execs_do_not_accumulate_state() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a).await;
    for i in 0..25 {
        assert_eq!(
            ok(&sh(&*session, &format!("echo {i}")).await),
            format!("{i}\n")
        );
    }
    let n: usize = ok(&sh(&*session, "ls -A /tmp | grep -c '^\\.agents-exec' || true").await)
        .trim()
        .parse()
        .unwrap();
    assert!(n <= 2, "{n} bookkeeping files left in /tmp");
    session.stop().await.unwrap();
}

// ================================================================ OOM

/// A child OOM-killed while the command itself survives and exits 0 is a
/// normal exit, not a resource-limit termination of the tool call.
#[tokio::test]
async fn oom_of_a_child_with_successful_parent_is_exited() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("a");
    a.resources.memory_mb = 64;
    let (_run, session) = h.start(&a).await;
    let out = session
        .exec(
            ExecRequest::shell(
                "python3 -c 'b=[bytearray(1<<20) for _ in range(1024)]'; echo child=$?",
            ),
            EXEC_TIMEOUT,
        )
        .await
        .unwrap();
    if agents_sandbox::test_runtime() == "runsc" {
        // gVisor applies the memory limit to the whole sandbox: hitting it
        // ends the container, so no process (including the parent) survives
        // to exit 0. The tool call is then correctly a resource-limit
        // termination, and the session starts the container again.
        assert_eq!(out.termination, Termination::ResourceLimit, "{out:?}");
        assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    } else {
        assert_eq!(
            (out.termination, out.exit_code),
            (Termination::Exited, Some(0)),
            "{}",
            text(&out.stderr)
        );
        assert_eq!(text(&out.stdout), "child=137\n");
    }
    // And a later real OOM of the command itself is still reported.
    let out = session
        .exec(
            ExecRequest::new(["python3", "-c", "b=[bytearray(1<<20) for _ in range(1024)]"]),
            EXEC_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(out.termination, Termination::ResourceLimit);
    session.stop().await.unwrap();
}

// ===================================================== start failures

/// Spec "Sandbox 失敗": when the container engine cannot be reached, start
/// and health_check report the execution environment as unavailable,
/// promptly.
#[tokio::test]
async fn unreachable_engine_is_unavailable() {
    if common::skip_without_docker() {
        return;
    }
    let data_dir = tempfile::tempdir().unwrap();
    let docker =
        bollard::Docker::connect_with_http("http://127.0.0.1:9", 5, bollard::API_DEFAULT_VERSION)
            .unwrap();
    let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
    config.runtime = agents_sandbox::test_runtime();
    config.instance = "atr-unreachable".into();
    let sandbox = DockerToolSandbox::with_client(docker, config);
    let mut agent = agent_spec("atr-unreachable-a");
    agent.workspace_dir = data_dir.path().join("ws");

    for network in [NetworkMode::None, NetworkMode::Egress] {
        let res = tokio::time::timeout(PROMPT, sandbox.start(&agent, RunId::new(), network))
            .await
            .expect("start hung on an unreachable engine");
        assert!(
            matches!(res, Err(SandboxError::Unavailable(_))),
            "{network:?}: {:?}",
            res.err()
        );
    }
    let res = tokio::time::timeout(PROMPT, sandbox.health_check())
        .await
        .expect("health_check hung");
    assert!(matches!(res, Err(SandboxError::Unavailable(_))), "{res:?}");
}

/// A workspace path that cannot be a directory is a start failure reported
/// as unavailable, and no container is left behind.
#[tokio::test]
async fn unusable_workspace_is_unavailable() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("a");
    let blocker = h.data_dir.path().join("blocker");
    std::fs::write(&blocker, b"not a dir").unwrap();
    a.workspace_dir = blocker.join("workspace");
    let run = RunId::new();
    let res = h.sandbox.start(&a, run, NetworkMode::None).await;
    assert!(
        matches!(res, Err(SandboxError::Unavailable(_))),
        "{:?}",
        res.err()
    );
    assert!(containers_of_run(run).is_empty());
}

// ============================================================ secrets

/// Errors returned by exec never echo the request's environment values
/// (which may carry per-call data the platform considers sensitive).
#[tokio::test]
async fn exec_errors_do_not_echo_env_values() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a).await;
    for id in containers_of_run(run) {
        let _ = Command::new("docker").args(["rm", "-f", &id]).output();
    }
    let secret = "sk-ant-api03-R2SECRETVALUE";
    let mut req = ExecRequest::shell("true");
    req.env = vec![("SOME_TOKEN".into(), secret.into())];
    let err = session.exec(req, EXEC_TIMEOUT).await.unwrap_err();
    let msg = format!("{err} {err:?}");
    assert!(!msg.contains(secret), "{msg}");
    let _ = session.stop().await;
}

/// stop after the container was removed externally succeeds (nothing left
/// to remove) and does not hang.
#[tokio::test]
async fn stop_after_external_removal_is_ok() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a).await;
    for id in containers_of_run(run) {
        let _ = Command::new("docker").args(["rm", "-f", &id]).output();
    }
    tokio::time::timeout(PROMPT, session.stop())
        .await
        .expect("stop hung")
        .unwrap();
}

/// Dropping a session that has a running exec (caller abandons both)
/// removes the container in the background.
#[tokio::test]
async fn dropping_session_with_running_exec_removes_container() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a).await;
    let session: Arc<dyn SandboxSession> = Arc::from(session);
    let s = session.clone();
    let task = tokio::spawn(async move {
        let _ = s.exec(ExecRequest::shell("sleep 279"), EXEC_TIMEOUT).await;
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    task.abort();
    let _ = task.await;
    drop(session);
    assert!(
        wait_until(PROMPT, || async { containers_of_run(run).is_empty() })
            .await
            .is_ok(),
        "container of a dropped session was not removed"
    );
}

// ============================================================== docs (5.5)

/// docs/sandbox.md documents the tool sandbox: one container per run, exec
/// per tool call, no network by default, egress option, no credentials, and
/// the image build command (which refers to an existing directory).
#[test]
fn docs_describe_the_tool_sandbox() {
    if common::skip_without_docker() {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let doc = std::fs::read_to_string(root.join("docs/sandbox.md")).unwrap();
    for needle in [
        "## Tool sandbox",
        "sleep infinity",
        "exec",
        "network_mode none",
        "egress",
        "agents-net",
        "憑證",
        "docker build -t agents-tools:dev images/tools",
        "scripts/test-linux.sh",
    ] {
        assert!(doc.contains(needle), "docs/sandbox.md lacks {needle:?}");
    }
    assert!(root.join("images/tools/Dockerfile").is_file());
    assert!(root.join("images/tools/README.md").is_file());
    assert!(root.join("scripts/test-linux.sh").is_file());
    // Tests named in the docs exist.
    for cap in doc.split("--test ").skip(1) {
        let name: String = cap
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let crate_tests = root.join("crates/sandbox/tests").join(format!("{name}.rs"));
        let other = std::fs::read_dir(root.join("crates"))
            .unwrap()
            .flatten()
            .any(|d| d.path().join("tests").join(format!("{name}.rs")).is_file());
        assert!(
            crate_tests.is_file() || other,
            "docs name missing test {name}"
        );
    }
    let readme = std::fs::read_to_string(root.join("images/tools/README.md")).unwrap();
    assert!(readme.contains("agents-tools:dev"));
}

/// The tool image: pinned base, required tools, uid 1000, no agent CLIs.
#[test]
fn tool_image_dockerfile_contract() {
    if common::skip_without_docker() {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let df = std::fs::read_to_string(root.join("images/tools/Dockerfile")).unwrap();
    let from = df
        .lines()
        .find(|l| l.trim_start().starts_with("FROM "))
        .unwrap();
    assert!(from.contains("bookworm") && from.contains("slim"), "{from}");
    assert!(!from.contains(":latest") && from.contains(':'), "{from}");
    for tool in [
        "bash",
        "coreutils",
        "git",
        "curl",
        "ca-certificates",
        "python3",
    ] {
        assert!(df.contains(tool), "Dockerfile lacks {tool}");
    }
    assert!(df.contains("1000"));
    let lower = df.to_lowercase();
    for bad in ["claude", "codex", "npm install", "api_key", "aws_secret"] {
        let in_code = lower
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .any(|l| l.contains(bad));
        assert!(!in_code, "Dockerfile mentions {bad}");
    }
}
