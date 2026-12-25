//! Black-box acceptance tests of the tool sandbox (agent-tool-loop tasks
//! 5.1-5.4) against a real Docker engine and the tool image
//! `agents-tools:dev` (built from `images/tools` when missing).
//!
//! Focus: edge cases of the exec contract, isolation, hardening and secret
//! handling. Written against the public API and the documented behaviour
//! only (docs/sandbox.md "Tool sandbox", core::sandbox docs).

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxError, SandboxSession, Termination, ToolExecOutput,
    ToolSandbox, WORKSPACE_MOUNT,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{
    AssumeEgressIsolated, DockerToolSandbox, LABEL_AGENT, LABEL_INSTANCE, LABEL_MANAGED, LABEL_RUN,
    SandboxConfig,
};
use common::{containers_of_run, docker, image_present, text, wait_until};

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(60);
/// Generous upper bound for "returns promptly" (engine round trips on a
/// loaded CI machine included).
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
        Self::with_image(TOOL_IMAGE)
    }

    fn with_image(image: &str) -> Self {
        ensure_tool_image();
        let prefix = format!("atl{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(image, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-atl-{prefix}");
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

    async fn start(
        &self,
        agent: &AgentSpec,
        network: NetworkMode,
    ) -> (RunId, Box<dyn SandboxSession>) {
        let run = RunId::new();
        let session = self.sandbox.start(agent, run, network).await.unwrap();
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

async fn is_orbstack() -> Option<String> {
    let os = docker()
        .info()
        .await
        .ok()
        .and_then(|i| i.operating_system)
        .unwrap_or_default();
    os.contains("OrbStack").then_some(os)
}

async fn inspect_run(run: RunId) -> bollard::models::ContainerInspectResponse {
    let ids = containers_of_run(run);
    assert_eq!(ids.len(), 1, "expected exactly one container for the run");
    docker().inspect_container(&ids[0], None).await.unwrap()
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

// ======================================================= lifecycle / 5.1

/// The created container carries the documented hardening, the agent's
/// resource limits, the run labels, no network and only the workspace bind
/// mount plus a tmpfs /tmp (no home volume, no platform files).
#[tokio::test]
async fn container_is_hardened_and_labelled() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("a");
    a.resources.cpus = 0.5;
    a.resources.memory_mb = 256;
    a.resources.pids = 64;
    let (run, session) = h.start(&a, NetworkMode::None).await;
    let c = inspect_run(run).await;

    let cfg = c.config.clone().unwrap();
    // gvisor-sandbox D3: the platform's own uid:gid (never root).
    let user = h.sandbox.container_user().await.unwrap();
    assert_ne!(user.identity.uid, 0);
    assert_eq!(cfg.user.as_deref(), Some(&*user.user_spec()));
    let labels = cfg.labels.unwrap();
    assert_eq!(
        labels.get(LABEL_RUN).map(String::as_str),
        Some(&*run.to_string())
    );
    assert_eq!(
        labels.get(LABEL_AGENT).map(String::as_str),
        Some(a.id.as_str())
    );
    assert_eq!(labels.get(LABEL_INSTANCE), Some(&h.prefix));
    assert_eq!(labels.get(LABEL_MANAGED).map(String::as_str), Some("true"));

    let host = c.host_config.clone().unwrap();
    assert_eq!(host.readonly_rootfs, Some(true));
    assert_ne!(host.privileged, Some(true));
    assert!(
        host.cap_drop
            .unwrap_or_default()
            .iter()
            .any(|c| c.eq_ignore_ascii_case("ALL"))
    );
    assert!(host.cap_add.unwrap_or_default().is_empty());
    assert!(
        host.security_opt
            .unwrap_or_default()
            .iter()
            .any(|o| o.starts_with("no-new-privileges"))
    );
    assert_eq!(host.init, Some(true));
    assert_eq!(host.memory, Some(256 * 1024 * 1024));
    // The agent's pids limit: the container's pids cgroup under runc. Under
    // gVisor the host cgroup also counts the sandbox's own tasks (and
    // crashes the sandbox when exhausted), so the agent's limit is an
    // RLIMIT_NPROC inside the sandbox and the host cgroup is a larger
    // backstop (behaviour: tool_sandbox::pids_limit_is_enforced).
    if agents_sandbox::test_runtime() == "runsc" {
        let nproc = host
            .ulimits
            .clone()
            .unwrap_or_default()
            .into_iter()
            .find(|u| u.name.as_deref() == Some("nproc"))
            .expect("nproc ulimit under gVisor");
        assert_eq!((nproc.soft, nproc.hard), (Some(64), Some(64)));
        assert!(
            host.pids_limit.is_some_and(|p| p > 64),
            "{:?}",
            host.pids_limit
        );
    } else {
        assert_eq!(host.pids_limit, Some(64));
    }
    assert_eq!(host.nano_cpus, Some(500_000_000));
    assert_eq!(host.network_mode.as_deref(), Some("none"));
    assert!(host.binds.unwrap_or_default().is_empty());

    let mounts = c.mounts.unwrap_or_default();
    let mut targets: Vec<_> = mounts
        .iter()
        .filter_map(|m| m.destination.clone())
        .collect();
    targets.sort();
    assert_eq!(targets, ["/tmp", WORKSPACE_MOUNT], "{mounts:?}");
    for m in &mounts {
        assert_ne!(
            m.typ.as_deref(),
            Some("volume"),
            "no named volume (home) expected: {m:?}"
        );
    }

    // From inside: no capabilities, no new privileges.
    let status = ok(&sh(
        &*session,
        "grep -E '^(CapEff|CapPrm|NoNewPrivs)' /proc/self/status",
    )
    .await);
    assert!(status.contains("CapEff:\t0000000000000000"), "{status}");
    assert!(status.contains("CapPrm:\t0000000000000000"), "{status}");
    assert!(status.contains("NoNewPrivs:\t1"), "{status}");
    session.stop().await.unwrap();
}

/// An egress container is attached to the platform network only (not the
/// default bridge or any other network).
#[tokio::test]
async fn egress_container_is_only_on_the_platform_network() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a, NetworkMode::Egress).await;
    let c = inspect_run(run).await;
    let nets: Vec<String> = c
        .network_settings
        .and_then(|n| n.networks)
        .unwrap_or_default()
        .into_keys()
        .collect();
    assert_eq!(nets, [h.sandbox.config().network.clone()]);
    session.stop().await.unwrap();
}

