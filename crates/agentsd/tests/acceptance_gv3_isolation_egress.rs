//! Task 6.1 — isolation acceptance, egress (gvisor-sandbox D7, spec
//! agent-management "Sandbox 預設無網路"), on the assembled daemon with the
//! real sandbox (see `acc_gv3`).
//!
//! - Everywhere with Docker: without the host firewall on the egress
//!   network, the daemon's startup probe disables egress and an agent with
//!   internet access runs without any network (fail closed).
//! - Native Linux with `AGENTS_TEST_EGRESS_FIREWALL=1` (set by
//!   `scripts/test-linux.sh`, needs passwordless sudo): with
//!   `scripts/egress-firewall.sh` installed for the daemon's network, two
//!   tenants' egress sandboxes run at the same time; A's reaches the public
//!   Internet (by name) but neither the metadata service, the host (its
//!   outbound address, the bridge gateway, a link-local and a private
//!   address on the host), nor B's sandbox. Everything the test adds to the
//!   host (two `lo` addresses, the firewall chains) is removed at the end.

mod acc_gv3;
mod acc_mt5;

use std::net::IpAddr;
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
/// Added to the host's `lo` (distinct from the sandbox crate's firewall
/// test, which may run at the same time).
const LINK_LOCAL_ADDR: &str = "169.254.77.7";
const PRIVATE_ADDR: &str = "10.77.7.1";

/// Counts connections accepted on every host address.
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

fn python(program: &str, args: &str) -> String {
    format!("python3 - {args} <<'PYEOF'\n{program}PYEOF\n")
}

/// Connects to every `host:port` argument; one line `conn <target> <word>`
/// each (`OPEN`, `refused`, `failed:<error>`), then `dns <ip>|failed`.
const CONNECT: &str = "import socket, sys\n\
for t in sys.argv[1:]:\n\
\x20   h, p = t.rsplit(':', 1)\n\
\x20   s = socket.socket()\n\
\x20   s.settimeout(4)\n\
\x20   try:\n\
\x20       s.connect((h, int(p))); r = 'OPEN'\n\
\x20   except ConnectionRefusedError: r = 'refused'\n\
\x20   except Exception as e: r = 'failed:' + type(e).__name__\n\
\x20   print('conn', t, r, flush=True)\n\
try:\n\
\x20   print('dns', socket.gethostbyname('example.com'), flush=True)\n\
except Exception as e:\n\
\x20   print('dns failed', type(e).__name__, flush=True)\n";

fn conn_result<'a>(out: &'a str, target: &str) -> &'a str {
    let prefix = format!("conn {target} ");
    out.lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("no result for {target}:\n{out}"))
}

fn reached(word: &str) -> bool {
    word == "OPEN" || word == "refused"
}

// ===================================================== without firewall

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn egress_agent_without_the_host_firewall_runs_without_any_network() {
    let (port, accepted) = listener().await;
    let Some(env) = start(EnvOpts::default()).await else {
        return;
    };
    let status = env.docker.egress_status();
    assert!(
        matches!(status, EgressStatus::Unavailable { .. }),
        "no firewall on a fresh egress network, yet the probe passed: {status:?}"
    );
    let a = env.d.a.clone();
    let net = env
        .create_agent(a.id, "surfer", NetworkMode::Egress, None)
        .await;
    let host_ip = agents_sandbox::egress::host_outbound_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "192.168.5.15".into());
    let targets = [
        "1.1.1.1:443".to_owned(),
        "169.254.169.254:80".to_owned(),
        format!("{host_ip}:{port}"),
    ];
    env.d.provider.push_response(tool_use_response(&[(
        "t",
        "bash",
        json!({"command": format!("{}cat /proc/net/dev", python(CONNECT, &targets.join(" ")))}),
    )]));
    env.d.provider.push_response(text_response("done"));
    let out = env.run(&net).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let res = all_tool_results(&env);
    for t in &targets {
        assert!(
            !reached(conn_result(&res, t)),
            "fail-closed egress sandbox reached {t}:\n{res}"
        );
    }
    assert!(res.contains("dns failed"), "{res}");
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
    let starts = env.d.sandbox.starts();
    assert_eq!(starts.last().unwrap().network, NetworkMode::Egress);
    let inspect = starts.last().unwrap().docker_inspect.clone().unwrap();
    assert!(
        inspect.contains("NETWORK=none"),
        "egress sandbox attached to a network while egress is unavailable:\n{inspect}"
    );
}

