//! gvisor-sandbox task 4.4 / design D7 acceptance (independent tester,
//! round 2): attacks on `scripts/egress-firewall.sh` together with the
//! daemon probe, with real traffic.
//!
//! Native Linux only, with `AGENTS_TEST_EGRESS_FIREWALL=1` (set by
//! `scripts/test-linux.sh`) and passwordless `sudo`. Every test uses its own
//! network / interface name and removes its rules (and anything else it
//! added) when it ends, also on failure, so the VM is left as found.
//!
//! 1. A network name longer than an interface name: the script targets
//!    Docker's `br-<id>` interface, the probe passes; when the network is
//!    recreated (new id, new interface without rules) the re-probe must
//!    disable egress, and `--check` must notice.
//! 2. With the firewall, UDP to the host (gateway, every host IPv4,
//!    broadcast) and TCP to the bridge's IPv6 link-local address do not
//!    reach the host; UDP did without the firewall (control).
//! 3. A network recreated by someone else with Docker's defaults (a `br-…`
//!    interface the rules do not match) after the probe passed: an egress
//!    sandbox must still not reach the host.
//! 4. `--check` must not report OK when an earlier rule accepts the
//!    bridge's traffic before the jump to the platform's chains.
//! 5. Modes and failures: `--remove` is idempotent, `--check` reports
//!    missing rules with exit 1, a non-root run is refused, and a malformed
//!    `--dns` leaves no partial rules behind.
//!
//! The runtime is `AGENTS_TEST_RUNTIME` (runsc and runc).

mod common;

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_core::sandbox::{EgressStatus, ExecRequest, NetworkMode, SandboxSession, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{AssumeEgressIsolated, DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use common::{containers_of_run, docker, image_present, text};

const TOOL_IMAGE: &str = "agents-tools:dev";
const FIREWALL_ENV: &str = "AGENTS_TEST_EGRESS_FIREWALL";
const EXEC_TIMEOUT: Duration = Duration::from_secs(120);

fn enabled() -> bool {
    if std::env::var(FIREWALL_ENV).ok().as_deref() != Some("1") {
        eprintln!(
            "SKIPPED: set {FIREWALL_ENV}=1 on a native Linux engine with sudo (scripts/test-linux.sh)"
        );
        return false;
    }
    assert!(image_present(TOOL_IMAGE), "{TOOL_IMAGE} is required");
    assert!(
        sudo(&["true"]).status.success(),
        "passwordless sudo is required"
    );
    true
}

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/egress-firewall.sh")
}

fn sudo(args: &[&str]) -> Output {
    Command::new("sudo").arg("-n").args(args).output().unwrap()
}

fn fw(args: &[&str]) -> Output {
    let script = script();
    let mut all = vec![script.to_str().unwrap()];
    all.extend_from_slice(args);
    sudo(&all)
}

fn ok(out: &Output) -> String {
    let s = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{s}");
    s
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

fn rules(v6: bool, chain: &str) -> String {
    let tool = if v6 { "ip6tables" } else { "iptables" };
    text(&sudo(&[tool, "-w", "-S", chain]).stdout)
}

fn have_ip6tables() -> bool {
    sudo(&["ip6tables", "-w", "-S", "INPUT"]).status.success()
}

fn rm_instance(instance: &str) {
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={LABEL_INSTANCE}={instance}"),
        ])
        .output();
    if let Ok(out) = out {
        for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
            let _ = Command::new("docker").args(["rm", "-f", id]).output();
        }
    }
}

/// An iptables rule the test added: (IPv6, arguments after `-D`).
type ExtraRule = (bool, Vec<String>);

/// Removes containers, the network, the script's rules for every listed
/// interface and any extra iptables rules (`(v6, args to -D)`).
struct Cleanup {
    instance: String,
    network: String,
    interfaces: Mutex<Vec<String>>,
    extra_rules: Mutex<Vec<ExtraRule>>,
}