/// A missing (nested) workspace directory is created on start, and files are
/// shared live between host and container in both directions.
#[tokio::test]
async fn workspace_is_created_and_shared_with_the_host() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    assert!(!a.workspace_dir.exists());
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    assert!(a.workspace_dir.is_dir(), "workspace not created");

    std::fs::write(a.workspace_dir.join("from-host.txt"), "host").unwrap();
    assert_eq!(ok(&sh(&*session, "cat from-host.txt").await), "host");
    ok(&sh(&*session, "mkdir -p sub/dir && printf c > sub/dir/f.txt").await);
    assert_eq!(
        std::fs::read_to_string(a.workspace_dir.join("sub/dir/f.txt")).unwrap(),
        "c"
    );
    session.stop().await.unwrap();
    // The host copy outlives the container.
    assert!(a.workspace_dir.join("sub/dir/f.txt").exists());
}

/// Two concurrent runs (even of the same agent) get separate containers;
/// stopping one does not affect the other.
#[tokio::test]
async fn concurrent_runs_get_separate_containers() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (r1, s1) = h.start(&a, NetworkMode::None).await;
    let (r2, s2) = h.start(&a, NetworkMode::None).await;
    let c1 = containers_of_run(r1);
    let c2 = containers_of_run(r2);
    assert_eq!((c1.len(), c2.len()), (1, 1));
    assert_ne!(c1, c2);

    ok(&sh(&*s1, "echo one > /tmp/only-in-1").await);
    let out = ok(&sh(
        &*s2,
        "test -e /tmp/only-in-1 && echo shared || echo private",
    )
    .await);
    assert_eq!(out, "private\n", "/tmp must be per run");

    s1.stop().await.unwrap();
    assert!(containers_of_run(r1).is_empty());
    assert_eq!(ok(&sh(&*s2, "echo alive").await), "alive\n");
    s2.stop().await.unwrap();
    assert!(containers_of_run(r2).is_empty());
}

