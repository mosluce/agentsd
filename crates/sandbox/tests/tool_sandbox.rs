//! Integration tests of the tool sandbox (agent-tool-loop tasks 5.1-5.4) on a
//! real Docker engine, with the tool image `agents-tools:dev` (built from
//! `images/tools` when missing).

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
use bollard::Docker;
use common::{containers_of_run, docker, image_present, text, wait_until};

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(60);

fn build_tool_image() {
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
        build_tool_image();
        let prefix = format!("tool{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(image, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-tool-{prefix}");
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

async fn engine_os() -> String {
    docker()
        .info()
        .await
        .ok()
        .and_then(|i| i.operating_system)
        .unwrap_or_default()
}

fn host_has_internet() -> bool {
    use std::net::{SocketAddr, TcpStream};
    let addr: SocketAddr = "1.1.1.1:443".parse().unwrap();
    TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok()
}

// ---------------------------------------------------------------- 5.1

/// Several execs share one container (files written by one are seen by the
/// next); stop removes the container.
#[tokio::test]
async fn execs_share_one_container_and_stop_removes_it() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a, NetworkMode::None).await;
    assert_eq!(containers_of_run(run).len(), 1);

    ok(&sh(
        &*session,
        "echo tmp-data > /tmp/x && echo ws-data > note.txt",
    )
    .await);
    let out = ok(&sh(&*session, "cat /tmp/x /workspace/note.txt; pwd").await);
    assert_eq!(out, "tmp-data\nws-data\n/workspace\n");
    assert_eq!(containers_of_run(run).len(), 1, "one container per run");

    session.stop().await.unwrap();
    assert!(containers_of_run(run).is_empty(), "container not removed");
}

/// Dropping a session without stop still removes its container.
#[tokio::test]
async fn dropped_session_is_removed() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a, NetworkMode::None).await;
    drop(session);
    wait_until(Duration::from_secs(20), || async {
        containers_of_run(run).is_empty()
    })
    .await
    .expect("container of a dropped session was not removed");
}

/// `remove_run` finds the run's container by its run-id label (container
/// names carry a random suffix) and leaves other runs alone.
#[tokio::test]
async fn remove_run_selects_the_container_by_run_label() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a, NetworkMode::None).await;
    let (other, other_session) = h.start(&a, NetworkMode::None).await;
    // Leaked: nothing removes it on drop.
    std::mem::forget(session);
    assert_eq!(containers_of_run(run).len(), 1);
    h.sandbox.remove_run(&a, run).await.unwrap();
    assert!(containers_of_run(run).is_empty());
    assert_eq!(containers_of_run(other).len(), 1);
    // Nothing left: still fine.
    h.sandbox.remove_run(&a, run).await.unwrap();
    other_session.stop().await.unwrap();
}

/// Containers left behind (e.g. by a crash) are removed by orphan cleanup.
#[tokio::test]
async fn orphan_cleanup_removes_tool_containers() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a, NetworkMode::None).await;
    std::mem::forget(session); // simulate a crash: no stop, no drop
    assert_eq!(containers_of_run(run).len(), 1);
    assert!(h.sandbox.cleanup_orphans().await.unwrap() >= 1);
    assert!(containers_of_run(run).is_empty());
}

#[tokio::test]
async fn stdin_env_workdir_and_exit_codes() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;

    let mut req = ExecRequest::new(["cat"]);
    req.stdin = Some(b"from stdin".to_vec());
    assert_eq!(
        ok(&session.exec(req, EXEC_TIMEOUT).await.unwrap()),
        "from stdin"
    );

    let mut req = ExecRequest::shell("echo $GREETING; pwd");
    req.env = vec![("GREETING".into(), "hello".into())];
    req.workdir = Some("/tmp".into());
    assert_eq!(
        ok(&session.exec(req, EXEC_TIMEOUT).await.unwrap()),
        "hello\n/tmp\n"
    );

    // The variable was for that exec only.
    assert_eq!(ok(&sh(&*session, "echo \"[$GREETING]\"").await), "[]\n");

    let out = sh(&*session, "echo out; echo err >&2; exit 3").await;
    assert_eq!(out.termination, Termination::Exited);
    assert_eq!(out.exit_code, Some(3));
    assert_eq!(text(&out.stdout), "out\n");
    assert_eq!(text(&out.stderr), "err\n");
    assert!(!out.truncated);
    session.stop().await.unwrap();
}

