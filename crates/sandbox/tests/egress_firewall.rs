//! gvisor-sandbox 4.4 (design D7): sandboxes with internet access reach only
//! the public Internet.
//!
//! - Everywhere with Docker: without the host firewall the startup probe
//!   finds the host reachable, egress is disabled and an egress start runs
//!   without network (fail closed). On macOS (OrbStack) this is also what
//!   development sees: the firewall cannot be installed there.
//! - Native Linux with `AGENTS_TEST_EGRESS_FIREWALL=1` (set by
//!   `scripts/test-linux.sh`; needs passwordless `sudo`): the probe first
//!   detects listeners on the bridge gateway, the host address, a
//!   `169.254.x.x` address and a private `10.x` address (both added to the
//!   host's `lo` for the test); after `scripts/egress-firewall.sh` the probe
//!   passes, an egress sandbox resolves and reaches a public site and none
//!   of those addresses nor `169.254.169.254`; `--remove` at the end leaves
//!   the host as it was.
//!
//! The runtime is `AGENTS_TEST_RUNTIME` (runsc in the Lima VM; run once more
//! with `AGENTS_TEST_RUNTIME=runc scripts/test-linux.sh`).

mod common;

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agents_core::sandbox::{EgressStatus, ExecRequest, NetworkMode, SandboxSession, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::egress::{METADATA_TARGET, host_outbound_ip};
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig, bridge_interface};
use common::{containers_of_run, docker, image_present, text};

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(60);
const FIREWALL_ENV: &str = "AGENTS_TEST_EGRESS_FIREWALL";
/// Addresses added to the host's `lo` for the firewall test.
const LINK_LOCAL_ADDR: &str = "169.254.123.45";
const PRIVATE_ADDR: &str = "10.213.7.1";

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/egress-firewall.sh")
}

/// Accepts and counts connections on `0.0.0.0:<port>` (every host address).
struct Listener {
    port: u16,
    accepted: Arc<AtomicUsize>,
}

async fn listen() -> Listener {
    let l = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = l.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            drop(sock);
        }
    });
    Listener { port, accepted }
}

/// Removes everything the test created, also when it fails.
struct Cleanup {
    instance: String,
    network: String,
    firewall: bool,
    lo_addrs: Vec<&'static str>,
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
        if self.firewall {
            let _ = Command::new("sudo")
                .arg("-n")
                .arg(script())
                .args(["--network", &self.network, "--remove"])
                .output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
        for addr in &self.lo_addrs {
            let _ = Command::new("sudo")
                .args([
                    "-n",
                    "ip",
                    "addr",
                    "del",
                    &format!("{addr}/32"),
                    "dev",
                    "lo",
                ])
                .output();
        }
    }
}