impl Cleanup {
    fn new(instance: &str, network: &str) -> Self {
        Self {
            instance: instance.to_owned(),
            network: network.to_owned(),
            interfaces: Mutex::default(),
            extra_rules: Mutex::default(),
        }
    }
    fn interface(&self, iface: &str) {
        self.interfaces.lock().unwrap().push(iface.to_owned());
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        rm_instance(&self.instance);
        for (v6, rule) in self.extra_rules.lock().unwrap().iter() {
            let tool = if *v6 { "ip6tables" } else { "iptables" };
            let mut args = vec![tool, "-w", "-D"];
            args.extend(rule.iter().map(String::as_str));
            for _ in 0..5 {
                if !sudo(&args).status.success() {
                    break;
                }
            }
        }
        for iface in self.interfaces.lock().unwrap().iter() {
            let _ = fw(&["--interface", iface, "--remove"]);
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

fn config(instance: &str, network: &str, data: &Path, port: u16) -> SandboxConfig {
    let mut c = SandboxConfig::new(TOOL_IMAGE, data);
    c.runtime = agents_sandbox::test_runtime();
    c.instance = instance.to_owned();
    c.network = network.to_owned();
    c.platform_port = port;
    c
}

fn agent(data: &Path, name: &str) -> AgentSpec {
    let mut a = agent_spec(name);
    a.workspace_dir = data.join("agents").join(name).join("workspace");
    a
}

async fn network_mode_of(run: RunId) -> String {
    let ids = containers_of_run(run);
    assert_eq!(ids.len(), 1, "one container per run: {ids:?}");
    docker()
        .inspect_container(&ids[0], None)
        .await
        .unwrap()
        .host_config
        .and_then(|h| h.network_mode)
        .unwrap_or_default()
}

fn inspect(network: &str, format: &str) -> String {
    let out = Command::new("docker")
        .args(["network", "inspect", "-f", format, network])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout).trim().to_owned()
}

fn gateway_of(network: &str) -> IpAddr {
    inspect(network, "{{range .IPAM.Config}}{{.Gateway}} {{end}}")
        .split_whitespace()
        .filter_map(|g| g.parse::<IpAddr>().ok())
        .find(IpAddr::is_ipv4)
        .expect("an IPv4 gateway")
}

/// The host interface of a bridge network.
fn interface_of(network: &str) -> String {
    let named = inspect(
        network,
        "{{index .Options \"com.docker.network.bridge.name\"}}",
    );
    if !named.is_empty() && named != "<no value>" {
        return named;
    }
    format!("br-{}", &inspect(network, "{{.Id}}")[..12])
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

/// The IPv6 link-local address of `iface`, if any.
fn link_local_of(iface: &str) -> Option<String> {
    let out = Command::new("ip")
        .args(["-6", "-o", "addr", "show", "dev", iface])
        .output()
        .ok()?;
    text(&out.stdout).lines().find_map(|l| {
        let mut w = l.split_whitespace();
        w.find(|x| *x == "inet6")?;
        let a = w.next()?.split('/').next()?.to_owned();
        a.starts_with("fe80:").then_some(a)
    })
}

/// TCP (IPv4 and IPv6) and UDP listeners on every host address; counts
/// TCP accepts and records every UDP payload.
struct HostListeners {
    port: u16,
    tcp_accepted: Arc<AtomicUsize>,
    udp_payloads: Arc<Mutex<HashSet<String>>>,
}

async fn host_listeners() -> HostListeners {
    // One port free for TCP (dual-stack `[::]`, IPv4 as mapped addresses;
    // IPv4 only when the host has no IPv6) and UDP v4.
    for _ in 0..50 {
        let tcp = match tokio::net::TcpListener::bind("[::]:0").await {
            Ok(l) => l,
            Err(_) => tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap(),
        };
        let port = tcp.local_addr().unwrap().port();
        let Ok(udp) = tokio::net::UdpSocket::bind(format!("0.0.0.0:{port}")).await else {
            continue;
        };
        let tcp_accepted = Arc::new(AtomicUsize::new(0));
        let udp_payloads = Arc::new(Mutex::new(HashSet::new()));
        let count = tcp_accepted.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = tcp.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                drop(sock);
            }
        });
        let payloads = udp_payloads.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((n, peer)) = udp.recv_from(&mut buf).await {
                payloads
                    .lock()
                    .unwrap()
                    .insert(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = udp.send_to(&buf[..n], peer).await;
            }
        });
        return HostListeners {
            port,
            tcp_accepted,
            udp_payloads,
        };
    }
    panic!("no free port for the host listeners");
}

