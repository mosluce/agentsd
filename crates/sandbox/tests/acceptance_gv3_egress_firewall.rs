//! gvisor-sandbox task 4.4 / design D7 acceptance (independent tester,
//! round 1): `scripts/egress-firewall.sh` against real forwarded traffic.
//!
//! Native Linux only, with `AGENTS_TEST_EGRESS_FIREWALL=1` (set by
//! `scripts/test-linux.sh`) and passwordless `sudo`. The test builds a
//! network namespace behind a veth pair that plays "the host's private
//! network and the cloud metadata service": it owns `169.254.169.254`,
//! `10.250.77.2`, `10.250.77.53` (a private DNS server), `172.31.77.2`,
//! `192.168.177.2` and `100.64.77.2`, all routed from the host, so sandbox
//! traffic to them is *forwarded* (the DOCKER-USER path), not delivered to
//! the host itself. A listener there accepts TCP on every address and
//! echoes UDP. Then:
//!
//! 1. without the firewall the real probe fails on the (deterministic)
//!    metadata listener, and an egress sandbox reaches every address
//!    (control);
//! 2. after the script (run three times: idempotent, one jump each) the
//!    probe passes; an egress sandbox resolves and reaches the Internet and
//!    the allowed private DNS server on port 53, and nothing else: no
//!    namespace address over TCP or UDP, no host address (every IPv4 of the
//!    host, the bridge gateway), no port Docker publishes for another
//!    container and no container on another bridge; containers on other
//!    networks are not affected by the rules;
//! 3. `--check` notices a deleted rule, and the probe of a restarted
//!    platform with a private probe target notices the hole;
//! 4. the rules survive the removal and recreation of the egress network;
//! 5. `--remove` restores DOCKER-USER and INPUT exactly.
//!
//! The runtime is `AGENTS_TEST_RUNTIME` (runsc and runc).

mod common;

use std::io::{BufRead, BufReader};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_core::sandbox::{EgressStatus, ExecRequest, NetworkMode, SandboxSession, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::egress::METADATA_TARGET;
use agents_sandbox::{AssumeEgressIsolated, DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use common::{image_present, text};

const TOOL_IMAGE: &str = "agents-tools:dev";
const FIREWALL_ENV: &str = "AGENTS_TEST_EGRESS_FIREWALL";
const EXEC_TIMEOUT: Duration = Duration::from_secs(120);
/// The namespace's port for TCP and UDP besides 80 and 53.
const NS_PORT: u16 = 18_461;
const HOST_SIDE: &str = "10.250.77.1";
const NS_MAIN: &str = "10.250.77.2";
const NS_DNS: &str = "10.250.77.53";
/// Routed into the namespace with /32 routes.
const NS_ROUTED: [&str; 4] = [
    "169.254.169.254",
    "172.31.77.2",
    "192.168.177.2",
    "100.64.77.2",
];

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/egress-firewall.sh")
}

fn sudo(args: &[&str]) -> Output {
    Command::new("sudo").arg("-n").args(args).output().unwrap()
}

fn sudo_ok(args: &[&str]) {
    let out = sudo(args);
    assert!(
        out.status.success(),
        "sudo {args:?}: {}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
}

fn firewall(network: &str, extra: &[&str]) -> Output {
    let script = script();
    let mut args = vec![script.to_str().unwrap(), "--network", network];
    args.extend_from_slice(extra);
    sudo(&args)
}

fn all_ns_addrs() -> Vec<&'static str> {
    let mut v = vec![NS_MAIN, NS_DNS];
    v.extend(NS_ROUTED);
    v
}

/// Removes everything the test created, also when it fails.
struct Cleanup {
    instance: String,
    ns: String,
    firewall: bool,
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
            let _ = firewall(&self.instance, &["--remove"]);
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.instance])
            .output();
        let pids = sudo(&["ip", "netns", "pids", &self.ns]);
        for pid in text(&pids.stdout).split_whitespace() {
            let _ = sudo(&["kill", "-9", pid]);
        }
        // Deleting the namespace deletes the veth pair and its routes.
        let _ = sudo(&["ip", "netns", "del", &self.ns]);
    }
}

/// Lines the namespace listener printed (`TCP <addr> <port>`,
/// `UDP <addr> <port>`).
#[derive(Clone, Default)]
struct NsLog(Arc<Mutex<Vec<String>>>);