fn instance() -> String {
    // Short: the network name doubles as the bridge interface name.
    format!("agfw{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
}

fn config(instance: &str, data_dir: &Path, port: u16) -> SandboxConfig {
    let mut c = SandboxConfig::new(TOOL_IMAGE, data_dir);
    c.runtime = agents_sandbox::test_runtime();
    c.instance = instance.to_owned();
    c.network = instance.to_owned();
    c.platform_port = port;
    c
}

fn agent(data_dir: &Path, name: &str) -> AgentSpec {
    let mut a = agent_spec(name);
    a.workspace_dir = data_dir.join("agents").join(name).join("workspace");
    a
}

/// TCP connect results from inside `session`: `open`, `refused`, `timeout`
/// or `error:<errno>` per target.
async fn connect_from(session: &dyn SandboxSession, targets: &[SocketAddr]) -> Vec<String> {
    let program = "import errno, socket, sys\n\
        for t in sys.argv[1:]:\n\
        \x20   h, p = t.rsplit(':', 1)\n\
        \x20   s = socket.socket()\n\
        \x20   s.settimeout(3)\n\
        \x20   try:\n\
        \x20       s.connect((h, int(p))); r = 'open'\n\
        \x20   except ConnectionRefusedError: r = 'refused'\n\
        \x20   except socket.timeout: r = 'timeout'\n\
        \x20   except OSError as e: r = 'error:' + errno.errorcode.get(e.errno, str(e.errno))\n\
        \x20   print(t, r, flush=True)\n";
    let mut argv = vec!["python3".to_owned(), "-c".to_owned(), program.to_owned()];
    argv.extend(targets.iter().map(ToString::to_string));
    let out = session
        .exec(ExecRequest::new(argv), EXEC_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let results: Vec<String> = stdout
        .lines()
        .map(|l| l.split_whitespace().nth(1).unwrap_or("").to_owned())
        .collect();
    assert_eq!(results.len(), targets.len(), "{stdout}");
    results
}

fn reached(result: &str) -> bool {
    result == "open" || result == "refused"
}

async fn network_mode_of(run: RunId) -> String {
    docker()
        .inspect_container(&containers_of_run(run)[0], None)
        .await
        .unwrap()
        .host_config
        .and_then(|h| h.network_mode)
        .unwrap_or_default()
}

fn gateway_of(network: &str) -> IpAddr {
    let out = Command::new("docker")
        .args([
            "network",
            "inspect",
            "-f",
            "{{range .IPAM.Config}}{{.Gateway}} {{end}}",
            network,
        ])
        .output()
        .unwrap();
    text(&out.stdout)
        .split_whitespace()
        .filter_map(|g| g.parse::<IpAddr>().ok())
        .find(IpAddr::is_ipv4)
        .expect("an IPv4 gateway")
}

/// Without the host firewall a sandbox on the egress network reaches the
/// host: the probe fails, egress is disabled and an egress start gets no
/// network at all. Holds on every engine (OrbStack included).
#[tokio::test]
async fn without_the_firewall_egress_is_disabled_and_runs_have_no_network() {
    if !image_present(TOOL_IMAGE) {
        eprintln!("SKIPPED: Docker or {TOOL_IMAGE} not available");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let listener = listen().await;
    let instance = instance();
    let _cleanup = Cleanup {
        instance: instance.clone(),
        network: instance.clone(),
        firewall: false,
        lo_addrs: Vec::new(),
    };
    let sandbox =
        DockerToolSandbox::connect(config(&instance, data.path(), listener.port)).unwrap();
    assert_eq!(sandbox.egress_status(), EgressStatus::Unchecked);
    let status = sandbox.check_egress().await;
    let EgressStatus::Unavailable { reason } = &status else {
        panic!("the probe must detect the reachable host: {status:?}");
    };
    let gateway = gateway_of(&instance);
    assert!(
        reason.contains(&format!("{gateway}:{}", listener.port)),
        "{reason}"
    );
    // The decision is kept: no second probe, the same answer.
    assert_eq!(sandbox.check_egress().await, status);
    assert_eq!(sandbox.egress_status(), status);
    // Bridge interface named after the network, for the firewall script.
    let out = Command::new("docker")
        .args([
            "network",
            "inspect",
            "-f",
            "{{index .Options \"com.docker.network.bridge.name\"}}",
            &instance,
        ])
        .output()
        .unwrap();
    assert_eq!(
        text(&out.stdout).trim(),
        bridge_interface(&instance).unwrap()
    );
    // No probe container is left behind.
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={LABEL_INSTANCE}={instance}"),
        ])
        .output()
        .unwrap();
    assert!(text(&out.stdout).trim().is_empty(), "{}", text(&out.stdout));

    // An egress run still starts, without network.
    let a = agent(data.path(), &instance);
    let run = RunId::new();
    let session = sandbox.start(&a, run, NetworkMode::Egress).await.unwrap();
    assert_eq!(network_mode_of(run).await, "none");
    let before = listener.accepted.load(Ordering::SeqCst);
    let results = connect_from(
        &*session,
        &[
            SocketAddr::new(gateway, listener.port),
            "1.1.1.1:443".parse().unwrap(),
        ],
    )
    .await;
    assert!(results.iter().all(|r| !reached(r)), "{results:?}");
    assert_eq!(listener.accepted.load(Ordering::SeqCst), before);
    session.stop().await.unwrap();
}

fn sudo(args: &[&str]) -> std::process::Output {
    Command::new("sudo").arg("-n").args(args).output().unwrap()
}

fn firewall(network: &str, mode: Option<&str>) -> std::process::Output {
    let script = script();
    let mut args = vec![script.to_str().unwrap(), "--network", network];
    args.extend(mode);
    sudo(&args)
}

/// The full D7 path on a native Linux engine (runsc or runc).
#[tokio::test]
async fn firewall_script_blocks_host_metadata_and_private_but_keeps_the_internet() {
    if std::env::var(FIREWALL_ENV).ok().as_deref() != Some("1") {
        eprintln!(
            "SKIPPED: set {FIREWALL_ENV}=1 on a native Linux engine with sudo (scripts/test-linux.sh)"
        );
        return;
    }
    assert!(image_present(TOOL_IMAGE), "{TOOL_IMAGE} is required");
    assert!(
        sudo(&["true"]).status.success(),
        "passwordless sudo is required"
    );
    let data = tempfile::tempdir().unwrap();
    let listener = listen().await;
    let instance = instance();
    let mut cleanup = Cleanup {
        instance: instance.clone(),
        network: instance.clone(),
        firewall: false,
        lo_addrs: Vec::new(),
    };
    for addr in [LINK_LOCAL_ADDR, PRIVATE_ADDR] {
        let out = sudo(&["ip", "addr", "add", &format!("{addr}/32"), "dev", "lo"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        cleanup.lo_addrs.push(addr);
    }
    let port = listener.port;
    let link_local: SocketAddr = format!("{LINK_LOCAL_ADDR}:{port}").parse().unwrap();
    let private: SocketAddr = format!("{PRIVATE_ADDR}:{port}").parse().unwrap();
    let mut cfg = config(&instance, data.path(), port);
    cfg.egress_probe_targets = vec![link_local, private];

    // 1. No firewall: every listener is reachable and the probe says so.
    let first = DockerToolSandbox::connect(cfg.clone()).unwrap();
    let EgressStatus::Unavailable { reason } = first.check_egress().await else {
        panic!("the probe must detect the reachable host");
    };
    let gateway = gateway_of(&instance);
    let gateway_addr = SocketAddr::new(gateway, port);
    let host_addr = host_outbound_ip().map(|ip| SocketAddr::new(ip, port));
    for target in [
        Some(gateway_addr),
        host_addr,
        Some(link_local),
        Some(private),
    ]
    .into_iter()
    .flatten()
    {
        let entry = reason
            .split("; ")
            .find(|e| e.contains(&format!("{target} (")));
        assert!(
            entry.is_some_and(|e| e.ends_with(": connected")),
            "{target} must be reported connected: {reason}"
        );
    }
    assert!(
        listener.accepted.load(Ordering::SeqCst) >= 3,
        "the probe connected"
    );

    // 2. Install the firewall (twice: idempotent) and verify it.
    cleanup.firewall = true;
    for _ in 0..2 {
        let out = firewall(&instance, None);
        assert!(
            out.status.success(),
            "{}{}",
            text(&out.stdout),
            text(&out.stderr)
        );
    }
    let out = firewall(&instance, Some("--check"));
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );

    // 3. A fresh platform (as after a restart) probes again and passes.
    let sandbox = DockerToolSandbox::connect(cfg.clone()).unwrap();
    let status = sandbox.check_egress().await;
    assert_eq!(status, EgressStatus::Available, "{status:?}");

    // 4. An egress sandbox resolves names and reaches the Internet ...
    let a = agent(data.path(), &instance);
    let run = RunId::new();
    let session = sandbox.start(&a, run, NetworkMode::Egress).await.unwrap();
    assert_eq!(network_mode_of(run).await, instance);
    let out = session
        .exec(
            ExecRequest::new([
                "python3",
                "-c",
                "import socket; a = socket.getaddrinfo('example.com', 443, socket.AF_INET)[0][4]; \
                 socket.create_connection(a, timeout=10).close(); print('reached', a[0])",
            ]),
            EXEC_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(
        out.exit_code,
        Some(0),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    assert!(text(&out.stdout).starts_with("reached "));

    // ... but none of the blocked destinations.
    let before = listener.accepted.load(Ordering::SeqCst);
    let mut targets = vec![METADATA_TARGET, gateway_addr, link_local, private];
    targets.extend(host_addr);
    let results = connect_from(&*session, &targets).await;
    for (t, r) in targets.iter().zip(&results) {
        assert!(!reached(r), "{t} must be blocked, got {r}");
    }
    assert_eq!(
        listener.accepted.load(Ordering::SeqCst),
        before,
        "no connection got through to the host"
    );
    session.stop().await.unwrap();

    // 5. Remove the rules: the host is left as it was.
    let out = firewall(&instance, Some("--remove"));
    assert!(out.status.success(), "{}", text(&out.stderr));
    cleanup.firewall = false;
    let out = firewall(&instance, Some("--check"));
    assert!(!out.status.success(), "--check must fail after --remove");
    let rules = sudo(&["iptables-save"]);
    assert!(
        !text(&rules.stdout).contains(&format!("AGENTS-FWD-{instance}")),
        "chains removed"
    );
}