/// If the container disappears under a session (engine restart, manual
/// removal), exec reports an error promptly instead of hanging, and stop does
/// not panic.
#[tokio::test]
async fn exec_after_container_vanished_is_an_error() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a, NetworkMode::None).await;
    for id in containers_of_run(run) {
        let _ = Command::new("docker").args(["rm", "-f", &id]).output();
    }
    let started = Instant::now();
    let res = tokio::time::timeout(
        PROMPT,
        session.exec(ExecRequest::shell("echo hi"), EXEC_TIMEOUT),
    )
    .await
    .expect("exec hung on a vanished container");
    assert!(started.elapsed() < PROMPT);
    assert!(
        res.is_err(),
        "exec on a removed container succeeded: {res:?}"
    );
    let _ = tokio::time::timeout(PROMPT, session.stop())
        .await
        .expect("stop hung on a vanished container");
}

/// Run-level timeout path: the caller abandons an exec that is still running
/// (its future is dropped) and stops the session; the container, and with it
/// the process, is removed.
#[tokio::test]
async fn stop_after_abandoning_a_running_exec_removes_the_container() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a, NetworkMode::None).await;
    let abandoned = tokio::time::timeout(
        Duration::from_secs(1),
        session.exec(ExecRequest::shell("sleep 300"), EXEC_TIMEOUT),
    )
    .await;
    assert!(abandoned.is_err(), "sleep 300 finished within 1s?");
    tokio::time::timeout(PROMPT, session.stop())
        .await
        .expect("stop hung")
        .unwrap();
    assert!(containers_of_run(run).is_empty(), "container not removed");
}

/// Orphan cleanup also removes a container whose exec is still running, and
/// that exec then returns (not hangs) and does not look successful.
#[tokio::test]
async fn orphan_cleanup_with_a_running_exec() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a, NetworkMode::None).await;
    let session: Arc<dyn SandboxSession> = Arc::from(session);
    let s = session.clone();
    let running =
        tokio::spawn(async move { s.exec(ExecRequest::shell("sleep 300"), EXEC_TIMEOUT).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let removed = h.sandbox.cleanup_orphans().await.unwrap();
    assert!(removed >= 1);
    assert!(containers_of_run(run).is_empty());
    let res = tokio::time::timeout(PROMPT, running)
        .await
        .expect("exec did not return after its container was removed")
        .unwrap();
    if let Ok(out) = res {
        assert_ne!(
            (out.termination, out.exit_code),
            (Termination::Exited, Some(0)),
            "a killed exec must not look successful"
        );
    }
}

// ============================================================ exec / 5.3

/// Binary (non UTF-8) output is passed through byte for byte, and stdout and
/// stderr are kept apart.
#[tokio::test]
async fn binary_output_and_separate_streams() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let out = sh(&*session, "printf '\\377\\000\\376'; printf '\\001err' >&2").await;
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(out.stdout, [0xff, 0x00, 0xfe]);
    assert_eq!(out.stderr, b"\x01err");
    assert!(!out.truncated);
    session.stop().await.unwrap();
}

/// Without stdin (`None`) or with empty stdin, a command reading stdin sees
/// EOF immediately instead of hanging until the timeout.
#[tokio::test]
async fn missing_or_empty_stdin_is_eof() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;

    let started = Instant::now();
    let out = session
        .exec(ExecRequest::new(["cat"]), Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(
        out.termination,
        Termination::Exited,
        "cat without stdin hung"
    );
    assert_eq!(out.exit_code, Some(0));
    assert!(out.stdout.is_empty());
    assert!(started.elapsed() < Duration::from_secs(10));

    let mut req = ExecRequest::new(["wc", "-c"]);
    req.stdin = Some(Vec::new());
    let out = session.exec(req, Duration::from_secs(15)).await.unwrap();
    assert_eq!(ok(&out).trim(), "0");
    session.stop().await.unwrap();
}

