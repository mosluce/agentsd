//! gvisor-sandbox track R acceptance (independent tester, round 1):
//! network isolation under the configured runtime (task 2.4).
//!
//! - a sandbox without network reaches nothing outside itself: no IPv4,
//!   no IPv6, no DNS, no raw or packet sockets, not even a host service
//!   bound to all interfaces;
//! - an egress sandbox reaches the internet (including DNS) but not
//!   another egress sandbox (TCP or UDP, either direction), not a service
//!   on the host's loopback through any host address, and cannot open raw
//!   or packet sockets (no spoofing on the shared bridge).
//!
//! Inter-container and host checks need native Linux
//! (`scripts/test-linux.sh`); they are skipped on OrbStack, which does not
//! enforce `enable_icc=false` and forwards to the host loopback by design.

mod common;

use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Once};
use std::time::Duration;

use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxSession, Termination, ToolExecOutput, ToolSandbox,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{AssumeEgressIsolated, DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use common::{containers_of_run, docker, image_present, text};

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(90);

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
        let prefix = format!("gv2n{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-gv2n-{prefix}");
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

    async fn ip_of(&self, run: RunId) -> String {
        docker()
            .inspect_container(&containers_of_run(run)[0], None)
            .await
            .unwrap()
            .network_settings
            .and_then(|n| n.networks)
            .and_then(|n| n.get(&self.sandbox.config().network).cloned())
            .and_then(|n| n.ip_address)
            .filter(|ip| !ip.is_empty())
            .expect("an IP on the platform network")
    }

    async fn gateway(&self, run: RunId) -> Option<String> {
        docker()
            .inspect_container(&containers_of_run(run)[0], None)
            .await
            .ok()?
            .network_settings?
            .networks?
            .get(&self.sandbox.config().network)?
            .gateway
            .clone()
            .filter(|g| !g.is_empty())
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

/// Runs a Python program (stdin) in the sandbox.
async fn py(session: &dyn SandboxSession, program: &str) -> ToolExecOutput {
    let mut req = ExecRequest::new(["python3", "-"]);
    req.stdin = Some(program.as_bytes().to_vec());
    session.exec(req, EXEC_TIMEOUT).await.unwrap()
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

async fn on_orbstack() -> bool {
    engine_os().await.contains("OrbStack")
}

fn host_has_internet() -> bool {
    let addr: SocketAddr = "1.1.1.1:443".parse().unwrap();
    TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok()
}

/// IPv4 addresses of this host (native Linux: every interface, including
/// the Docker bridges' gateways).
fn host_ipv4_addrs() -> Vec<String> {
    let out = Command::new("hostname").arg("-I").output();
    let mut addrs: Vec<String> = out
        .map(|o| text(&o.stdout))
        .unwrap_or_default()
        .split_whitespace()
        .filter(|a| !a.contains(':'))
        .map(str::to_owned)
        .collect();
    addrs.push("172.17.0.1".to_owned());
    addrs.sort();
    addrs.dedup();
    addrs
}

/// Probes run inside the sandbox; each prints `<name>=<result>`, where the
/// result is `ok` when the attempt succeeded.
const PROBES: &str = r#"
import socket, sys

def attempt(name, fn):
    try:
        r = fn()
        print(f"{name}=ok {r if r is not None else ''}".strip())
    except Exception as e:
        print(f"{name}=fail {type(e).__name__}")
    sys.stdout.flush()

def tcp(host, port, fam=socket.AF_INET):
    s = socket.socket(fam, socket.SOCK_STREAM)
    s.settimeout(3)
    s.connect((host, port))
    s.close()

def udp_dns(host, fam=socket.AF_INET):
    # A DNS query for example.com (A); success only if an answer arrives.
    q = bytes.fromhex("abcd01000001000000000000076578616d706c6503636f6d0000010001")
    s = socket.socket(fam, socket.SOCK_DGRAM)
    s.settimeout(3)
    s.sendto(q, (host, 53))
    return len(s.recv(512))

def raw_icmp():
    socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_ICMP).close()

def raw_tcp():
    socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_TCP).close()

def raw6():
    socket.socket(socket.AF_INET6, socket.SOCK_RAW, socket.IPPROTO_ICMPV6).close()

def packet():
    socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3)).close()

def resolve():
    return socket.getaddrinfo("example.com", 443)[0][4][0]