/// The workspace persists across runs of one agent; another agent sees
/// neither it nor anything from the host.
#[tokio::test]
async fn workspace_persists_across_runs_and_is_private() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let b = h.agent("b");

    let (_r1, s1) = h.start(&a, NetworkMode::None).await;
    ok(&sh(&*s1, "echo kept > kept.txt; echo gone > /tmp/gone.txt").await);
    s1.stop().await.unwrap();
    assert!(a.workspace_dir.join("kept.txt").exists());

    let (_r2, s2) = h.start(&a, NetworkMode::None).await;
    let out = ok(&sh(&*s2, "cat kept.txt; ls /tmp").await);
    assert_eq!(out, "kept\n", "workspace kept, /tmp fresh");
    s2.stop().await.unwrap();

    let (_r3, s3) = h.start(&b, NetworkMode::None).await;
    let out = ok(&sh(
        &*s3,
        "ls -A /workspace; echo ---; cat /workspace/kept.txt 2>&1 || true",
    )
    .await);
    assert!(out.starts_with("---\n"), "b sees a's workspace: {out}");
    let data_dir = h.data_dir.path().display().to_string();
    let out = ok(&sh(&*s3, &format!("ls {data_dir} 2>&1 || echo absent")).await);
    assert!(out.contains("absent"), "{out}");
    let mounts = ok(&sh(&*s3, "cat /proc/self/mountinfo").await);
    assert!(!mounts.contains(a.id.as_str()), "{mounts}");
    assert!(!mounts.contains("docker.sock"), "{mounts}");
    s3.stop().await.unwrap();
}

// ---------------------------------------------------------------- 5.2

/// With the default network mode the container has only a loopback
/// interface and can neither resolve nor connect outward.
#[tokio::test]
async fn network_none_cannot_reach_outside() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (run, session) = h.start(&a, NetworkMode::None).await;
    // Only the loopback interface. Read from /proc/net/dev rather than
    // /sys/class/net, which gVisor does not provide; both list the
    // interfaces of the container's network namespace (runc) or of the
    // sandbox's own network stack (gVisor).
    let ifaces = ok(&sh(
        &*session,
        "awk -F: 'NR > 2 { gsub(/ /, \"\", $1); print $1 }' /proc/net/dev",
    )
    .await);
    assert_eq!(ifaces.split_whitespace().collect::<Vec<_>>(), ["lo"]);

    let out = sh(
        &*session,
        "getent hosts example.com || echo no-dns; \
         curl -sS -m 5 -o /dev/null https://example.com || echo no-https; \
         curl -sS -m 5 -o /dev/null http://1.1.1.1 || echo no-ip",
    )
    .await;
    let stdout = text(&out.stdout);
    for marker in ["no-dns", "no-https", "no-ip"] {
        assert!(stdout.contains(marker), "{marker} missing: {stdout}");
    }
    let inspect = docker()
        .inspect_container(&containers_of_run(run)[0], None)
        .await
        .unwrap();
    assert_eq!(
        inspect.host_config.and_then(|c| c.network_mode).as_deref(),
        Some("none")
    );
    session.stop().await.unwrap();
}

/// `network = "egress"` reaches the internet.
#[tokio::test]
async fn egress_can_reach_outside() {
    if common::skip_without_docker() {
        return;
    }
    if !host_has_internet() {
        eprintln!("SKIPPED: the host has no internet access");
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::Egress).await;
    // Name resolution on its own (under gVisor through the platform's
    // resolver file, see `egress_dns_uses_the_platform_resolver_file`).
    let out = sh(&*session, "getent hosts example.com").await;
    assert!(ok(&out).contains("example.com"), "{out:?}");
    let out = sh(
        &*session,
        "curl -sS -m 15 -o /dev/null -w '%{http_code}' https://example.com",
    )
    .await;
    let code = ok(&out);
    assert!(code.starts_with('2') || code.starts_with('3'), "{code}");
    session.stop().await.unwrap();
}