/// Large stdin is delivered completely; large stdin to a command that never
/// reads it does not hang or fail the exec.
#[tokio::test]
async fn large_stdin() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let data: Vec<u8> = (0..(2 * 1024 * 1024u32)).map(|i| (i % 251) as u8).collect();

    let mut req = ExecRequest::shell("wc -c; ");
    req.stdin = Some(data.clone());
    assert_eq!(
        ok(&session.exec(req, EXEC_TIMEOUT).await.unwrap()).trim(),
        "2097152"
    );

    // Round trip through a file in the workspace.
    let mut req = ExecRequest::shell("cat > blob.bin");
    req.stdin = Some(data.clone());
    ok(&session.exec(req, EXEC_TIMEOUT).await.unwrap());
    assert_eq!(
        std::fs::read(a.workspace_dir.join("blob.bin")).unwrap(),
        data
    );

    let mut req = ExecRequest::new(["true"]);
    req.stdin = Some(data);
    let res = tokio::time::timeout(PROMPT, session.exec(req, EXEC_TIMEOUT))
        .await
        .expect("exec hung when the command ignored its stdin");
    let out = res.unwrap();
    assert_eq!(
        (out.termination, out.exit_code),
        (Termination::Exited, Some(0))
    );
    session.stop().await.unwrap();
}

/// A command that does not exist, or a working directory that does not
/// exist, is reported (as an error or a non-zero exit) without hanging, and
/// the session stays usable.
#[tokio::test]
async fn bad_command_or_workdir_does_not_break_the_session() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;

    let res = tokio::time::timeout(
        PROMPT,
        session.exec(ExecRequest::new(["no-such-command-xyz"]), EXEC_TIMEOUT),
    )
    .await
    .expect("exec of a missing command hung");
    if let Ok(out) = &res {
        assert_eq!(out.termination, Termination::Exited);
        assert_ne!(out.exit_code, Some(0), "{out:?}");
    }

    let mut req = ExecRequest::shell("pwd");
    req.workdir = Some("/does/not/exist".into());
    let res = tokio::time::timeout(PROMPT, session.exec(req, EXEC_TIMEOUT))
        .await
        .expect("exec with a missing workdir hung");
    if let Ok(out) = &res {
        assert_ne!(
            (out.exit_code, text(&out.stdout).trim()),
            (Some(0), "/does/not/exist"),
            "{out:?}"
        );
    }

    assert_eq!(ok(&sh(&*session, "echo fine").await), "fine\n");
    session.stop().await.unwrap();
}

/// Signals the command sends itself are ordinary exits, not resource-limit
/// kills: `kill -9 $$` is exit 137 / Exited when there was no OOM.
#[tokio::test]
async fn self_kill_is_not_a_resource_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let out = sh(&*session, "kill -9 $$").await;
    assert_eq!(
        (out.termination, out.exit_code),
        (Termination::Exited, Some(137)),
        "{out:?}"
    );
    let out = sh(&*session, "kill -TERM $$").await;
    assert_eq!(
        (out.termination, out.exit_code),
        (Termination::Exited, Some(143)),
        "{out:?}"
    );
    session.stop().await.unwrap();
}