attempt("tcp4", lambda: tcp("1.1.1.1", 443))
attempt("tcp4b", lambda: tcp("8.8.8.8", 53))
attempt("tcp6", lambda: tcp("2606:4700:4700::1111", 443, socket.AF_INET6))
attempt("udp4", lambda: udp_dns("8.8.8.8"))
attempt("udp6", lambda: udp_dns("2001:4860:4860::8888", socket.AF_INET6))
attempt("dns", resolve)
attempt("raw_icmp", raw_icmp)
attempt("raw_tcp", raw_tcp)
attempt("raw6", raw6)
attempt("packet", packet)
"#;

fn probe_results(stdout: &str) -> std::collections::HashMap<String, String> {
    stdout
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// No network: every way out fails, including IPv6, raw and packet
/// sockets, and a direct UDP DNS query; only loopback exists.
#[tokio::test]
async fn no_network_sandbox_has_no_way_out() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("none");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let res = probe_results(&ok(&py(&*session, PROBES).await));
    assert_eq!(res.len(), 10, "{res:?}");
    for (name, r) in &res {
        assert!(
            r.starts_with("fail"),
            "{name} succeeded without network: {r}"
        );
    }
    // Interfaces as the sandbox's own stack sees them.
    let names = ok(&py(
        &*session,
        "import socket\nprint(' '.join(sorted(n for _, n in socket.if_nameindex())))",
    )
    .await);
    assert_eq!(names.trim(), "lo");
    session.stop().await.unwrap();
}

/// Egress: outside reachable, DNS works; raw and packet sockets are still
/// refused (no capabilities), so the sandbox cannot spoof traffic on the
/// shared bridge.
#[tokio::test]
async fn egress_reaches_outside_but_gets_no_raw_sockets() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("egress");
    let (_run, session) = h.start(&a, NetworkMode::Egress).await;
    let res = probe_results(&ok(&py(&*session, PROBES).await));
    for name in ["raw_icmp", "raw_tcp", "raw6", "packet"] {
        assert!(
            res.get(name).is_some_and(|r| r.starts_with("fail")),
            "{name}: {res:?}"
        );
    }
    if host_has_internet() {
        for name in ["tcp4", "dns"] {
            assert!(
                res.get(name).is_some_and(|r| r.starts_with("ok")),
                "{name}: {res:?}"
            );
        }
        let out = sh(
            &*session,
            "curl -sS -m 20 -o /dev/null -w '%{http_code}' https://example.com",
        )
        .await;
        assert_eq!(ok(&out), "200");
    } else {
        eprintln!("no internet on the host: only the refusals were checked");
    }
    session.stop().await.unwrap();
}

/// Two egress sandboxes cannot talk to each other in either direction,
/// over TCP or UDP; a sandbox without network cannot reach either.
#[tokio::test]
async fn egress_sandboxes_are_isolated_from_each_other_tcp_and_udp() {
    if common::skip_without_docker() {
        return;
    }
    if on_orbstack().await {
        eprintln!("SKIPPED: OrbStack does not enforce enable_icc=false");
        return;
    }
    let h = Harness::new();
    let (a, b, c) = (h.agent("a"), h.agent("b"), h.agent("c"));
    let (run_a, sa) = h.start(&a, NetworkMode::Egress).await;
    let (run_b, sb) = h.start(&b, NetworkMode::Egress).await;
    let (_run_c, sc) = h.start(&c, NetworkMode::None).await;
    // Each egress sandbox serves TCP 8080 and a UDP echo on 9090.
    let server = "mkdir -p /tmp/www && echo secret-$0 > /tmp/www/index.html && \
        (python3 -m http.server 8080 -d /tmp/www >/dev/null 2>&1 &) && \
        (python3 -c 'import socket\ns=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)\n\
s.bind((\"0.0.0.0\",9090))\nwhile True:\n    d,a=s.recvfrom(100)\n    s.sendto(b\"echo:\"+d,a)' \
         >/dev/null 2>&1 &) && \
        for i in $(seq 1 50); do curl -s -m 1 http://127.0.0.1:8080/ && exit 0; sleep 0.2; done; exit 1";
    let req = ExecRequest::new(["sh", "-c", server, "a"]);
    assert_eq!(ok(&sa.exec(req, EXEC_TIMEOUT).await.unwrap()), "secret-a\n");
    let req = ExecRequest::new(["sh", "-c", server, "b"]);
    assert_eq!(ok(&sb.exec(req, EXEC_TIMEOUT).await.unwrap()), "secret-b\n");
    // Positive control for the UDP server, from inside its own sandbox.
    let udp_probe = |ip: &str| {
        format!(
            "import socket\ns=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)\ns.settimeout(3)\n\
try:\n    s.sendto(b'hi',('{ip}',9090))\n    print(s.recv(100).decode())\nexcept Exception as e:\n    \
print('blocked')\n"
        )
    };
    assert_eq!(
        ok(&py(&*sb, &udp_probe("127.0.0.1")).await).trim(),
        "echo:hi"
    );

    let ip_a = h.ip_of(run_a).await;
    let ip_b = h.ip_of(run_b).await;
    for (from, label, to) in [
        (&sa, "a", &ip_b),
        (&sb, "b", &ip_a),
        (&sc, "c", &ip_a),
        (&sc, "c", &ip_b),
    ] {
        let out = sh(
            &**from,
            &format!("curl -s -m 3 http://{to}:8080/ || echo blocked"),
        )
        .await;
        assert_eq!(
            text(&out.stdout).trim(),
            "blocked",
            "{label} reached {to} over TCP"
        );
        let out = ok(&py(&**from, &udp_probe(to)).await);
        assert_eq!(out.trim(), "blocked", "{label} reached {to} over UDP");
    }
    // Positive control in a later exec: the servers outlived the exec that
    // started them and answer on their own bridge address, so "blocked"
    // above was the network, not a dead server.
    let out = sh(&*sb, &format!("curl -s -m 3 http://{ip_b}:8080/")).await;
    assert_eq!(ok(&out), "secret-b\n");
    assert_eq!(ok(&py(&*sa, &udp_probe(&ip_a)).await).trim(), "echo:hi");
    sa.stop().await.unwrap();
    sb.stop().await.unwrap();
    sc.stop().await.unwrap();
}