/// Egress DNS under gVisor (or with `[sandbox] dns`) goes through the
/// platform's read-only resolver file; under runc without configured
/// servers Docker's embedded resolver is kept. The agent cannot change it.
#[tokio::test]
async fn egress_dns_uses_the_platform_resolver_file() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::Egress).await;
    let conf = ok(&sh(&*session, "cat /etc/resolv.conf").await);
    if agents_sandbox::test_runtime() == "runsc" {
        assert!(conf.contains("Written by agents-hosting"), "{conf}");
        assert!(!conf.contains("127.0.0.11"), "{conf}");
        assert!(conf.contains("nameserver "), "{conf}");
    } else {
        assert!(conf.contains("127.0.0.11"), "{conf}");
    }
    let out = sh(&*session, "echo nameserver 6.6.6.6 > /etc/resolv.conf").await;
    assert_ne!(out.exit_code, Some(0), "resolv.conf is writable");
    session.stop().await.unwrap();

    // Configured servers apply under any runtime.
    let mut config = h.sandbox.config().clone();
    config.dns = vec!["192.0.2.53".parse().unwrap()];
    config.data_dir = h.data_dir.path().join("dns-configured");
    // Egress tests of other features run without the host firewall
    // (tests/egress_firewall.rs covers the egress probe itself).
    let sandbox = DockerToolSandbox::connect(config)
        .unwrap()
        .with_egress_probe(Arc::new(AssumeEgressIsolated));
    let session = sandbox
        .start(&a, RunId::new(), NetworkMode::Egress)
        .await
        .unwrap();
    let conf = ok(&sh(&*session, "cat /etc/resolv.conf").await);
    assert!(conf.contains("nameserver 192.0.2.53"), "{conf}");
    session.stop().await.unwrap();
}

/// Two egress agents share the bridge network but cannot reach each other
/// (enable_icc=false). OrbStack ignores that setting; run on native Linux
/// (scripts/test-linux.sh).
#[tokio::test]
async fn egress_agents_cannot_reach_each_other() {
    if common::skip_without_docker() {
        return;
    }
    let os = engine_os().await;
    if os.contains("OrbStack") {
        eprintln!("SKIPPED: {os} does not enforce inter-container network isolation");
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let b = h.agent("b");
    let (run_b, sb) = h.start(&b, NetworkMode::Egress).await;
    let (_run_a, sa) = h.start(&a, NetworkMode::Egress).await;

    ok(&sh(
        &*sb,
        "mkdir -p /tmp/www && echo secret-b > /tmp/www/index.html && \
         (python3 -m http.server 8080 -d /tmp/www >/dev/null 2>&1 &)",
    )
    .await);
    // Positive control: the server is up inside b.
    let probe = "for i in $(seq 1 50); do curl -s -m 1 http://127.0.0.1:8080/ && exit 0; sleep 0.2; done; exit 1";
    assert_eq!(ok(&sh(&*sb, probe).await), "secret-b\n");

    let ip_b = docker()
        .inspect_container(&containers_of_run(run_b)[0], None)
        .await
        .unwrap()
        .network_settings
        .and_then(|n| n.networks)
        .and_then(|n| n.get(&h.sandbox.config().network).cloned())
        .and_then(|n| n.ip_address)
        .filter(|ip| !ip.is_empty())
        .expect("b has an IP on the platform network");
    let out = sh(
        &*sa,
        &format!("curl -s -m 3 http://{ip_b}:8080/ || echo blocked"),
    )
    .await;
    assert_eq!(
        text(&out.stdout).trim(),
        "blocked",
        "agent a reached agent b at {ip_b}"
    );
    sa.stop().await.unwrap();
    sb.stop().await.unwrap();
}

// ---------------------------------------------------------------- 5.3

/// A command exceeding its timeout is killed with its whole process tree,
/// reported as timed out, and the session stays usable.
#[tokio::test]
async fn exec_timeout_kills_the_process_tree() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let started = Instant::now();
    let out = session
        .exec(
            ExecRequest::shell("echo before; sleep 300 & sleep 301; echo never"),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(out.termination, Termination::TimedOut, "{out:?}");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(text(&out.stdout), "before\n");

    let left = ok(&sh(
        &*session,
        "for d in /proc/[0-9]*; do tr '\\0' ' ' < $d/cmdline 2>/dev/null; echo; done | grep -c '^sleep 30[01]' || true",
    )
    .await);
    assert_eq!(left.trim(), "0", "processes of the timed-out exec survived");
    assert_eq!(
        ok(&sh(&*session, "echo still-usable").await),
        "still-usable\n"
    );
    session.stop().await.unwrap();
}

/// Output beyond `max_output_bytes` (stdout and stderr combined) is
/// discarded and flagged; the command still runs to completion.
#[tokio::test]
async fn output_is_truncated_at_the_cap() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let mut req = ExecRequest::shell("head -c 200000 /dev/zero | tr '\\0' a; echo done >&2");
    req.max_output_bytes = 1000;
    let out = session.exec(req, EXEC_TIMEOUT).await.unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(out.termination, Termination::Exited);
    assert!(out.truncated);
    assert_eq!(out.stdout.len() + out.stderr.len(), 1000);
    assert!(out.stdout.iter().all(|&b| b == b'a'));

    let mut req = ExecRequest::shell("printf 12345");
    req.max_output_bytes = 5;
    let out = session.exec(req, EXEC_TIMEOUT).await.unwrap();
    assert_eq!(
        (out.stdout.as_slice(), out.truncated),
        (&b"12345"[..], false)
    );
    session.stop().await.unwrap();
}