/// Two execs running at the same time in one session (parallel tool calls)
/// are independent: timing out one does not kill the other.
#[tokio::test]
async fn concurrent_execs_time_out_independently() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let session: Arc<dyn SandboxSession> = Arc::from(session);

    let s = session.clone();
    let long = tokio::spawn(async move {
        s.exec(
            ExecRequest::shell("sleep 6; echo survived"),
            Duration::from_secs(60),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let short = session
        .exec(ExecRequest::shell("sleep 120"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(short.termination, Termination::TimedOut);

    let long = long.await.unwrap().unwrap();
    assert_eq!(ok(&long), "survived\n", "the other exec was killed too");
}

/// A command that keeps writing output past the cap and past its timeout is
/// killed, reported as timed out, and its kept output is capped and flagged.
#[tokio::test]
async fn timeout_with_endless_output_is_capped() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let mut req = ExecRequest::new(["yes"]);
    req.max_output_bytes = 4096;
    let started = Instant::now();
    let out = session.exec(req, Duration::from_secs(2)).await.unwrap();
    assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    assert_eq!(out.termination, Termination::TimedOut);
    assert!(out.truncated);
    assert_eq!(out.stdout.len() + out.stderr.len(), 4096);
    assert_eq!(count_procs(&*session, "yes").await, 0, "`yes` survived");
    session.stop().await.unwrap();
}

/// A cap of zero keeps nothing; the flag is set only when there was output.
#[tokio::test]
async fn zero_output_cap() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let mut req = ExecRequest::shell("echo x");
    req.max_output_bytes = 0;
    let out = session.exec(req, EXEC_TIMEOUT).await.unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
    assert!(out.truncated);

    let mut req = ExecRequest::new(["true"]);
    req.max_output_bytes = 0;
    let out = session.exec(req, EXEC_TIMEOUT).await.unwrap();
    assert!(!out.truncated);
    session.stop().await.unwrap();
}

/// A timed-out command returns promptly even when it detaches from the
/// platform's bookkeeping by clearing its environment (`env -i`), and the
/// session stays usable.
#[tokio::test]
async fn timeout_returns_even_if_the_command_clears_its_env() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let started = Instant::now();
    let out = session
        .exec(
            ExecRequest::shell("exec env -i /bin/sleep 299"),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    assert_eq!(out.termination, Termination::TimedOut);
    assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    session.stop().await.unwrap();
}

/// Contract: "per-exec timeout kills the exec". A command that clears its
/// environment (common in scripts: `env -i`, sanitising wrappers) must not
/// keep running after its exec timed out.
#[tokio::test]
async fn timeout_kills_a_command_that_cleared_its_env() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let out = session
        .exec(
            ExecRequest::shell("exec env -i /bin/sleep 298"),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(out.termination, Termination::TimedOut);
    assert_eq!(
        count_procs(&*session, "/bin/sleep 298").await,
        0,
        "the timed-out exec is still running inside the container"
    );
    session.stop().await.unwrap();
}

/// After an OOM kill the session remains usable, and a later deliberate
/// `kill -9` is not misreported as a resource limit, even when the earlier
/// OOM victim was a child process (so its OOM was never "reported").
#[tokio::test]
async fn oom_then_self_kill_is_not_a_resource_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("a");
    a.resources.memory_mb = 32;
    let (run, session) = h.start(&a, NetworkMode::None).await;
    // The OOM victim is a child. Under runc only the child dies and the exec
    // itself exits 0. Under gVisor the memory limit applies to the whole
    // sandbox, which ends: the exec is then reported as a resource limit and
    // the session starts the container again for the next command. Either
    // way, the property checked below is the same: the session stays usable
    // and a later deliberate SIGKILL is not a resource limit.
    let out = session
        .exec(
            ExecRequest::shell(
                "dd if=/dev/zero of=/dev/null bs=512M count=1 2>/dev/null; echo after-oom",
            ),
            EXEC_TIMEOUT,
        )
        .await
        .unwrap();
    if agents_sandbox::test_runtime() == "runsc" {
        // gVisor: the whole sandbox ended with the OOM, which the engine
        // reported; nothing else to wait for.
        assert_eq!(out.termination, Termination::ResourceLimit, "{out:?}");
        assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
        let out = sh(&*session, "kill -9 $$").await;
        assert_eq!(
            (out.termination, out.exit_code),
            (Termination::Exited, Some(137)),
            "a deliberate SIGKILL was reported as a resource limit"
        );
        session.stop().await.unwrap();
        return;
    }
    assert_eq!(ok(&out), "after-oom\n");
    let oom = wait_until(Duration::from_secs(5), || async {
        inspect_run(run)
            .await
            .state
            .and_then(|s| s.oom_killed)
            .unwrap_or(false)
    })
    .await
    .is_ok();
    if !oom {
        eprintln!("SKIPPED: the engine did not report the OOM kill");
        session.stop().await.unwrap();
        return;
    }
    assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    let out = sh(&*session, "kill -9 $$").await;
    assert_eq!(
        (out.termination, out.exit_code),
        (Termination::Exited, Some(137)),
        "a deliberate SIGKILL was reported as a resource limit"
    );
    session.stop().await.unwrap();
}

// ========================================================= network / 5.2

/// Egress sandboxes cannot reach services the platform binds on the host's
/// loopback (the platform's internal services). OrbStack forwards
/// host.docker.internal to the host's loopback by design; verify on native
/// Linux.
#[tokio::test]
async fn egress_cannot_reach_host_loopback_services() {
    if common::skip_without_docker() {
        return;
    }
    if let Some(os) = is_orbstack().await {
        eprintln!("SKIPPED: {os} forwards container traffic to the host loopback");
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::Egress).await;
    let gw = ok(&sh(
        &*session,
        "awk '$2==\"00000000\" {print $3}' /proc/net/route | head -1",
    )
    .await);
    let gw = gw.trim();
    // /proc/net/route stores the gateway little-endian hex.
    let ip = if gw.len() == 8 {
        let b = u32::from_str_radix(gw, 16).unwrap().to_le_bytes();
        format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
    } else {
        "172.17.0.1".to_owned()
    };
    // Only the bridge gateway: on native Linux that is how a container
    // addresses the host. `host.docker.internal` is a desktop-engine name
    // (skipped above); some VMs (e.g. Lima) resolve it to the VM's host,
    // which forwards to the VM's loopback ports, an artefact of the dev VM
    // rather than of the platform.
    let script = format!(
        "for host in {ip} 127.0.0.1; do \
           curl -s -m 3 -o /dev/null http://$host:{port}/ && echo reached-$host; \
         done; echo end"
    );
    let out = sh(&*session, &script).await;
    assert_eq!(
        text(&out.stdout),
        "end\n",
        "reached a host loopback service"
    );
    let accepted = listener.accept().is_ok();
    assert!(!accepted, "the host listener got a connection");
    session.stop().await.unwrap();
}

/// Network none: no interface but loopback even after the container has run
/// for a while, and the loopback itself works (local servers in the sandbox
/// are fine).
#[tokio::test]
async fn network_none_keeps_loopback() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let out = ok(&sh(
        &*session,
        "python3 -c \"import socket; s=socket.socket(); s.bind(('127.0.0.1',0)); s.listen(); \
c=socket.create_connection(s.getsockname()); print('loopback-ok')\"",
    )
    .await);
    assert_eq!(out, "loopback-ok\n");
    let out = sh(
        &*session,
        "python3 -c \"import socket; socket.create_connection(('1.1.1.1',53),timeout=3)\" \
         2>/dev/null && echo connected || echo blocked",
    )
    .await;
    assert_eq!(text(&out.stdout), "blocked\n");
    session.stop().await.unwrap();
}

