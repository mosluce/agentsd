//! gvisor-sandbox track R acceptance (independent tester, round 1):
//! resource limits hold under the configured runtime (task 2.3).
//!
//! Black-box: only the public sandbox API, the engine (`docker inspect`)
//! and, on native Linux, the container's host cgroup are used. Every test
//! must pass under runc and runsc (`AGENTS_TEST_RUNTIME`, see
//! `scripts/test-linux.sh`). Where the runtimes legitimately differ (gVisor
//! applies the memory limit to the whole sandbox, so hitting it ends the
//! container), the test states the property both must keep.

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
use agents_sandbox::{AssumeEgressIsolated, DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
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
        let prefix = format!("gv2r{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-gv2r-{prefix}");
        config.instance = prefix.clone();
        Self {
            // Egress tests of other features run without the host firewall
            // (tests/egress_firewall.rs covers the egress probe itself).
            sandbox: Arc::new(
                DockerToolSandbox::connect(config)
                    .unwrap()
                    .with_egress_probe(Arc::new(AssumeEgressIsolated)),
            ),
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

    async fn start(&self, agent: &AgentSpec, net: NetworkMode) -> (RunId, Box<dyn SandboxSession>) {
        let run = RunId::new();
        let session = self.sandbox.start(agent, run, net).await.unwrap();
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

fn is_runsc() -> bool {
    agents_sandbox::test_runtime().starts_with("runsc")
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

async fn inspect(name: &str) -> bollard::models::ContainerInspectResponse {
    docker().inspect_container(name, None).await.unwrap()
}

/// The container's host cgroup v2 directory, when the engine runs on this
/// host (native Linux). `None` with a VM engine (Docker Desktop, OrbStack).
async fn host_cgroup(container: &str) -> Option<std::path::PathBuf> {
    let c = inspect(container).await;
    let id = c.id.unwrap_or_default();
    let pid = c.state.and_then(|s| s.pid).filter(|p| *p > 0);
    let from_pid = pid.and_then(|pid| {
        let line = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        let rel = line.lines().find_map(|l| l.strip_prefix("0::"))?.to_owned();
        Some(Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/')))
    });
    let candidates = [
        format!("/sys/fs/cgroup/system.slice/docker-{id}.scope"),
        format!("/sys/fs/cgroup/docker/{id}"),
    ];
    from_pid
        .into_iter()
        .chain(candidates.iter().map(std::path::PathBuf::from))
        .find(|p| p.join("memory.max").is_file())
}

fn read_trim(p: &Path) -> String {
    std::fs::read_to_string(p)
        .unwrap_or_else(|e| panic!("{}: {e}", p.display()))
        .trim()
        .to_owned()
}

fn cpu_usec(cg: &Path) -> u64 {
    read_trim(&cg.join("cpu.stat"))
        .lines()
        .find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse().ok())
        .unwrap()
}

fn running_on_native_linux() -> bool {
    cfg!(target_os = "linux") && Path::new("/sys/fs/cgroup/cgroup.controllers").is_file()
}

// ------------------------------------------------------------------ memory

/// A run hitting its memory limit while a sibling run is in the middle of
/// a command: the sibling's command finishes normally with its output, its
/// container is never restarted, and its `/tmp` state survives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oom_during_a_siblings_command_leaves_the_sibling_untouched() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("hog");
    a.resources.memory_mb = 48;
    let b = h.agent("bystander");
    let (_ra, sa) = h.start(&a, NetworkMode::None).await;
    let (rb, sb) = h.start(&b, NetworkMode::None).await;
    let b_name = containers_of_run(rb).pop().unwrap();
    let b_started = inspect(&b_name).await.state.unwrap().started_at;
    ok(&sh(&*sb, "echo state > /tmp/b").await);

    let (b_out, out) = tokio::join!(
        sh(&*sb, "echo begin; sleep 6; cat /tmp/b; echo end"),
        async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            oom(&*sa).await
        }
    );
    assert_eq!(out.termination, Termination::ResourceLimit, "{out:?}");
    assert_eq!(ok(&b_out), "begin\nstate\nend\n");
    let state = inspect(&b_name).await.state.unwrap();
    assert_eq!(state.running, Some(true));
    assert_eq!(state.oom_killed, Some(false), "bystander marked OOM");
    assert_eq!(state.started_at, b_started, "bystander was restarted");
    assert_eq!(ok(&sh(&*sb, "cat /tmp/b").await), "state\n");
    sa.stop().await.unwrap();
    sb.stop().await.unwrap();
}

/// Repeated memory-limit hits in one run: every one is reported as a
/// resource limit (never as a plain exit or an engine error), and after
/// each the run goes on with its workspace and with the same hardening:
/// same uid, no capabilities, read-only root filesystem, no network
/// besides loopback, still the same memory limit.
#[tokio::test]
async fn repeated_ooms_are_each_reported_and_hardening_survives() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("again");
    a.resources.memory_mb = 48;
    let (run, session) = h.start(&a, NetworkMode::None).await;
    let uid = ok(&sh(&*session, "id -u; echo kept > /workspace/keep").await);
    for round in 0..3 {
        let out = oom(&*session).await;
        assert_eq!(
            out.termination,
            Termination::ResourceLimit,
            "round {round}: {out:?}"
        );
        let after = ok(&sh(
            &*session,
            "id -u; cat /workspace/keep; grep CapEff /proc/self/status; \
             touch /etc/x 2>/dev/null && echo rootfs-writable; \
             awk -F: 'NR > 2 { gsub(/ /, \"\", $1); print $1 }' /proc/net/dev",
        )
        .await);
        let mut lines = after.lines();
        assert_eq!(lines.next(), uid.lines().next(), "round {round}: {after}");
        assert_eq!(lines.next(), Some("kept"), "{after}");
        assert_eq!(
            lines.next().map(|l| l.split_whitespace().last().unwrap()),
            Some("0000000000000000"),
            "{after}"
        );
        assert_eq!(lines.collect::<Vec<_>>(), ["lo"], "round {round}: {after}");
    }
    // Same container (restarted, not replaced by something else), limit
    // unchanged.
    let names = containers_of_run(run);
    assert_eq!(names.len(), 1, "{names:?}");
    let host = inspect(&names[0]).await.host_config.unwrap();
    assert_eq!(host.memory, Some(48 * 1024 * 1024));
    assert_eq!(host.readonly_rootfs, Some(true));
    session.stop().await.unwrap();
    assert!(containers_of_run(run).is_empty());
}

/// Filling the tmpfs `/tmp` far beyond the memory limit (tmpfs pages are
/// memory): the command fails (no space) or is a resource limit; it never
/// hangs, never succeeds in storing more than the limit, and the run is
/// usable afterwards.
#[tokio::test]
async fn filling_tmp_cannot_exceed_the_memory_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("tmpfill");
    a.resources.memory_mb = 64;
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let started = Instant::now();
    let out = sh(
        &*session,
        "head -c 600M /dev/zero > /tmp/big; rc=$?; echo rc=$rc; \
         du -m /tmp/big 2>/dev/null | cut -f1",
    )
    .await;
    assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    match out.termination {
        Termination::ResourceLimit => {}
        Termination::Exited => {
            let stdout = text(&out.stdout);
            assert!(!stdout.contains("rc=0"), "600M written to /tmp: {stdout}");
            if let Some(mb) = stdout
                .lines()
                .nth(1)
                .and_then(|l| l.trim().parse::<u64>().ok())
            {
                assert!(mb <= 64 + 8, "{mb} MB stored in /tmp with a 64 MB limit");
            }
        }
        other => panic!("unexpected {other:?}: {out:?}"),
    }
    assert_eq!(
        ok(&sh(&*session, "rm -f /tmp/big; echo usable").await),
        "usable\n"
    );
    session.stop().await.unwrap();
}

