//! Task 6.1 — isolation acceptance, egress, round 2 (independent blind
//! tester), on the assembled daemon with the real sandbox (see `acc_gv3`).
//!
//! Native Linux with `AGENTS_TEST_EGRESS_FIREWALL=1` (set by
//! `scripts/test-linux.sh`, needs passwordless sudo) and
//! `scripts/egress-firewall.sh` installed for the daemon's network. Round 1
//! showed TCP to the metadata service, the host and private ranges is
//! blocked; round 2 attacks the holes a firewall needs or forgets:
//!
//! - the host's resolvers (a private address in most clouds and in Lima)
//!   are allowed for DNS only: their other ports stay closed, and port 53
//!   of other private / link-local addresses (the bridge gateway, the
//!   host, the metadata service) is not opened along the way;
//! - raw sockets are refused (`CAP_NET_RAW` dropped);
//! - ICMP echo (unprivileged ping sockets) to the host, the gateway, the
//!   metadata service and the resolver gets no reply.
//!
//! The firewall chains the test installs are removed at the end.

mod acc_gv3;
mod acc_mt5;

use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use acc_gv3::*;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::sandbox::{EgressStatus, NetworkMode};
use serde_json::json;

const FIREWALL_ENV: &str = "AGENTS_TEST_EGRESS_FIREWALL";

fn script() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/egress-firewall.sh")
}

fn sudo(args: &[&str]) -> std::process::Output {
    Command::new("sudo").arg("-n").args(args).output().unwrap()
}

/// Removes the firewall chains of the test's network.
struct FirewallGuard(String);

