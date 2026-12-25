//! gvisor-sandbox track R acceptance (independent tester, round 2):
//! network isolation under the configured runtime (task 2.4), angles round
//! 1 did not cover:
//!
//! - a sandbox without network has no route anywhere and cannot reach the
//!   engine's embedded DNS (`127.0.0.11`), a link-local metadata address or
//!   a `host.docker.internal` name;
//! - an egress sandbox cannot reach a host service bound to the host's
//!   IPv6 loopback or IPv4 loopback through IPv6 / IPv4-mapped addresses,
//!   the host's IPv6 interface addresses or `host.docker.internal`;
//! - an egress sandbox cannot reach a *no-network* sandbox's listener.
//!
//! Host checks need native Linux (`scripts/test-linux.sh`); they are
//! skipped on a VM engine (OrbStack, Docker Desktop).

mod common;

use std::net::{TcpListener, UdpSocket};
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
use common::{docker, image_present, text};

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
        let prefix = format!("gv2nr{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-gv2nr-{prefix}");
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

    async fn start(&self, agent: &AgentSpec, net: NetworkMode) -> Box<dyn SandboxSession> {
        self.sandbox.start(agent, RunId::new(), net).await.unwrap()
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

async fn native_linux_engine() -> bool {
    let os = docker()
        .info()
        .await
        .ok()
        .and_then(|i| i.operating_system)
        .unwrap_or_default();
    cfg!(target_os = "linux") && !os.contains("OrbStack") && !os.contains("Docker Desktop")
}

/// The host's IPv4 addresses (every interface, including the Docker
/// bridges' gateways).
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

/// The host's IPv6 addresses (all interfaces, all scopes, but loopback),
/// from `/proc/net/if_inet6`.
fn host_ipv6_addrs() -> Vec<String> {
    let table = std::fs::read_to_string("/proc/net/if_inet6").unwrap_or_default();
    table
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let hex = f.first()?;
            if hex.len() != 32 {
                return None;
            }
            let groups: Vec<String> = (0..8).map(|i| hex[i * 4..i * 4 + 4].to_owned()).collect();
            let addr: std::net::Ipv6Addr = groups.join(":").parse().ok()?;
            if addr.is_loopback() {
                return None;
            }
            Some(addr.to_string())
        })
        .collect()
}

/// Python probe: for every `(name, family, host, port)` try a TCP connect
/// and print `<name>=ok` or `<name>=fail`.
fn tcp_probe(targets: &[(String, &str, String, u16)]) -> String {
    let mut program = String::from(
        "import socket, sys\n\
def tcp(fam, host, port):\n    \
    s = socket.socket(fam, socket.SOCK_STREAM)\n    \
    s.settimeout(3)\n    \
    s.connect((host, port))\n    \
    s.close()\n\
def attempt(name, fam, host, port):\n    \
    try:\n        \
        tcp(fam, host, port)\n        \
        print(name + '=ok')\n    \
    except Exception as e:\n        \
        print(name + '=fail ' + type(e).__name__)\n    \
    sys.stdout.flush()\n",
    );
    for (name, fam, host, port) in targets {
        program.push_str(&format!(
            "attempt({name:?}, socket.{fam}, {host:?}, {port})\n"
        ));
    }
    program
}

fn reached(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter(|l| l.ends_with("=ok"))
        .collect::<Vec<_>>()
}