// ============================================================ image / 5.4

/// Tools the model relies on work under the sandbox constraints (read-only
/// rootfs, HOME on tmpfs, uid 1000): git with a global config, python3
/// writing to the workspace, curl with a CA bundle. No CLI or credentials in
/// the image.
#[tokio::test]
async fn tool_image_is_usable_and_clean() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    ok(&sh(
        &*session,
        "git config --global user.email a@example.invalid && \
         git config --global user.name tester && \
         git init -q repo && cd repo && echo hi > f && git add f && \
         git commit -q -m init && git log --oneline | wc -l",
    )
    .await);
    assert_eq!(
        ok(&sh(
            &*session,
            "python3 -c \"open('/workspace/py.txt','w').write('py')\" && cat py.txt"
        )
        .await),
        "py"
    );
    ok(&sh(&*session, "test -s /etc/ssl/certs/ca-certificates.crt").await);
    let out = ok(&sh(
        &*session,
        "for p in claude codex node npm aws gcloud; do command -v $p && echo found-$p; done; \
         ls -A /home/agent /root 2>/dev/null; \
         ls /var/run/docker.sock /run/docker.sock 2>/dev/null; \
         find / -xdev \\( -name '.claude*' -o -name '.codex' -o -name '.aws' -o -name 'credentials*' -o -name '*.pem' -path '*home*' \\) 2>/dev/null; \
         echo end",
    )
    .await);
    assert!(!out.contains("found-"), "{out}");
    assert!(!out.contains("docker.sock"), "{out}");
    assert!(
        !out.contains(".claude") && !out.contains(".codex") && !out.contains(".aws"),
        "{out}"
    );
    assert!(out.ends_with("end\n"));
    session.stop().await.unwrap();
}