/// A command OOM-killed by the agent's memory limit is reported as a
/// resource limit termination.
#[tokio::test]
async fn oom_in_exec_is_a_resource_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("a");
    a.resources.memory_mb = 32;
    // Docker sometimes drops the OOM report entirely (seen ~5-10% on Docker
    // 29 / cgroup v2). Retry only that engine-side miss, in a fresh session
    // (the engine's OOMKilled flag is per container).
    let mut out = None;
    for _ in 0..3 {
        let (_run, session) = h.start(&a, NetworkMode::None).await;
        let o = session
            .exec(
                ExecRequest::new(["dd", "if=/dev/zero", "of=/dev/null", "bs=512M", "count=1"]),
                EXEC_TIMEOUT,
            )
            .await
            .unwrap();
        session.stop().await.unwrap();
        let engine_missed = o.termination == Termination::Exited && o.exit_code == Some(137);
        out = Some(o);
        if !engine_missed {
            break;
        }
    }
    let out = out.unwrap();
    assert_eq!(out.termination, Termination::ResourceLimit, "{out:?}");
}

/// Hitting the memory limit affects only that run: another run's sandbox
/// keeps working, and the run that hit it can go on with its workspace
/// intact. (Under gVisor the whole sandbox ends and is started again for
/// the next command; under runc only the process dies.)
#[tokio::test]
async fn memory_limit_hit_affects_only_its_own_run() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("a");
    a.resources.memory_mb = 48;
    let b = h.agent("b");
    let (_run_a, sa) = h.start(&a, NetworkMode::None).await;
    let (_run_b, sb) = h.start(&b, NetworkMode::None).await;
    ok(&sh(&*sa, "echo kept > /workspace/keep && echo tmp > /tmp/t").await);
    ok(&sh(&*sb, "echo b > /tmp/b-state").await);

    let mut out = None;
    // Same engine-side retry as `oom_in_exec_is_a_resource_limit` (runc
    // only: Docker occasionally drops the OOM report).
    for _ in 0..3 {
        let o = sa
            .exec(
                ExecRequest::new(["python3", "-c", "b=[bytearray(1<<20) for _ in range(1024)]"]),
                EXEC_TIMEOUT,
            )
            .await
            .unwrap();
        let engine_missed = o.termination == Termination::Exited && o.exit_code == Some(137);
        out = Some(o);
        if !engine_missed {
            break;
        }
    }
    let out = out.unwrap();
    assert_eq!(out.termination, Termination::ResourceLimit, "{out:?}");
    // No runtime noise leaks into the result.
    assert!(!text(&out.stderr).contains("urpc"), "{out:?}");

    // The other run is untouched, including its /tmp.
    assert_eq!(ok(&sh(&*sb, "cat /tmp/b-state").await), "b\n");
    // The run that hit the limit can continue with its workspace.
    let next = sh(&*sa, "cat /workspace/keep").await;
    assert_eq!(ok(&next), "kept\n");
    // The OOM was already reported on the exec it happened in: the next
    // command carries no extra note.
    assert!(
        !text(&next.stderr).contains("[sandbox]"),
        "{}",
        text(&next.stderr)
    );
    sa.stop().await.unwrap();
    sb.stop().await.unwrap();
}