/// An egress run that hits its memory limit keeps its network setup
/// afterwards: still on the platform network only, the resolver file still
/// read-only, and (with internet access) names still resolve.
#[tokio::test]
async fn egress_run_after_oom_keeps_its_network_setup() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("egoom");
    a.resources.memory_mb = 48;
    let (run, session) = h.start(&a, NetworkMode::Egress).await;
    let before = ok(&sh(&*session, "cat /etc/resolv.conf").await);
    let out = oom(&*session).await;
    assert_eq!(out.termination, Termination::ResourceLimit, "{out:?}");
    let after = ok(&sh(&*session, "cat /etc/resolv.conf").await);
    assert_eq!(before, after);
    let out = sh(&*session, "echo nameserver 6.6.6.6 > /etc/resolv.conf").await;
    assert_ne!(out.exit_code, Some(0), "resolv.conf became writable");
    let networks = inspect(&containers_of_run(run)[0])
        .await
        .network_settings
        .and_then(|n| n.networks)
        .unwrap_or_default();
    assert_eq!(
        networks.keys().cloned().collect::<Vec<_>>(),
        [h.sandbox.config().network.clone()]
    );
    if std::net::TcpStream::connect_timeout(&"1.1.1.1:443".parse().unwrap(), Duration::from_secs(3))
        .is_ok()
    {
        let out = sh(&*session, "getent hosts example.com").await;
        assert!(ok(&out).contains("example.com"), "{out:?}");
    }
    session.stop().await.unwrap();
}