/// Targets `proto|host|port` (proto `tcp`, `udp`, `udpb` = UDP broadcast);
/// UDP sends the whole target as the payload. Results: `open`, `refused`,
/// `timeout`, `error:<errno>`.
const CONNECT: &str = r#"
import errno, socket, sys
for t in sys.argv[1:]:
    proto, h, p = t.split('|')
    fam = socket.AF_INET6 if ':' in h else socket.AF_INET
    try:
        if proto == 'tcp':
            s = socket.socket(fam)
            s.settimeout(3)
            s.connect((h, int(p))); r = 'open'
        else:
            s = socket.socket(fam, socket.SOCK_DGRAM)
            if proto == 'udpb':
                s.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
            s.settimeout(3)
            s.sendto(t.encode(), (h, int(p)))
            d, _ = s.recvfrom(512)
            r = 'open'
        s.close()
    except ConnectionRefusedError: r = 'refused'
    except socket.timeout: r = 'timeout'
    except OSError as e: r = 'error:' + errno.errorcode.get(e.errno, str(e.errno))
    print(t, r, flush=True)
"#;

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
            let (t, r) = l.rsplit_once(' ')?;
            Some((t.to_owned(), r.to_owned()))
        })
        .collect();
    assert_eq!(results.len(), targets.len(), "{stdout}");
    results
}

fn reached(r: &str) -> bool {
    r == "open" || r == "refused"
}

/// 1. A long network name: Docker's `br-<id>` interface. Probe passes with
///    the firewall; after the network is recreated the old rules no longer
///    apply, so the re-probe must disable egress and `--check` must fail.
#[tokio::test]
async fn long_network_name_fails_closed_after_the_network_is_recreated() {
    if !enabled() {
        return;
    }
    let sfx = suffix();
    let instance = format!("agr2long{sfx}");
    let network = format!("agents-r2-long-net-{sfx}");
    assert!(network.len() > 15);
    let cleanup = Cleanup::new(&instance, &network);
    let host = host_listeners().await;
    let data = tempfile::tempdir().unwrap();
    let cfg = config(&instance, &network, data.path(), host.port);

    // Without rules: unavailable (also creates the network).
    let first = DockerToolSandbox::connect(cfg.clone()).unwrap();
    assert!(
        first.check_egress().await.is_unavailable(),
        "control: no firewall yet"
    );
    let old_iface = interface_of(&network);
    assert!(old_iface.starts_with("br-"), "{old_iface}");
    cleanup.interface(&old_iface);

    let out = ok(&fw(&["--network", &network]));
    assert!(out.contains(&old_iface), "{out}");
    ok(&fw(&["--network", &network, "--check"]));

    // A restarted platform: the probe passes.
    let sandbox = DockerToolSandbox::connect(cfg.clone()).unwrap();
    let status = sandbox.check_egress().await;
    assert_eq!(
        status,
        EgressStatus::Available,
        "with the firewall on {old_iface}"
    );

    // The network goes away (nothing attached) and the platform recreates
    // it at the next egress start.
    let out = Command::new("docker")
        .args(["network", "rm", &network])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let agent = agent(data.path(), "gv3r2-long");
    let mut mode = None;
    let mut errors = Vec::new();
    for _ in 0..2 {
        let run = RunId::new();
        match sandbox.start(&agent, run, NetworkMode::Egress).await {
            Ok(session) => {
                mode = Some(network_mode_of(run).await);
                if mode.as_deref() != Some("none") {
                    // Show what such a sandbox reaches.
                    let gw = gateway_of(&network);
                    let r = probe_from(&*session, &[format!("tcp|{gw}|{}", host.port)]).await;
                    eprintln!("sandbox on the recreated network: {r:?}");
                }
                session.stop().await.unwrap();
                break;
            }
            Err(e) => errors.push(e.to_string()),
        }
    }
    let new_iface = interface_of(&network);
    cleanup.interface(&new_iface);
    assert_ne!(new_iface, old_iface, "a recreated network has a new id");
    assert_eq!(
        mode.as_deref(),
        Some("none"),
        "the rules are for {old_iface}, the recreated network is {new_iface}: egress must be \
         disabled; start errors: {errors:?}"
    );
    assert!(sandbox.egress_status().is_unavailable());
    let out = fw(&["--network", &network, "--check"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "--check must report the recreated network unprotected: {}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
}

/// 2. UDP to every host address (and broadcast) and TCP to the bridge's
///    IPv6 link-local address must not reach the host.
#[tokio::test]
async fn firewall_blocks_udp_broadcast_and_link_local_ipv6_to_the_host() {
    if !enabled() {
        return;
    }
    let instance = format!("agr2u{}", suffix());
    let cleanup = Cleanup::new(&instance, &instance);
    cleanup.interface(&instance);
    let host = host_listeners().await;
    let data = tempfile::tempdir().unwrap();
    let cfg = config(&instance, &instance, data.path(), host.port);
    let sandbox = DockerToolSandbox::connect(cfg)
        .unwrap()
        .with_egress_probe(Arc::new(AssumeEgressIsolated));
    let agent = agent(data.path(), "gv3r2-udp");

    // The UDP payload is the target itself.
    let targets = || -> Vec<String> {
        let gw = gateway_of(&instance);
        let mut t: Vec<String> = std::iter::once(gw)
            .chain(host_ipv4s())
            .map(|ip| format!("udp|{ip}|{}", host.port))
            .collect();
        t.push(format!("udpb|255.255.255.255|{}", host.port));
        t
    };

    // Control without the firewall: UDP reaches the host.
    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::Egress)
        .await
        .unwrap();
    let control_targets = targets();
    let results = probe_from(&*session, &control_targets).await;
    session.stop().await.unwrap();
    let gw_target = &control_targets[0];
    assert!(
        host.udp_payloads.lock().unwrap().contains(gw_target),
        "control: UDP to the gateway reaches the host without the firewall: {results:?}"
    );
    host.udp_payloads.lock().unwrap().clear();

    ok(&fw(&["--network", &instance]));
    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::Egress)
        .await
        .unwrap();
    let mut after = targets();
    let ll = link_local_of(&instance);
    if let Some(ll) = &ll {
        after.push(format!("tcp|{ll}%eth0|{}", host.port));
    }
    let tcp_before = host.tcp_accepted.load(Ordering::SeqCst);
    let results = probe_from(&*session, &after).await;
    session.stop().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let leaked: Vec<String> = host.udp_payloads.lock().unwrap().iter().cloned().collect();
    assert!(
        leaked.is_empty(),
        "UDP from an egress sandbox reached the host despite the firewall: {leaked:?} \
         (results {results:?})"
    );
    for (t, r) in &results {
        assert!(!reached(r), "{t} reached the host: {r}");
    }
    assert_eq!(
        host.tcp_accepted.load(Ordering::SeqCst),
        tcp_before,
        "TCP over IPv6 link-local reached the host ({ll:?}): {results:?}"
    );
}