/// health_check succeeds with the built tool image.
#[tokio::test]
async fn health_check_ok_with_tool_image() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    h.sandbox.health_check().await.unwrap();
}

// =============================================================== secrets

const CHILD_ENV: &str = "AGENTS_ACC_TOOL_SECRET_CHILD";
const SECRETS: [(&str, &str); 6] = [
    ("ANTHROPIC_API_KEY", "sk-ant-acc-SECRET-1111-aaaa"),
    ("ANTHROPIC_AUTH_TOKEN", "acc-bearer-SECRET-2222-bbbb"),
    ("AWS_ACCESS_KEY_ID", "AKIAACCSECRET3333CCCC"),
    ("AWS_SECRET_ACCESS_KEY", "acc-aws-SECRET-4444-dddd"),
    ("AWS_SESSION_TOKEN", "acc-aws-session-SECRET-5555-eeee"),
    ("AWS_BEARER_TOKEN_BEDROCK", "acc-bedrock-SECRET-6666-ffff"),
];

/// None of the credentials in the platform process environment reach the
/// tool sandbox (container config, exec environment, files), with either
/// network mode, and none appear in the sandbox's error messages. Runs in a
/// child test process so the secrets can be set without `unsafe`.
#[test]
fn acceptance_platform_secrets_never_reach_the_sandbox() {
    if common::skip_without_docker() {
        return;
    }
    if std::env::var_os(CHILD_ENV).is_some() {
        return;
    }
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "acceptance_secrets_child",
        "--exact",
        "--include-ignored",
        "--nocapture",
    ])
    .env(CHILD_ENV, "1");
    for (k, v) in SECRETS {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let stdout = text(&out.stdout);
    let stderr = text(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "child failed:\n{stdout}\n{stderr}"
    );
    for (_, v) in SECRETS {
        assert!(!stderr.contains(v), "secret in the child's logs/stderr");
    }
}

#[tokio::test]
#[ignore = "run by acceptance_platform_secrets_never_reach_the_sandbox"]
async fn acceptance_secrets_child() {
    if common::skip_without_docker() {
        return;
    }
    for (k, v) in SECRETS {
        assert_eq!(std::env::var(k).as_deref(), Ok(v));
    }
    let h = Harness::new();
    for network in [NetworkMode::None, NetworkMode::Egress] {
        let a = h.agent(if network == NetworkMode::None {
            "n"
        } else {
            "e"
        });
        let (run, session) = h.start(&a, network).await;

        let c = inspect_run(run).await;
        let dump = format!("{:?}", c);
        for (k, v) in SECRETS {
            assert!(!dump.contains(v), "{k} value in the container definition");
        }
        let env = ok(&sh(&*session, "env; cat /proc/1/environ | tr '\\0' '\\n'").await);
        for (k, v) in SECRETS {
            assert!(!env.contains(v), "{k} value in the container env");
            assert!(!env.contains(&format!("{k}=")), "{k} set in the container");
        }
        let script = SECRETS
            .iter()
            .map(|(_, v)| {
                format!(
                    "grep -r -l -F -s '{v}' / --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev | head -3;"
                )
            })
            .collect::<String>();
        let out = sh(&*session, &format!("{script} echo end")).await;
        assert_eq!(text(&out.stdout), "end\n", "secret found in a file");
        session.stop().await.unwrap();
    }

    // Errors must not echo the platform environment either.
    let bad = Harness::with_image("agents-tools:acc-missing");
    let a = bad.agent("x");
    let errs = [
        bad.sandbox
            .start(&a, RunId::new(), NetworkMode::None)
            .await
            .err()
            .map(|e| format!("{e} {e:?}")),
        bad.sandbox
            .health_check()
            .await
            .err()
            .map(|e| format!("{e} {e:?}")),
    ];
    for e in errs.iter().flatten() {
        for (k, v) in SECRETS {
            assert!(!e.contains(v), "{k} value in an error: {e}");
        }
    }
    assert!(matches!(
        bad.sandbox.health_check().await,
        Err(SandboxError::Unavailable(_))
    ));
}