impl NsLog {
    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    fn since(&self, n: usize) -> Vec<String> {
        self.0.lock().unwrap()[n..].to_vec()
    }
}

const NS_LISTENER: &str = r#"
import socket, sys, threading, time
port = int(sys.argv[1])
addrs = sys.argv[2:]
def tcp(p):
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(('0.0.0.0', p))
    s.listen(64)
    while True:
        c, _ = s.accept()
        print('TCP', c.getsockname()[0], p, flush=True)
        c.close()
def udp(a, p):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind((a, p))
    while True:
        d, peer = s.recvfrom(2048)
        print('UDP', a, p, flush=True)
        s.sendto(d, peer)
for p in (80, port):
    threading.Thread(target=tcp, args=(p,), daemon=True).start()
for a in addrs:
    for p in (53, port):
        threading.Thread(target=udp, args=(a, p), daemon=True).start()
time.sleep(1)
print('READY', flush=True)
time.sleep(1800)
"#;

fn setup_namespace(ns: &str, suffix: &str) -> NsLog {
    let vh = format!("vh{suffix}");
    let vn = format!("vn{suffix}");
    sudo_ok(&["ip", "netns", "add", ns]);
    sudo_ok(&[
        "ip", "link", "add", &vh, "type", "veth", "peer", "name", &vn,
    ]);
    sudo_ok(&["ip", "link", "set", &vn, "netns", ns]);
    sudo_ok(&["ip", "addr", "add", &format!("{HOST_SIDE}/24"), "dev", &vh]);
    sudo_ok(&["ip", "link", "set", &vh, "up"]);
    sudo_ok(&["ip", "-n", ns, "link", "set", "lo", "up"]);
    sudo_ok(&[
        "ip",
        "-n",
        ns,
        "addr",
        "add",
        &format!("{NS_MAIN}/24"),
        "dev",
        &vn,
    ]);
    for a in std::iter::once(NS_DNS).chain(NS_ROUTED) {
        sudo_ok(&[
            "ip",
            "-n",
            ns,
            "addr",
            "add",
            &format!("{a}/32"),
            "dev",
            &vn,
        ]);
    }
    sudo_ok(&["ip", "-n", ns, "link", "set", &vn, "up"]);
    sudo_ok(&["ip", "-n", ns, "route", "add", "default", "via", HOST_SIDE]);
    for a in NS_ROUTED {
        sudo_ok(&[
            "ip",
            "route",
            "add",
            &format!("{a}/32"),
            "via",
            NS_MAIN,
            "dev",
            &vh,
        ]);
    }
    let port = NS_PORT.to_string();
    let mut args = vec![
        "-n",
        "ip",
        "netns",
        "exec",
        ns,
        "python3",
        "-u",
        "-c",
        NS_LISTENER,
        &port,
    ];
    let addrs = all_ns_addrs();
    args.extend(addrs.iter().copied());
    let mut child = Command::new("sudo")
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let log = NsLog::default();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    {
        let log = log.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line == "READY" {
                    let _ = ready_tx.send(());
                } else {
                    log.0.lock().unwrap().push(line);
                }
            }
            drop(child);
        });
    }
    ready_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("namespace listener ready");
    log
}

/// Accepts and counts connections on every host address.
struct HostListener {
    port: u16,
    accepted: Arc<AtomicUsize>,
}

async fn host_listener() -> HostListener {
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
    HostListener { port, accepted }
}

/// Every non-loopback IPv4 address of the host.
fn host_ipv4s() -> Vec<IpAddr> {
    let out = Command::new("ip")
        .args(["-4", "-o", "addr"])
        .output()
        .unwrap();
    text(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            w.find(|x| *x == "inet")?;
            w.next()?.split('/').next()?.parse::<IpAddr>().ok()
        })
        .filter(|ip| !ip.is_loopback())
        .collect()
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