/// 3. After the probe passed, someone replaces the egress network with a
///    Docker-default one (interface `br-…`, not matched by the rules). An
///    egress sandbox must not reach the host through it.
#[tokio::test]
async fn foreign_recreated_network_does_not_open_the_host() {
    if !enabled() {
        return;
    }
    let instance = format!("agr2f{}", suffix());
    let cleanup = Cleanup::new(&instance, &instance);
    cleanup.interface(&instance);
    let host = host_listeners().await;
    let data = tempfile::tempdir().unwrap();
    let cfg = config(&instance, &instance, data.path(), host.port);
    ok(&fw(&["--network", &instance]));
    let sandbox = DockerToolSandbox::connect(cfg).unwrap();
    assert_eq!(
        sandbox.check_egress().await,
        EgressStatus::Available,
        "the probe passes with the firewall"
    );
    let agent = agent(data.path(), "gv3r2-foreign");

    // Control: through the platform's network the host is blocked.
    let run = RunId::new();
    let session = sandbox
        .start(&agent, run, NetworkMode::Egress)
        .await
        .unwrap();
    assert_eq!(network_mode_of(run).await, instance);
    let gw = gateway_of(&instance);
    let r = probe_from(&*session, &[format!("tcp|{gw}|{}", host.port)]).await;
    session.stop().await.unwrap();
    assert!(!reached(&r[0].1), "control: {r:?}");

    // Replaced with Docker's defaults.
    let out = Command::new("docker")
        .args(["network", "rm", &instance])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = Command::new("docker")
        .args(["network", "create", &instance])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let foreign_iface = interface_of(&instance);
    assert_ne!(
        foreign_iface, instance,
        "precondition: Docker's default name"
    );

    let before = host.tcp_accepted.load(Ordering::SeqCst);
    let run = RunId::new();
    let Ok(session) = sandbox.start(&agent, run, NetworkMode::Egress).await else {
        return; // refusing is safe
    };
    let mode = network_mode_of(run).await;
    if mode == "none" {
        session.stop().await.unwrap();
        return;
    }
    let gw = gateway_of(&instance);
    let mut targets = vec![format!("tcp|{gw}|{}", host.port)];
    targets.extend(
        host_ipv4s()
            .into_iter()
            .map(|ip| format!("tcp|{ip}|{}", host.port)),
    );
    let r = probe_from(&*session, &targets).await;
    session.stop().await.unwrap();
    let reached_any: Vec<_> = r.iter().filter(|(_, res)| reached(res)).collect();
    assert!(
        reached_any.is_empty() && host.tcp_accepted.load(Ordering::SeqCst) == before,
        "an egress sandbox on the replaced network ({foreign_iface}, never probed) reached the \
         host: {reached_any:?}"
    );
}