/// A service on the host's loopback (where the platform's web listener is
/// bound by default) is unreachable from an egress sandbox through any
/// host address: the network's gateway, the default bridge's gateway, the
/// host's own interface addresses, or loopback.
#[tokio::test]
async fn egress_cannot_reach_a_loopback_host_service_through_any_host_address() {
    if common::skip_without_docker() {
        return;
    }
    if on_orbstack().await || !cfg!(target_os = "linux") {
        eprintln!("SKIPPED: needs the engine on this host (native Linux)");
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let h = Harness::new();
    let a = h.agent("hostprobe");
    let (run, session) = h.start(&a, NetworkMode::Egress).await;
    let mut targets = host_ipv4_addrs();
    targets.push("127.0.0.1".to_owned());
    if let Some(gw) = h.gateway(run).await {
        targets.push(gw);
    }
    let script = format!(
        "for host in {}; do curl -s -m 2 -o /dev/null http://$host:{port}/ && echo reached-$host; done; echo end",
        targets.join(" ")
    );
    let out = sh(&*session, &script).await;
    assert_eq!(text(&out.stdout), "end\n", "targets {targets:?}");
    assert!(
        listener.accept().is_err(),
        "the host listener got a connection"
    );
    session.stop().await.unwrap();
}

/// Even a host service listening on every interface (worse than the
/// platform's default) is unreachable from a sandbox without network,
/// over TCP and UDP.
#[tokio::test]
async fn no_network_sandbox_cannot_reach_a_host_service_on_all_interfaces() {
    if common::skip_without_docker() {
        return;
    }
    if on_orbstack().await || !cfg!(target_os = "linux") {
        eprintln!("SKIPPED: needs the engine on this host (native Linux)");
        return;
    }
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let udp = UdpSocket::bind("0.0.0.0:0").unwrap();
    let uport = udp.local_addr().unwrap().port();
    udp.set_nonblocking(true).unwrap();
    // Positive control: the listener is reachable from the host itself.
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());
    let _ = listener.accept();

    let h = Harness::new();
    let a = h.agent("nonehost");
    let (_run, session) = h.start(&a, NetworkMode::None).await;
    let targets = host_ipv4_addrs();
    let program = format!(
        "import socket\nfor h in {targets:?}:\n    s=socket.socket()\n    s.settimeout(2)\n    \
try:\n        s.connect((h,{port}))\n        print('reached', h)\n    except Exception:\n        pass\n    \
u=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)\n    \
try:\n        u.sendto(b'x',(h,{uport}))\n    except Exception:\n        pass\nprint('end')\n"
    );
    let out = ok(&py(&*session, &program).await);
    assert_eq!(out, "end\n", "targets {targets:?}");
    assert!(
        listener.accept().is_err(),
        "the host TCP listener got a connection"
    );
    let mut buf = [0u8; 16];
    assert!(
        udp.recv_from(&mut buf).is_err(),
        "the host UDP socket got a datagram"
    );
    session.stop().await.unwrap();
}