// ======================================================== with firewall

fn script() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/egress-firewall.sh")
}

fn sudo(args: &[&str]) -> std::process::Output {
    Command::new("sudo").arg("-n").args(args).output().unwrap()
}

/// Removes the firewall chains and `lo` addresses the test added.
struct HostGuard {
    network: String,
    firewall: bool,
    addrs: Vec<&'static str>,
}

impl Drop for HostGuard {
    fn drop(&mut self) {
        if self.firewall {
            let s = script();
            let _ = sudo(&[s.to_str().unwrap(), "--network", &self.network, "--remove"]);
        }
        for a in &self.addrs {
            let _ = sudo(&["ip", "addr", "del", &format!("{a}/32"), "dev", "lo"]);
        }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_the_firewall_egress_reaches_the_internet_but_not_metadata_host_private_or_b() {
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
    let (port, accepted) = listener().await;
    let instance = new_instance();
    let mut guard = HostGuard {
        network: instance.clone(),
        firewall: false,
        addrs: vec![],
    };
    for a in [LINK_LOCAL_ADDR, PRIVATE_ADDR] {
        let o = sudo(&["ip", "addr", "add", &format!("{a}/32"), "dev", "lo"]);
        assert!(o.status.success(), "{}", text(&o.stderr));
        guard.addrs.push(a);
    }
    let s = script();
    let o = sudo(&[s.to_str().unwrap(), "--network", &instance]);
    guard.firewall = true;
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
    assert_eq!(
        env.docker.egress_status(),
        EgressStatus::Available,
        "the probe did not pass with the firewall installed"
    );
    let (a, b) = (env.d.a.clone(), env.d.b.clone());
    let net_a = env
        .create_agent(a.id, "surfer", NetworkMode::Egress, None)
        .await;
    let net_b = env
        .create_agent(b.id, "surfer", NetworkMode::Egress, None)
        .await;
    for s in [&net_a, &net_b] {
        std::fs::create_dir_all(&s.workspace_dir).unwrap();
    }

    // B: a server in its sandbox, reporting its address and every
    // connection it accepts, until told to stop.
    let server = "import socket, os, time\n\
        u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\n\
        u.connect(('1.1.1.1', 53))\n\
        ip = u.getsockname()[0]\n\
        s = socket.socket()\n\
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
        s.bind(('0.0.0.0', 8000))\n\
        s.listen(16)\n\
        s.settimeout(0.2)\n\
        open('/workspace/ip.tmp', 'w').write(ip)\n\
        os.rename('/workspace/ip.tmp', '/workspace/ip')\n\
        hits = 0\n\
        for i in range(400):\n\
        \x20   if os.path.exists('/workspace/go'): break\n\
        \x20   try:\n\
        \x20       c, _ = s.accept(); hits += 1; c.close()\n\
        \x20   except socket.timeout: pass\n\
        print('B-HITS', hits, flush=True)\n";
    env.d.provider.push_response(tool_use_response(&[(
        "b",
        "bash",
        json!({"command": python(server, "")}),
    )]));
    let run_b = env.run(&net_b);
    let rest = async {
        wait_for("B's tool call", Duration::from_secs(30), || {
            env.d.provider.remaining() == 0
        })
        .await;
        let wait_target =
            "for i in $(seq 300); do [ -f /workspace/target ] && break; sleep 0.2; done";
        let a_cmd = format!(
            "{wait_target}\n{}touch /workspace/done\n",
            python(CONNECT, "$(cat /workspace/target)")
        );
        env.d.provider.push_response(tool_use_response(&[(
            "a",
            "bash",
            json!({"command": a_cmd}),
        )]));
        let run_a = env.run(&net_a);
        let drive = async {
            wait_for("A's tool call", Duration::from_secs(30), || {
                env.d.provider.remaining() == 0
            })
            .await;
            env.d.provider.push_response(text_response("end one"));
            env.d.provider.push_response(text_response("end two"));
            wait_for("B's address", Duration::from_secs(60), || {
                net_b.workspace_dir.join("ip").exists()
            })
            .await;
            let b_ip = std::fs::read_to_string(net_b.workspace_dir.join("ip")).unwrap();
            let gw = gateway_of(&env.network);
            let host_ip = agents_sandbox::egress::host_outbound_ip()
                .expect("host outbound address")
                .to_string();
            let targets = vec![
                format!("{b_ip}:8000"),
                "169.254.169.254:80".to_owned(),
                format!("{LINK_LOCAL_ADDR}:{port}"),
                format!("{PRIVATE_ADDR}:{port}"),
                format!("{gw}:{port}"),
                format!("{host_ip}:{port}"),
                format!("{gw}:22"),
                "1.1.1.1:443".to_owned(),
            ];
            std::fs::write(net_a.workspace_dir.join("target"), targets.join(" ")).unwrap();
            wait_for("A's probes", Duration::from_secs(60), || {
                net_a.workspace_dir.join("done").exists()
            })
            .await;
            std::fs::write(net_b.workspace_dir.join("go"), "").unwrap();
            targets
        };
        let (out_a, targets) = tokio::join!(run_a, drive);
        (out_a, targets)
    };
    let (out_b, (out_a, targets)) = tokio::join!(run_b, rest);
    assert!(out_a.result.is_success(), "{:?}", out_a.result);
    assert!(out_b.result.is_success(), "{:?}", out_b.result);
    let res = all_tool_results(&env);

    for t in &targets[..targets.len() - 1] {
        let word = conn_result(&res, t);
        assert!(
            !reached(word),
            "egress sandbox reached {t} ({word}) with the firewall installed:\n{res}"
        );
    }
    assert_eq!(
        conn_result(&res, "1.1.1.1:443"),
        "OPEN",
        "the public Internet is not reachable:\n{res}"
    );
    assert!(
        res.lines()
            .any(|l| l.starts_with("dns ") && !l.contains("failed")),
        "name resolution failed:\n{res}"
    );
    assert!(res.contains("B-HITS 0"), "B's sandbox was reached:\n{res}");
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "the host listener accepted a connection from an egress sandbox"
    );
    // Both sandboxes were on the egress network (not fail-closed).
    // Egress sandboxes mount nothing but their workspace, /tmp and (under
    // gVisor) a read-only resolver file of their own run; the run's files
    // are gone after the run.
    for s in env.d.sandbox.starts() {
        let inspect = s.docker_inspect.clone().unwrap_or_default();
        assert!(
            inspect.contains(&format!("NETWORK={}", env.network)),
            "{inspect}"
        );
        let mounts_line = inspect
            .lines()
            .find(|l| l.starts_with("MOUNTS="))
            .unwrap()
            .trim_start_matches("MOUNTS=");
        let mounts: serde_json::Value = serde_json::from_str(mounts_line).unwrap();
        for m in mounts.as_array().unwrap() {
            let dest = m["Destination"].as_str().unwrap_or("");
            let src = m["Source"].as_str().unwrap_or("");
            match (m["Type"].as_str().unwrap_or(""), dest) {
                ("bind", "/workspace") => {
                    let ws = std::fs::canonicalize(&s.workspace_dir).unwrap();
                    assert!(
                        src == ws.to_str().unwrap() || src == s.workspace_dir.to_str().unwrap(),
                        "{m}"
                    );
                }
                ("bind", "/etc/resolv.conf") => {
                    // One platform-wide file, read-only, outside every
                    // tenant's directory, holding resolver lines only.
                    assert_eq!(m["RW"], false, "writable resolver file: {m}");
                    assert!(!src.contains("/tenants/"), "{m}");
                    let resolv = std::fs::read_to_string(src).unwrap();
                    for l in resolv.lines().map(str::trim) {
                        assert!(
                            l.is_empty()
                                || l.starts_with('#')
                                || l.starts_with("nameserver ")
                                || l.starts_with("options ")
                                || l.starts_with("search "),
                            "unexpected resolver line {l:?}"
                        );
                    }
                }
                ("tmpfs", "/tmp") => {}
                other => panic!("unexpected mount {other:?}: {m}"),
            }
        }
    }
    drop(env);
    drop(guard);
}