/// A background process that makes the sandbox hit its memory limit after
/// its exec returned: the next command still runs. Under gVisor the sandbox
/// ended in between and was started again, which the next command's
/// stderr explains; under runc only the background process died.
#[tokio::test]
async fn memory_limit_hit_between_execs_is_explained() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("a");
    a.resources.memory_mb = 48;
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    ok(&sh(
        &*session,
        "(sleep 1; python3 -c 'b=[bytearray(1<<20) for _ in range(1024)]') >/dev/null 2>&1 &",
    )
    .await);
    tokio::time::sleep(Duration::from_secs(5)).await;
    let out = sh(&*session, "echo next").await;
    assert_eq!(
        (out.termination, out.exit_code, text(&out.stdout)),
        (Termination::Exited, Some(0), "next\n".to_owned()),
        "{out:?}"
    );
    let stderr = text(&out.stderr);
    if agents_sandbox::test_runtime() == "runsc" {
        assert!(
            stderr.contains(agents_sandbox::SANDBOX_ENDED_NOTE),
            "{stderr}"
        );
    } else {
        assert_eq!(stderr, "");
    }
    session.stop().await.unwrap();
}

/// The pids limit is enforced (also under gVisor): a command cannot keep
/// more processes than the limit, and the session stays usable.
#[tokio::test]
async fn pids_limit_is_enforced() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("a");
    a.resources.pids = 32;
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    // Start processes until fork fails; they all stay alive meanwhile.
    let out = sh(
        &*session,
        "python3 -c '\nimport subprocess\nps, err = [], None\nfor i in range(80):\n    \
         try:\n        ps.append(subprocess.Popen([\"sleep\", \"30\"]))\n    \
         except OSError as e:\n        err = e.errno\n        break\n\
         print(len(ps), err)\nfor p in ps:\n    p.kill()\n'",
    )
    .await;
    let stdout = ok(&out);
    let mut it = stdout.split_whitespace();
    let n: usize = it.next().unwrap().parse().unwrap();
    // EAGAIN: fork failed like on a host at its process limit; the sandbox
    // itself is fine.
    assert_eq!(it.next(), Some("11"), "{stdout}");
    assert!(n > 0 && n < 32, "{n} processes started with pids=32");
    assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    session.stop().await.unwrap();
}

/// CPU time (µs) the container's host cgroup has used, when the engine runs
/// on this host (native Linux; not with a VM-based engine such as OrbStack).
fn host_cgroup_cpu_usec(container_id: &str) -> Option<u64> {
    let candidates = [
        format!("/sys/fs/cgroup/system.slice/docker-{container_id}.scope/cpu.stat"),
        format!("/sys/fs/cgroup/docker/{container_id}/cpu.stat"),
    ];
    candidates.iter().find_map(|p| {
        std::fs::read_to_string(p)
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse().ok())
    })
}