/// 4. `--check` must not call the firewall installed when an earlier rule
///    accepts the bridge's traffic before the jump to the platform's chain.
#[tokio::test]
async fn check_notices_rules_that_bypass_the_platform_chains() {
    if !enabled() {
        return;
    }
    let iface = format!("agr2c{}", suffix());
    let cleanup = Cleanup::new(&iface, &iface);
    cleanup.interface(&iface);
    ok(&fw(&["--interface", &iface]));
    ok(&fw(&["--interface", &iface, "--check"]));

    for chain in ["DOCKER-USER", "INPUT"] {
        let rule: Vec<String> = [chain, "-i", &iface, "-j", "ACCEPT"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        cleanup.extra_rules.lock().unwrap().push((false, rule));
        let out = sudo(&[
            "iptables", "-w", "-I", chain, "1", "-i", &iface, "-j", "ACCEPT",
        ]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let check = fw(&["--interface", &iface, "--check"]);
        let _ = sudo(&["iptables", "-w", "-D", chain, "-i", &iface, "-j", "ACCEPT"]);
        assert_eq!(
            check.status.code(),
            Some(1),
            "--check reported OK although `-I {chain} 1 -i {iface} -j ACCEPT` lets every \
             packet of the bridge bypass the firewall: {}{}",
            text(&check.stdout),
            text(&check.stderr)
        );
    }
}

/// 5. Modes, exit codes, failure atomicity.
#[tokio::test]
async fn modes_exit_codes_and_failed_installs_leave_nothing() {
    if !enabled() {
        return;
    }
    let iface = format!("agr2m{}", suffix());
    let cleanup = Cleanup::new(&iface, &iface);
    cleanup.interface(&iface);
    let v6 = have_ip6tables();

    // Not root: refused, nothing done.
    let out = Command::new(script())
        .args(["--interface", &iface])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("root"), "{}", text(&out.stderr));

    // Never installed: --check is 1, --remove succeeds (twice).
    let out = fw(&["--interface", &iface, "--check"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    ok(&fw(&["--interface", &iface, "--remove"]));
    ok(&fw(&["--interface", &iface, "--remove"]));

    // Unknown arguments and invalid interface names: usage error.
    let out = fw(&["--interface", &iface, "--bogus"]);
    assert_eq!(out.status.code(), Some(2));
    let out = fw(&["--interface", "bad name!"]);
    assert_eq!(out.status.code(), Some(2));
    let out = fw(&["--interface", "agents+"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "an iptables wildcard interface must be refused"
    );

    // A malformed --dns makes the install fail without leaving a half
    // installed firewall behind.
    for bad in ["not-an-ip", "1.2.3.4 -j ACCEPT"] {
        let out = fw(&["--interface", &iface, "--dns", bad]);
        assert!(!out.status.success(), "--dns {bad:?} must be refused");
        for fam in std::iter::once(false).chain(v6.then_some(true)) {
            let user = rules(fam, "DOCKER-USER") + &rules(fam, "FORWARD");
            let input = rules(fam, "INPUT");
            assert!(
                !user.contains(&iface) && !input.contains(&iface),
                "--dns {bad:?} (v6 {fam}) left jumps behind: {user}{input}"
            );
            let tool = if fam { "ip6tables" } else { "iptables" };
            assert!(
                !sudo(&[tool, "-w", "-S", &format!("AGENTS-FWD-{iface}")])
                    .status
                    .success(),
                "--dns {bad:?} (v6 {fam}) left the chain behind"
            );
        }
    }

    // Install then remove: no trace of the interface left (other tests run
    // concurrently, so only this interface's lines are looked at).
    ok(&fw(&["--interface", &iface]));
    ok(&fw(&["--interface", &iface, "--check"]));
    ok(&fw(&["--interface", &iface, "--remove"]));
    for fam in std::iter::once(false).chain(v6.then_some(true)) {
        for chain in ["DOCKER-USER", "FORWARD", "INPUT"] {
            let r = rules(fam, chain);
            assert!(!r.contains(&iface), "v6 {fam} {chain}: {r}");
        }
    }
    let out = fw(&["--interface", &iface, "--check"]);
    assert_eq!(out.status.code(), Some(1));
    drop(cleanup);
}