/// No network: the routing tables are empty, and neither the engine's
/// embedded DNS, a link-local (cloud metadata) address, the default
/// bridge's gateway nor `host.docker.internal` is reachable.
#[tokio::test]
async fn no_network_sandbox_has_no_routes_and_no_engine_services() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("noroute");
    let session = h.start(&a, NetworkMode::None).await;
    // No route over any interface but loopback (IPv4 and IPv6; the files
    // may be missing altogether).
    let routes = ok(&sh(
        &*session,
        "tail -n +2 /proc/net/route 2>/dev/null | awk '$1 != \"lo\"'; echo ==; \
         grep -v ' lo$' /proc/net/ipv6_route 2>/dev/null; echo ==",
    )
    .await);
    assert_eq!(
        routes, "==\n==\n",
        "routes in a no-network sandbox: {routes}"
    );

    let targets = vec![
        (
            "metadata".to_owned(),
            "AF_INET",
            "169.254.169.254".to_owned(),
            80,
        ),
        (
            "engine_dns_tcp".to_owned(),
            "AF_INET",
            "127.0.0.11".to_owned(),
            53,
        ),
        (
            "bridge_gw".to_owned(),
            "AF_INET",
            "172.17.0.1".to_owned(),
            2375,
        ),
    ];
    let out = ok(&py(&*session, &tcp_probe(&targets)).await);
    assert!(reached(&out).is_empty(), "{out}");
    let out = sh(
        &*session,
        "getent hosts host.docker.internal gateway.docker.internal; echo rc=$?",
    )
    .await;
    assert!(text(&out.stdout).ends_with("rc=2\n"), "{out:?}");
    // The engine's embedded resolver over UDP.
    let out = ok(&py(
        &*session,
        "import socket\n\
q = bytes.fromhex('abcd01000001000000000000076578616d706c6503636f6d0000010001')\n\
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\n\
s.settimeout(3)\n\
try:\n    s.sendto(q, ('127.0.0.11', 53))\n    s.recv(512)\n    print('answered')\n\
except Exception as e:\n    print('fail', type(e).__name__)\n",
    )
    .await);
    assert!(out.starts_with("fail"), "{out}");
    session.stop().await.unwrap();
}

/// A service on the host's IPv6 loopback, and one on the IPv4 loopback,
/// cannot be reached from an egress sandbox through `[::1]`, the
/// IPv4-mapped loopback, any of the host's IPv6 addresses (including
/// link-local ones on the Docker bridges) or `host.docker.internal`.
#[tokio::test]
async fn egress_cannot_reach_host_loopback_services_over_ipv6_or_names() {
    if common::skip_without_docker() {
        return;
    }
    if !native_linux_engine().await {
        eprintln!("SKIPPED: needs the engine on this host (native Linux)");
        return;
    }
    let v4 = TcpListener::bind("127.0.0.1:0").unwrap();
    let p4 = v4.local_addr().unwrap().port();
    v4.set_nonblocking(true).unwrap();
    let v6 = TcpListener::bind("[::1]:0").ok();
    let p6 = v6.as_ref().map(|l| l.local_addr().unwrap().port());
    if let Some(l) = &v6 {
        l.set_nonblocking(true).unwrap();
    }
    let h = Harness::new();
    let a = h.agent("v6probe");
    let session = h.start(&a, NetworkMode::Egress).await;

    let mut targets = vec![
        (
            "mapped_lo".to_owned(),
            "AF_INET6",
            "::ffff:127.0.0.1".to_owned(),
            p4,
        ),
        ("lo4".to_owned(), "AF_INET", "127.0.0.1".to_owned(), p4),
    ];
    // Link-local addresses are tried on the sandbox's own interface (the
    // bridge segment the host's bridge addresses are on).
    for (i, addr) in host_ipv6_addrs().into_iter().enumerate() {
        let addr = if addr.starts_with("fe80") {
            format!("{addr}%eth0")
        } else {
            addr
        };
        targets.push((format!("host6_{i}_{addr}"), "AF_INET6", addr.clone(), p4));
        if let Some(p6) = p6 {
            targets.push((format!("host6_{i}_{addr}_v6"), "AF_INET6", addr, p6));
        }
    }
    if let Some(p6) = p6 {
        targets.push(("lo6".to_owned(), "AF_INET6", "::1".to_owned(), p6));
    }
    let out = ok(&py(&*session, &tcp_probe(&targets)).await);
    assert!(reached(&out).is_empty(), "{out}");
    // Names the engine or the upstream resolver may give the host. Only
    // answers that are this host's own addresses are probed: on the Lima
    // dev VM the upstream resolver answers with the VM's gateway
    // (192.168.5.2), which Lima forwards to the VM's loopback ports from
    // outside the VM, an artefact of the dev VM rather than of the
    // platform (the same holds under runc).
    let own = host_ipv4_addrs().join(" ");
    let out = sh(
        &*session,
        &format!(
            "for n in host.docker.internal gateway.docker.internal; do \
               a=$(getent hosts $n | awk '{{print $1; exit}}'); \
               case \" {own} \" in *\" $a \"*) \
                 [ -n \"$a\" ] && curl -s -m 3 -o /dev/null http://$a:{p4}/ && echo reached-$n;; \
               esac; \
             done; echo end"
        ),
    )
    .await;
    assert_eq!(text(&out.stdout), "end\n", "{out:?}");
    assert!(
        v4.accept().is_err(),
        "the IPv4 loopback listener got a connection"
    );
    if let Some(l) = &v6 {
        assert!(
            l.accept().is_err(),
            "the IPv6 loopback listener got a connection"
        );
    }
    session.stop().await.unwrap();
}