/// The cpus limit is enforced (also under gVisor): a busy loop in a
/// sandbox limited to 0.25 CPUs cannot make the container use more than
/// that, measured on the container's host cgroup (which under gVisor also
/// covers the sandbox's own runtime). Iteration counts inside the sandbox
/// are not a usable measure under gVisor, so they are only the fallback
/// for engines whose cgroups are not visible here (runc on a VM engine).
#[tokio::test]
async fn cpu_limit_is_enforced() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let busy =
        "python3 -c '\nimport time\nt=time.time()\nn=0\nwhile time.time()-t<3: n+=1\nprint(n)'";
    let mut a = h.agent("cpu25");
    a.resources.cpus = 0.25;
    let (run, session) = h.start(&a, NetworkMode::None).await;
    let id = docker()
        .inspect_container(&containers_of_run(run)[0], None)
        .await
        .unwrap()
        .id
        .unwrap();
    if let Some(before) = host_cgroup_cpu_usec(&id) {
        let started = Instant::now();
        ok(&sh(&*session, busy).await);
        let wall = started.elapsed().as_micros() as f64;
        let used = (host_cgroup_cpu_usec(&id).unwrap() - before) as f64;
        session.stop().await.unwrap();
        assert!(used > 0.0);
        // CFS enforces the quota per 100 ms period; allow some slack.
        assert!(
            used <= wall * 0.25 * 1.3 + 100_000.0,
            "used {used} µs of CPU in {wall} µs with cpus=0.25"
        );
        return;
    }
    assert_ne!(
        agents_sandbox::test_runtime(),
        "runsc",
        "gVisor runs need the host cgroup to measure CPU use"
    );
    let slow: f64 = ok(&sh(&*session, busy).await).trim().parse().unwrap();
    session.stop().await.unwrap();
    let mut a = h.agent("cpu200");
    a.resources.cpus = 2.0;
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let fast: f64 = ok(&sh(&*session, busy).await).trim().parse().unwrap();
    session.stop().await.unwrap();
    assert!(
        fast > slow * 2.0,
        "0.25 CPUs: {slow} iterations, 2 CPUs: {fast}"
    );
}

#[tokio::test]
async fn shutdown_cancels_running_execs() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let session: Arc<dyn SandboxSession> = Arc::from(session);
    let s = session.clone();
    let running =
        tokio::spawn(async move { s.exec(ExecRequest::shell("sleep 300"), EXEC_TIMEOUT).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    h.sandbox.shutdown();
    let out = tokio::time::timeout(Duration::from_secs(20), running)
        .await
        .expect("exec not cancelled")
        .unwrap()
        .unwrap();
    assert_eq!(out.termination, Termination::Cancelled);
    assert!(matches!(
        h.sandbox
            .start(&a, RunId::new(), NetworkMode::None)
            .await
            .err(),
        Some(SandboxError::Unavailable(_))
    ));
}

/// Failing to start (missing image, unreachable engine) is reported as the
/// execution environment being unavailable.
#[tokio::test]
async fn start_failures_are_unavailable() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::with_image("agents-tools:does-not-exist");
    let a = h.agent("a");
    let err = h
        .sandbox
        .start(&a, RunId::new(), NetworkMode::None)
        .await
        .err();
    assert!(matches!(err, Some(SandboxError::Unavailable(_))), "{err:?}");
    let err = h.sandbox.health_check().await.err();
    assert!(
        matches!(&err, Some(SandboxError::Unavailable(m)) if m.contains("images/tools")),
        "{err:?}"
    );

    // Nothing listens on port 1.
    let unreachable =
        Docker::connect_with_http("http://127.0.0.1:1", 5, bollard::API_DEFAULT_VERSION).unwrap();
    let sandbox = DockerToolSandbox::with_client(
        unreachable,
        SandboxConfig::new(TOOL_IMAGE, h.data_dir.path()),
    );
    let err = sandbox
        .start(&a, RunId::new(), NetworkMode::None)
        .await
        .err();
    assert!(matches!(err, Some(SandboxError::Unavailable(_))), "{err:?}");
    assert!(matches!(
        sandbox.health_check().await,
        Err(SandboxError::Unavailable(_))
    ));
}

// ---------------------------------------------------------------- 5.4