const CONNECT: &str = r#"
import errno, socket, sys
for t in sys.argv[1:]:
    proto, h, p = t.split(':')
    if proto == 'tcp':
        s = socket.socket()
        s.settimeout(3)
        try:
            s.connect((h, int(p))); r = 'open'
        except ConnectionRefusedError: r = 'refused'
        except socket.timeout: r = 'timeout'
        except OSError as e: r = 'error:' + errno.errorcode.get(e.errno, str(e.errno))
    else:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.settimeout(3)
        try:
            s.sendto(b'ping', (h, int(p)))
            d, _ = s.recvfrom(64)
            r = 'open' if d == b'ping' else 'other'
        except ConnectionRefusedError: r = 'refused'
        except socket.timeout: r = 'timeout'
        except OSError as e: r = 'error:' + errno.errorcode.get(e.errno, str(e.errno))
    s.close()
    print(t, r, flush=True)
"#;

/// `proto:ip:port` → `open`, `refused`, `timeout` or `error:<errno>`.
async fn probe_from(session: &dyn SandboxSession, targets: &[String]) -> Vec<(String, String)> {
    let mut argv = vec!["python3".to_owned(), "-c".to_owned(), CONNECT.to_owned()];
    argv.extend(targets.iter().cloned());
    let out = session
        .exec(ExecRequest::new(argv), EXEC_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let results: Vec<(String, String)> = stdout
        .lines()
        .filter_map(|l| {
            let (t, r) = l.split_once(' ')?;
            Some((t.to_owned(), r.to_owned()))
        })
        .collect();
    assert_eq!(results.len(), targets.len(), "{stdout}");
    results
}

fn reached(r: &str) -> bool {
    r == "open" || r == "refused"
}

fn tcp(ip: impl std::fmt::Display, port: u16) -> String {
    format!("tcp:{ip}:{port}")
}

fn udp(ip: impl std::fmt::Display, port: u16) -> String {
    format!("udp:{ip}:{port}")
}

fn agent(data: &Path, name: &str) -> AgentSpec {
    let mut a = agent_spec(name);
    a.workspace_dir = data.join("agents").join(name).join("workspace");
    a
}

fn chain_rules(v6: bool, chain: &str) -> String {
    let tool = if v6 { "ip6tables" } else { "iptables" };
    text(&sudo(&[tool, "-w", "-S", chain]).stdout)
}

fn have_ip6tables() -> bool {
    sudo(&["ip6tables", "-w", "-S", "INPUT"]).status.success()
}

/// Run a published HTTP server on the default bridge; returns its host
/// port and its container address.
fn published_server(instance: &str) -> (u16, IpAddr) {
    let out = Command::new("docker")
        .args([
            "run",
            "-d",
            "--label",
            &format!("{LABEL_INSTANCE}={instance}"),
            "-p",
            "0.0.0.0::8000",
            TOOL_IMAGE,
            "python3",
            "-m",
            "http.server",
            "8000",
            "--bind",
            "0.0.0.0",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let id = text(&out.stdout).trim().to_owned();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let out = Command::new("docker")
            .args(["port", &id, "8000/tcp"])
            .output()
            .unwrap();
        let port = text(&out.stdout)
            .lines()
            .find_map(|l| l.rsplit(':').next()?.trim().parse::<u16>().ok());
        if let Some(port) = port
            && std::net::TcpStream::connect_timeout(
                &SocketAddr::from(([127, 0, 0, 1], port)),
                Duration::from_secs(1),
            )
            .is_ok()
        {
            let out = Command::new("docker")
                .args([
                    "inspect",
                    "-f",
                    "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}",
                    &id,
                ])
                .output()
                .unwrap();
            let ip = text(&out.stdout)
                .split_whitespace()
                .find_map(|s| s.parse::<IpAddr>().ok())
                .expect("container address");
            return (port, ip);
        }
        assert!(Instant::now() < deadline, "published server did not start");
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[tokio::test]
async fn firewall_blocks_forwarded_private_and_metadata_traffic_but_not_the_internet() {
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

    let suffix = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
    let instance = format!("agfx{suffix}");
    let ns = format!("agt1ns{suffix}");
    let mut cleanup = Cleanup {
        instance: instance.clone(),
        ns: ns.clone(),
        firewall: false,
    };
    let nslog = setup_namespace(&ns, &suffix);
    let host = host_listener().await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = SandboxConfig::new(TOOL_IMAGE, data.path());
    cfg.runtime = agents_sandbox::test_runtime();
    cfg.instance = instance.clone();
    cfg.network = instance.clone();
    cfg.platform_port = host.port;
    let main_target: SocketAddr = format!("{NS_MAIN}:{NS_PORT}").parse().unwrap();
    let private_targets: Vec<String> = all_ns_addrs()
        .iter()
        .flat_map(|a| [tcp(a, NS_PORT), tcp(a, 80)])
        .collect();

    // ---- 1. No firewall --------------------------------------------------
    let unprotected = DockerToolSandbox::connect(cfg.clone()).unwrap();
    let status = unprotected.check_egress().await;
    let EgressStatus::Unavailable { reason } = &status else {
        panic!("without the firewall the probe must fail: {status:?}");
    };
    let metadata_entry = reason
        .split("; ")
        .find(|e| e.contains(&format!("{METADATA_TARGET} (")));
    assert!(
        metadata_entry.is_some_and(|e| e.ends_with(": connected")),
        "the reachable metadata listener must be reported connected: {reason}"
    );
    // Control: what an unfiltered egress sandbox reaches here.
    let control = DockerToolSandbox::connect(cfg.clone())
        .unwrap()
        .with_egress_probe(Arc::new(AssumeEgressIsolated));
    let session = control
        .start(
            &agent(data.path(), "gv3fx-ctl"),
            RunId::new(),
            NetworkMode::Egress,
        )
        .await
        .unwrap();
    let results = probe_from(&*session, &private_targets).await;
    for (t, r) in &results {
        assert_eq!(
            r, "open",
            "control: {t} must be reachable without the firewall"
        );
    }
    session.stop().await.unwrap();

    // ---- 2. Install (idempotent) and verify ---------------------------------
    let before_user4 = chain_rules(false, "DOCKER-USER");
    let before_input4 = chain_rules(false, "INPUT");
    let v6 = have_ip6tables();
    let before_user6 = v6.then(|| chain_rules(true, "DOCKER-USER"));
    let before_input6 = v6.then(|| chain_rules(true, "INPUT"));
    cleanup.firewall = true;
    for _ in 0..3 {
        let out = firewall(&instance, &["--dns", NS_DNS]);
        assert!(
            out.status.success(),
            "{}{}",
            text(&out.stdout),
            text(&out.stderr)
        );
    }
    let jump = format!("-i {instance} -j AGENTS-FWD-{instance}");
    assert_eq!(
        chain_rules(false, "DOCKER-USER").matches(&jump).count(),
        1,
        "one jump in DOCKER-USER after three installs"
    );
    let jump_in = format!("-i {instance} -j AGENTS-IN-{instance}");
    assert_eq!(chain_rules(false, "INPUT").matches(&jump_in).count(), 1);
    let out = firewall(&instance, &["--dns", NS_DNS, "--check"]);
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );

    // A restarted platform probes again (with private probe targets).
    let mut probing = cfg.clone();
    probing.egress_probe_targets = vec![
        main_target,
        format!("172.31.77.2:{NS_PORT}").parse().unwrap(),
    ];
    let sandbox = DockerToolSandbox::connect(probing.clone()).unwrap();
    let status = sandbox.check_egress().await;
    assert_eq!(status, EgressStatus::Available, "{status:?}");

    let published = published_server(&instance);
    let session = sandbox
        .start(
            &agent(data.path(), "gv3fx-web"),
            RunId::new(),
            NetworkMode::Egress,
        )
        .await
        .unwrap();

    // The Internet works: name resolution and a TCP connection.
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

    // The allowed private DNS server answers on port 53 only.
    let ns_before = nslog.len();
    let results = probe_from(&*session, &[udp(NS_DNS, 53)]).await;
    assert_eq!(
        results[0].1, "open",
        "the --dns server must stay reachable on 53"
    );

    // Nothing else private, link-local, CGNAT or on the host.
    let gateway = gateway_of(&instance);
    let mut blocked: Vec<String> = private_targets.clone();
    for a in all_ns_addrs() {
        blocked.push(udp(a, NS_PORT));
        if a != NS_DNS {
            blocked.push(udp(a, 53));
        }
    }
    // (DNS over TCP to the allowed server, port 53, is allowed too.)
    blocked.push(tcp(gateway, host.port));
    for ip in host_ipv4s() {
        blocked.push(tcp(ip, host.port));
        blocked.push(tcp(ip, published.0));
    }
    blocked.push(tcp(gateway, published.0));
    blocked.push(tcp(published.1, 8000));
    let ns_mark = nslog.len();
    let host_mark = host.accepted.load(Ordering::SeqCst);
    let results = probe_from(&*session, &blocked).await;
    let leaks: Vec<_> = results.iter().filter(|(_, r)| reached(r)).collect();
    assert!(
        leaks.is_empty(),
        "reachable through the firewall: {leaks:?}"
    );
    assert_eq!(
        nslog.since(ns_mark),
        Vec::<String>::new(),
        "nothing arrived in the private namespace"
    );
    assert_eq!(
        host.accepted.load(Ordering::SeqCst),
        host_mark,
        "nothing reached the host listener"
    );
    assert!(
        nslog
            .since(ns_before)
            .iter()
            .all(|l| l.starts_with("UDP 10.250.77.53 53")),
        "{:?}",
        nslog.since(ns_before)
    );
    session.stop().await.unwrap();

    // Containers on other networks are not affected.
    let out = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--label",
            &format!("{LABEL_INSTANCE}={instance}"),
            TOOL_IMAGE,
            "python3",
            "-c",
            &format!(
                "import socket; socket.create_connection(('{NS_MAIN}', {NS_PORT}), timeout=5).close(); print('ok')"
            ),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success() && text(&out.stdout).contains("ok"),
        "the default bridge must not be filtered: {}{}",
        text(&out.stdout),
        text(&out.stderr)
    );

    // ---- 3. A hole is noticed ------------------------------------------------
    sudo_ok(&[
        "iptables",
        "-w",
        "-D",
        &format!("AGENTS-FWD-{instance}"),
        "-d",
        "10.0.0.0/8",
        "-j",
        "REJECT",
        "--reject-with",
        "icmp-admin-prohibited",
    ]);
    let out = firewall(&instance, &["--dns", NS_DNS, "--check"]);
    assert!(
        !out.status.success(),
        "--check must notice the deleted rule"
    );
    let restarted = DockerToolSandbox::connect(probing.clone()).unwrap();
    let status = restarted.check_egress().await;
    let EgressStatus::Unavailable { reason } = &status else {
        panic!("the probe target {main_target} is reachable again: {status:?}");
    };
    assert!(reason.contains(&main_target.to_string()), "{reason}");
    let out = firewall(&instance, &["--dns", NS_DNS]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = firewall(&instance, &["--dns", NS_DNS, "--check"]);
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );

    // ---- 4. The rules survive a recreated egress network ---------------------
    let out = Command::new("docker")
        .args(["network", "rm", &instance])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let fresh = DockerToolSandbox::connect(probing.clone()).unwrap();
    assert_eq!(fresh.check_egress().await, EgressStatus::Available);
    let session = fresh
        .start(
            &agent(data.path(), "gv3fx-again"),
            RunId::new(),
            NetworkMode::Egress,
        )
        .await
        .unwrap();
    let ns_mark = nslog.len();
    let mut again = vec![tcp(METADATA_TARGET.ip(), 80), tcp(NS_MAIN, NS_PORT)];
    again.push(tcp(gateway_of(&instance), host.port));
    let results = probe_from(&*session, &again).await;
    assert!(results.iter().all(|(_, r)| !reached(r)), "{results:?}");
    assert!(nslog.since(ns_mark).is_empty());
    session.stop().await.unwrap();

    // ---- 5. Remove: the host is left as it was --------------------------------
    let out = firewall(&instance, &["--remove"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    cleanup.firewall = false;
    assert_eq!(chain_rules(false, "DOCKER-USER"), before_user4);
    assert_eq!(chain_rules(false, "INPUT"), before_input4);
    if v6 {
        assert_eq!(Some(chain_rules(true, "DOCKER-USER")), before_user6);
        assert_eq!(Some(chain_rules(true, "INPUT")), before_input6);
    }
    let saved = text(&sudo(&["iptables-save"]).stdout);
    assert!(!saved.contains(&format!("AGENTS-FWD-{instance}")));
    assert!(!saved.contains(&format!("AGENTS-IN-{instance}")));
    let out = firewall(&instance, &["--check"]);
    assert!(!out.status.success(), "--check fails after --remove");
}