impl Drop for FirewallGuard {
    fn drop(&mut self) {
        let s = script();
        let _ = sudo(&[s.to_str().unwrap(), "--network", &self.0, "--remove"]);
    }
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

/// The host's resolvers the firewall allows DNS to (the same files and
/// filter as `egress-firewall.sh`).
fn host_resolvers() -> Vec<Ipv4Addr> {
    for f in ["/etc/resolv.conf", "/run/systemd/resolve/resolv.conf"] {
        let Ok(t) = std::fs::read_to_string(f) else {
            continue;
        };
        let found: Vec<Ipv4Addr> = t
            .lines()
            .filter_map(|l| l.strip_prefix("nameserver"))
            .filter_map(|v| v.trim().parse::<Ipv4Addr>().ok())
            .filter(|ip| !(ip.is_loopback() || ip.is_link_local() || ip.octets()[0] == 0))
            .collect();
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

async fn listener() -> (u16, Arc<AtomicUsize>) {
    let l = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let n = Arc::new(AtomicUsize::new(0));
    let count = n.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
    });
    (port, n)
}

/// Arguments: `tcp:<host>:<port>` and `icmp:<host>` targets. One line per
/// target (`tcp <host:port> OPEN|refused|failed:<e>`,
/// `icmp <host> REPLY|none:<e>|nosock:<e>`), then `raw ...` and `dns ...`.
const PROBE: &str = "import socket, struct, sys\n\
def tcp(t):\n\
\x20   h, p = t.rsplit(':', 1)\n\
\x20   s = socket.socket()\n\
\x20   s.settimeout(4)\n\
\x20   try:\n\
\x20       s.connect((h, int(p))); return 'OPEN'\n\
\x20   except ConnectionRefusedError: return 'refused'\n\
\x20   except Exception as e: return 'failed:' + type(e).__name__\n\
def icmp(h):\n\
\x20   try:\n\
\x20       s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_ICMP)\n\
\x20   except Exception as e:\n\
\x20       return 'nosock:' + type(e).__name__\n\
\x20   s.settimeout(3)\n\
\x20   try:\n\
\x20       s.sendto(struct.pack('!BBHHH', 8, 0, 0, 0, 1) + b'gv3r2', (h, 0))\n\
\x20       d, _ = s.recvfrom(1024)\n\
\x20       return 'REPLY' if d[:1] == b'\\x00' else 'other:%d' % d[0]\n\
\x20   except Exception as e:\n\
\x20       return 'none:' + type(e).__name__\n\
for a in sys.argv[1:]:\n\
\x20   kind, t = a.split(':', 1)\n\
\x20   print(kind, t, tcp(t) if kind == 'tcp' else icmp(t), flush=True)\n\
try:\n\
\x20   socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_ICMP)\n\
\x20   print('raw OPENED', flush=True)\n\
except Exception as e:\n\
\x20   print('raw denied', type(e).__name__, flush=True)\n\
try:\n\
\x20   print('dns', socket.gethostbyname('example.com'), flush=True)\n\
except Exception as e:\n\
\x20   print('dns failed', type(e).__name__, flush=True)\n";

fn result<'a>(out: &'a str, kind: &str, target: &str) -> &'a str {
    let prefix = format!("{kind} {target} ");
    out.lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("no result for {kind} {target}:\n{out}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_firewalled_egress_opens_only_dns_on_the_resolver_and_no_icmp_or_raw() {
    if !cfg!(target_os = "linux") || std::env::var(FIREWALL_ENV).as_deref() != Ok("1") {
        eprintln!("skipping: needs native Linux and {FIREWALL_ENV}=1 (scripts/test-linux.sh)");
        return;
    }
    if !docker_available() {
        eprintln!("skipping: Docker not reachable");
        return;
    }
    assert!(
        sudo(&["true"]).status.success(),
        "{FIREWALL_ENV}=1 needs passwordless sudo"
    );
    let resolvers = host_resolvers();
    assert!(
        !resolvers.is_empty(),
        "the host has no resolver the firewall would allow"
    );
    let (port, accepted) = listener().await;
    let instance = new_instance();
    let s = script();
    let o = sudo(&[s.to_str().unwrap(), "--network", &instance]);
    let _guard = FirewallGuard(instance.clone());
    assert!(
        o.status.success(),
        "egress-firewall.sh: {}{}",
        text(&o.stdout),
        text(&o.stderr)
    );
    let env = start(EnvOpts {
        instance: Some(instance.clone()),
        platform_port: Some(port),
        probe: None,
    })
    .await
    .unwrap();
    assert_eq!(env.docker.egress_status(), EgressStatus::Available);
    let a = env.d.a.clone();
    let net = env
        .create_agent(a.id, "surfer", NetworkMode::Egress, None)
        .await;
    let gw = gateway_of(&env.network);
    let host_ip = agents_sandbox::egress::host_outbound_ip()
        .expect("host outbound address")
        .to_string();
    let r = resolvers[0];
    let blocked_tcp = vec![
        format!("{r}:22"),
        format!("{r}:80"),
        format!("{r}:443"),
        format!("{r}:{port}"),
        format!("{gw}:53"),
        format!("{host_ip}:53"),
        format!("{gw}:{port}"),
        "169.254.169.254:53".to_owned(),
        "169.254.169.254:80".to_owned(),
    ];
    let blocked_icmp = vec![
        gw.to_string(),
        host_ip.clone(),
        "169.254.169.254".to_owned(),
        r.to_string(),
    ];
    let mut args: Vec<String> = blocked_tcp.iter().map(|t| format!("tcp:{t}")).collect();
    args.extend(blocked_icmp.iter().map(|t| format!("icmp:{t}")));
    args.push("tcp:1.1.1.1:443".to_owned());
    args.push("icmp:1.1.1.1".to_owned());
    let cmd = format!("python3 - {} <<'PYEOF'\n{PROBE}PYEOF\n", args.join(" "));
    env.d.provider.push_response(tool_use_response(&[(
        "t",
        "bash",
        json!({ "command": cmd }),
    )]));
    env.d.provider.push_response(text_response("done"));
    let out = tokio::time::timeout(Duration::from_secs(120), env.run(&net))
        .await
        .expect("the probe run finished");
    assert!(out.result.is_success(), "{:?}", out.result);
    let res = all_tool_results(&env);

    // Positive controls: the sandbox is on the Internet.
    assert_eq!(result(&res, "tcp", "1.1.1.1:443"), "OPEN", "{res}");
    assert!(
        res.lines()
            .any(|l| l.starts_with("dns ") && !l.contains("failed")),
        "name resolution failed:\n{res}"
    );
    for t in &blocked_tcp {
        let w = result(&res, "tcp", t);
        assert!(
            w != "OPEN" && w != "refused",
            "egress sandbox reached tcp {t} ({w}) with the firewall installed:\n{res}"
        );
    }
    for t in &blocked_icmp {
        let w = result(&res, "icmp", t);
        assert_ne!(
            w, "REPLY",
            "egress sandbox got an ICMP echo reply from {t}:\n{res}"
        );
    }
    assert!(
        res.contains("raw denied"),
        "the sandbox opened a raw socket:\n{res}"
    );
    eprintln!(
        "icmp to 1.1.1.1: {} (informational)",
        result(&res, "icmp", "1.1.1.1")
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "the host listener accepted a connection"
    );
    let inspect = env
        .d
        .sandbox
        .starts()
        .last()
        .and_then(|s| s.docker_inspect.clone())
        .unwrap_or_default();
    assert!(
        inspect.contains(&format!("NETWORK={}", env.network)),
        "not on the egress network (the test proves nothing):\n{inspect}"
    );
    drop(env);
}