/// The tool image has the expected tools, no agent CLI, runs as the
/// platform's uid:gid on a read-only root filesystem.
#[tokio::test]
async fn tool_image_contents() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    assert!(h.sandbox.health_check().await.is_ok());
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let out = ok(&sh(
        &*session,
        "id -u; id -g; echo $HOME; \
         for t in bash cat ls git curl python3; do command -v $t >/dev/null || echo missing-$t; done; \
         for t in claude codex node npm; do command -v $t >/dev/null && echo found-$t; done; \
         touch /etc/x 2>/dev/null && echo rootfs-writable; \
         touch $HOME/x && echo home-ok",
    )
    .await);
    let user = h.sandbox.container_user().await.unwrap().identity;
    assert_eq!(out, format!("{}\n{}\n/tmp\nhome-ok\n", user.uid, user.gid));

    let image = docker().inspect_image(TOOL_IMAGE).await.unwrap();
    let cfg = image.config.unwrap();
    assert_eq!(cfg.user.as_deref(), Some("agent"));
    assert_eq!(cfg.working_dir.as_deref(), Some("/workspace"));
    session.stop().await.unwrap();
}

#[test]
fn tool_image_is_pinned_and_has_no_cli() {
    if common::skip_without_docker() {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
    let dockerfile = std::fs::read_to_string(root.join("Dockerfile")).unwrap();
    let from = dockerfile
        .lines()
        .find_map(|l| l.strip_prefix("FROM "))
        .unwrap();
    assert!(
        from.starts_with("debian:bookworm-") && from.ends_with("-slim"),
        "{from}"
    );
    for forbidden in ["claude", "codex", "npm"] {
        assert!(
            !dockerfile
                .lines()
                .filter(|l| !l.trim_start().starts_with('#'))
                .any(|l| l.contains(forbidden)),
            "{forbidden} in Dockerfile"
        );
    }
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    assert!(
        readme.contains(from),
        "README must name the base image {from}"
    );
}

// ---------------------------------------------------------------- secrets

const CHILD_ENV: &str = "AGENTS_TOOL_SANDBOX_SECRET_CHILD";
const FAKE_KEY: &str = "sk-ant-fake-0123456789-tool-sandbox-test";
const FAKE_AWS: &str = "fake-aws-secret-9876543210-tool-sandbox";

/// Secrets in the platform process environment never reach the container:
/// not in any process environment, not in any file. The check runs in a
/// child test process started with fake secrets in its environment (the
/// test itself cannot modify its own environment without `unsafe`).
#[test]
fn platform_env_secrets_are_not_visible_in_the_container() {
    if common::skip_without_docker() {
        return;
    }
    if std::env::var_os(CHILD_ENV).is_some() {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args([
            "secrets_child",
            "--exact",
            "--include-ignored",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("ANTHROPIC_API_KEY", FAKE_KEY)
        .env("AWS_SECRET_ACCESS_KEY", FAKE_AWS)
        .output()
        .unwrap();
    let stdout = text(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "child failed:\n{stdout}\n{}",
        text(&out.stderr)
    );
}

#[tokio::test]
#[ignore = "run by platform_env_secrets_are_not_visible_in_the_container"]
async fn secrets_child() {
    if common::skip_without_docker() {
        return;
    }
    assert_eq!(std::env::var("ANTHROPIC_API_KEY").as_deref(), Ok(FAKE_KEY));
    let h = Harness::new();
    let a = h.agent("a");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    for secret in [FAKE_KEY, FAKE_AWS] {
        let out = sh(
            &*session,
            &format!(
                "env | grep -c -F '{secret}'; \
                 cat /proc/[0-9]*/environ 2>/dev/null | tr '\\0' '\\n' | grep -c -F '{secret}'; \
                 grep -r -l -F -s '{secret}' / --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev | head -5; \
                 echo end"
            ),
        )
        .await;
        assert_eq!(
            text(&out.stdout),
            "0\n0\nend\n",
            "secret visible in the container"
        );
    }
    let env = ok(&sh(&*session, "env").await);
    assert!(!env.contains("ANTHROPIC") && !env.contains("AWS_"), "{env}");
    session.stop().await.unwrap();
}