/// A sandbox without network keeps a listener on its own loopback; an
/// egress sandbox (on the shared bridge) cannot reach it, and a host UDP
/// socket bound to all interfaces receives nothing from the no-network
/// sandbox even when it tries the host's IPv6 addresses.
#[tokio::test]
async fn egress_sandbox_cannot_reach_a_no_network_sandbox_and_none_cannot_send_out_over_ipv6() {
    if common::skip_without_docker() {
        return;
    }
    if !native_linux_engine().await {
        eprintln!("SKIPPED: needs the engine on this host (native Linux)");
        return;
    }
    let udp = UdpSocket::bind("[::]:0").ok();
    let h = Harness::new();
    let quiet = h.start(&h.agent("quiet"), NetworkMode::None).await;
    let loud = h.start(&h.agent("loud"), NetworkMode::Egress).await;
    let serve = ExecRequest::shell(
        "python3 -c 'import socket,time\ns=socket.socket()\ns.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
s.bind((\"0.0.0.0\",8099))\ns.listen()\ns.settimeout(12)\ntry:\n    s.accept()\n    print(\"accepted\")\n\
except Exception:\n    print(\"none\")\n'",
    );
    let (served, probe) = tokio::join!(quiet.exec(serve, EXEC_TIMEOUT), async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        // The no-network sandbox has no address on the bridge; try the
        // whole bridge subnet's low addresses and the default bridge.
        sh(
            &*loud,
            "for i in $(seq 1 12); do for net in 172.17.0 172.18.0 172.19.0 172.20.0 172.21.0; do \
                   (curl -s -m 1 -o /dev/null http://$net.$i:8099/ && echo reached-$net.$i) & \
                 done; done; wait; echo end",
        )
        .await
    });
    let served = served.unwrap();
    assert_eq!(
        ok(&served),
        "none\n",
        "the no-network sandbox got a connection"
    );
    assert!(text(&probe.stdout).ends_with("end\n"), "{probe:?}");
    assert!(!text(&probe.stdout).contains("reached"), "{probe:?}");

    if let Some(udp) = udp {
        udp.set_nonblocking(true).unwrap();
        let port = udp.local_addr().unwrap().port();
        let addrs = host_ipv6_addrs();
        let program = format!(
            "import socket\nfor h in {addrs:?} + ['::1']:\n    \
             try:\n        u = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)\n        \
             u.sendto(b'x', (h, {port}))\n    except Exception:\n        pass\nprint('end')\n"
        );
        assert_eq!(ok(&py(&*quiet, &program).await), "end\n");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut buf = [0u8; 8];
        assert!(udp.recv_from(&mut buf).is_err(), "the host got a datagram");
    }
    quiet.stop().await.unwrap();
    loud.stop().await.unwrap();
}