/// The agent stopping its own container on purpose (signalling the
/// container's init) is not a memory-limit hit: the command is never
/// reported as a resource limit, the call returns promptly, and the run
/// can go on (or gets a clear error) without hanging.
#[tokio::test]
async fn deliberately_stopping_the_container_is_not_a_resource_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("selfstop");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    ok(&sh(&*session, "echo kept > /workspace/keep").await);
    let started = Instant::now();
    let res = tokio::time::timeout(
        PROMPT,
        session.exec(
            ExecRequest::shell("kill -TERM 1; sleep 20; echo survived"),
            EXEC_TIMEOUT,
        ),
    )
    .await
    .expect("exec hung after the container stopped");
    if let Ok(out) = &res {
        assert_ne!(out.termination, Termination::ResourceLimit, "{out:?}");
    }
    assert!(started.elapsed() < PROMPT);
    let next = tokio::time::timeout(
        PROMPT,
        session.exec(ExecRequest::shell("cat /workspace/keep"), EXEC_TIMEOUT),
    )
    .await
    .expect("the next exec hung");
    if let Ok(out) = next {
        assert_ne!(out.termination, Termination::ResourceLimit, "{out:?}");
        assert_eq!(ok(&out), "kept\n");
        // If the container had to be started again, the agent is told why
        // its background state is gone, without claiming a memory limit.
        let stderr = text(&out.stderr);
        assert!(!stderr.contains("memory limit"), "{stderr}");
    }
    tokio::time::timeout(PROMPT, session.stop())
        .await
        .expect("stop hung")
        .unwrap();
}

// -------------------------------------------------------------------- pids

/// Threads count against the pids limit like processes (they do in the
/// Linux pids cgroup): a program creating many threads gets an error
/// before reaching the limit, and the sandbox itself survives (no lost
/// session, no restart).
#[tokio::test]
async fn threads_are_capped_by_the_pids_limit() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("threads");
    a.resources.pids = 32;
    let (run, session) = h.start(&a, NetworkMode::None).await;
    let name = containers_of_run(run).pop().unwrap();
    let started_at = inspect(&name).await.state.unwrap().started_at;
    let out = sh(
        &*session,
        "python3 -c '\nimport threading, time\nev = threading.Event()\nn = 0\nerr = None\n\
for i in range(400):\n    t = threading.Thread(target=ev.wait, daemon=True)\n    \
try:\n        t.start()\n    except RuntimeError as e:\n        err = str(e)\n        break\n    \
n += 1\nprint(n, \"error\" if err else \"none\")\nev.set()\n'",
    )
    .await;
    let stdout = ok(&out);
    let mut it = stdout.split_whitespace();
    let n: usize = it.next().unwrap().parse().unwrap();
    assert_eq!(
        it.next(),
        Some("error"),
        "400 threads with pids=32: {stdout}"
    );
    assert!(n < 32, "{n} threads started with pids=32");
    assert_eq!(ok(&sh(&*session, "echo usable").await), "usable\n");
    assert_eq!(
        inspect(&name).await.state.unwrap().started_at,
        started_at,
        "the sandbox was restarted by the thread storm"
    );
    session.stop().await.unwrap();
}

/// The agent cannot raise its own process limit from inside (e.g. with
/// `ulimit -u` / `setrlimit`): after trying, it still cannot keep the
/// limit's worth of processes.
#[tokio::test]
async fn pids_limit_cannot_be_raised_from_inside() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("raise");
    a.resources.pids = 24;
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let out = sh(
        &*session,
        "python3 -c '\nimport resource, subprocess\n\
try:\n    resource.setrlimit(resource.RLIMIT_NPROC, (100000, 100000))\nexcept (ValueError, OSError):\n    pass\n\
ps = []\nfor i in range(100):\n    try:\n        ps.append(subprocess.Popen([\"sleep\", \"30\"]))\n    \
except OSError:\n        break\nprint(len(ps))\nfor p in ps:\n    p.kill()\n'",
    )
    .await;
    let n: usize = ok(&out).trim().parse().unwrap();
    assert!(n < 24, "{n} processes kept with pids=24");
    session.stop().await.unwrap();
}

/// A fork bomb in one run neither slows a sibling run's commands to a halt
/// nor lets the bomb's container exceed its host pids limit (native Linux).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fork_bomb_is_capped_and_does_not_affect_a_sibling() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("bomb");
    a.resources.pids = 48;
    a.resources.cpus = 0.5;
    let b = h.agent("calm");
    let (run_a, sa) = h.start(&a, NetworkMode::None).await;
    let (_rb, sb) = h.start(&b, NetworkMode::None).await;
    let cg = host_cgroup(&containers_of_run(run_a)[0]).await;

    let bomb = tokio::time::timeout(
        PROMPT,
        sa.exec(
            ExecRequest::new(["bash", "-c", "b(){ b|b& }; b; sleep 60"]),
            Duration::from_secs(8),
        ),
    );
    let sibling = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut peak = 0u64;
        for _ in 0..5 {
            let started = Instant::now();
            assert_eq!(ok(&sh(&*sb, "echo calm").await), "calm\n");
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "sibling exec took {:?}",
                started.elapsed()
            );
            if let Some(cg) = &cg
                && let Ok(cur) = std::fs::read_to_string(cg.join("pids.current"))
            {
                peak = peak.max(cur.trim().parse().unwrap_or(0));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        peak
    };
    let (res, peak) = tokio::join!(bomb, sibling);
    if let Some(cg) = &cg
        && let Ok(max) = std::fs::read_to_string(cg.join("pids.max"))
        && let Ok(max) = max.trim().parse::<u64>()
    {
        assert!(peak <= max, "pids.current {peak} > pids.max {max}");
    }
    let res = res.expect("fork bomb exec hung");
    if let Ok(out) = &res {
        assert_ne!(out.termination, Termination::Cancelled, "{out:?}");
    }
    tokio::time::timeout(PROMPT, sa.stop())
        .await
        .expect("stop hung")
        .unwrap();
    assert!(containers_of_run(run_a).is_empty());
    sb.stop().await.unwrap();
}

// --------------------------------------------------------------------- cpu

/// The host cgroup carries exactly the agent's memory and CPU limits, and
/// a pids limit no lower than the agent's (native Linux only; with a VM
/// engine the cgroups are not visible here).
#[tokio::test]
async fn host_cgroup_carries_the_agent_limits() {
    if common::skip_without_docker() {
        return;
    }
    if !running_on_native_linux() {
        eprintln!("SKIPPED: the engine's cgroups are not visible from here");
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("cg");
    a.resources.memory_mb = 96;
    a.resources.cpus = 0.75;
    a.resources.pids = 40;
    let (run, session) = h.start(&a, NetworkMode::None).await;
    let cg = host_cgroup(&containers_of_run(run)[0])
        .await
        .expect("container cgroup not found on the host");
    assert_eq!(
        read_trim(&cg.join("memory.max")),
        (96u64 * 1024 * 1024).to_string()
    );
    let cpu = read_trim(&cg.join("cpu.max"));
    let mut it = cpu.split_whitespace();
    let quota: f64 = it.next().unwrap().parse().expect("cpu quota set");
    let period: f64 = it.next().unwrap().parse().unwrap();
    assert!((quota / period - 0.75).abs() < 0.01, "cpu.max {cpu}");
    let pids: u64 = read_trim(&cg.join("pids.max")).parse().unwrap();
    assert!(pids >= 40, "pids.max {pids}");
    if !is_runsc() {
        assert_eq!(pids, 40);
    }
    session.stop().await.unwrap();
}

/// Several busy processes cannot use more CPU together than the agent's
/// `cpus` (measured on the host cgroup, which under gVisor also covers the
/// sandbox's own runtime).
#[tokio::test]
async fn cpu_limit_holds_for_several_busy_processes() {
    if common::skip_without_docker() {
        return;
    }
    if !running_on_native_linux() {
        eprintln!("SKIPPED: the engine's cgroups are not visible from here");
        return;
    }
    let h = Harness::new();
    let mut a = h.agent("cpu");
    a.resources.cpus = 0.5;
    let (run, session) = h.start(&a, NetworkMode::None).await;
    let cg = host_cgroup(&containers_of_run(run)[0])
        .await
        .expect("container cgroup not found on the host");
    let before = cpu_usec(&cg);
    let started = Instant::now();
    ok(&sh(
        &*session,
        "for i in 1 2 3 4; do timeout 4 sh -c 'while :; do :; done' & done; wait; true",
    )
    .await);
    let wall = started.elapsed().as_micros() as f64;
    let used = (cpu_usec(&cg) - before) as f64;
    session.stop().await.unwrap();
    assert!(used > 0.0);
    assert!(
        used <= wall * 0.5 * 1.25 + 150_000.0,
        "used {used} µs CPU in {wall} µs wall with cpus=0.5"
    );
    // And the processes really were busy (not starved by something else).
    assert!(used >= wall * 0.5 * 0.5, "used {used} µs CPU in {wall} µs");
}
