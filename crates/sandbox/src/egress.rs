//! Egress probe (gvisor-sandbox design D7).
//!
//! A sandbox on the platform's egress network must reach only the public
//! Internet. Docker's bridge lets containers reach the host, the cloud
//! metadata service and the host's private networks unless the host firewall
//! of `scripts/egress-firewall.sh` is installed. The platform runs as an
//! unprivileged user and cannot read iptables, so it checks the effect: at
//! startup (and whenever it creates the egress network) a short-lived probe
//! container on that network, with the same runtime and identity as the
//! tool sandboxes, tries TCP connections to
//!
//! - the cloud metadata service `169.254.169.254:80`;
//! - the bridge gateway (a host address) on the platform's web port;
//! - the host's own outbound address on that port (on cloud hosts an
//!   RFC 1918 address);
//! - one RFC 1918 address beyond the host, which the host would forward:
//!   the host's default-route gateway when it is private (the VPC router
//!   or the LAN router), otherwise a fixed private address
//!   ([`FALLBACK_PRIVATE_TARGETS`]); left out when
//!   `[sandbox] egress_probe_targets` names an RFC 1918 address;
//! - `[sandbox] egress_probe_targets`.
//!
//! A target counts as **reached** when the connection is accepted *or
//! refused*: a refusal (TCP reset) comes from the target's host, so packets
//! got there. The firewall rejects with ICMP "administratively prohibited"
//! (`EHOSTUNREACH`) or drops (timeout); both count as blocked. Any reached
//! target, or a probe that cannot run or report, makes egress unavailable:
//! agents with network access then run without network (fail closed).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use agents_core::ResourceLimits;
use agents_core::sandbox::EgressStatus;
use async_trait::async_trait;
use bollard::Docker;
use bollard::models::{ContainerCreateBody, EndpointSettings, HostConfig, NetworkingConfig};
use bollard::query_parameters::{CreateContainerOptionsBuilder, LogsOptionsBuilder};
use futures::StreamExt;

use crate::SandboxConfig;
use crate::docker::{RemoveOnDrop, remove_container};
use crate::error::map_err;
use crate::spec::{self, LABEL_INSTANCE, LABEL_MANAGED};

/// The cloud instance metadata service (AWS, GCP, Azure, ...).
pub const METADATA_TARGET: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), 80);
/// Port of the forwarded RFC 1918 target.
pub const PRIVATE_TARGET_PORT: u16 = 80;
/// Private addresses the probe tries when the host's default route has no
/// private gateway; the first one outside the egress network's /16 is used.
pub const FALLBACK_PRIVATE_TARGETS: [Ipv4Addr; 3] = [
    Ipv4Addr::new(10, 0, 0, 1),
    Ipv4Addr::new(192, 168, 0, 1),
    Ipv4Addr::new(172, 16, 0, 1),
];
/// Label marking the probe container (besides the managed / instance
/// labels, so a leftover probe is removed like any orphan).
pub const LABEL_PURPOSE: &str = "agents-hosting.purpose";
/// Value of [`LABEL_PURPOSE`] on the probe container.
pub const PURPOSE_EGRESS_PROBE: &str = "egress-probe";
/// Connect timeout of each probe connection (inside the container).
pub const CONNECT_TIMEOUT_SECS: u32 = 3;
/// Upper bound for the whole probe (create, start, run, read the result).
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// Line the probe prints after all results.
const DONE_MARKER: &str = "PROBE-DONE";

/// Result of one probe connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// The connection was accepted.
    Open,
    /// The target's host answered with a reset: reachable.
    Refused,
    /// Timed out or rejected on the way (e.g. `EHOSTUNREACH`); the detail is
    /// the probe's word for it.
    Blocked(String),
}

impl Reach {
    pub fn reached(&self) -> bool {
        matches!(self, Self::Open | Self::Refused)
    }

    /// A result word of the probe program; `None` for anything else (e.g.
    /// `missing`, printed for a target whose check did not finish), which
    /// then counts as no result for that target (fail closed).
    fn parse(word: &str) -> Option<Self> {
        match word {
            "open" => Some(Self::Open),
            "refused" => Some(Self::Refused),
            "timeout" => Some(Self::Blocked(word.to_owned())),
            w if w.len() > "error:".len() && w.starts_with("error:") => {
                Some(Self::Blocked(w.to_owned()))
            }
            _ => None,
        }
    }
}

/// One address the probe tries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    pub addr: SocketAddr,
    /// What the address is, for the log.
    pub what: &'static str,
}

/// Runs the probe connections from a container on the egress network.
/// [`crate::DockerToolSandbox`] uses a Docker container by default;
/// [`crate::DockerToolSandbox::with_egress_probe`] replaces it (tests).
#[async_trait]
pub trait EgressProbe: Send + Sync {
    /// Try every target once. `Err` when the probe could not run or report;
    /// a missing target in the result also counts as a failed probe.
    async fn probe(&self, targets: &[SocketAddr]) -> Result<Vec<(SocketAddr, Reach)>, String>;
}

/// **Tests only**: reports every target as blocked without probing, for
/// tests of other sandbox features that need egress on an engine without
/// the host firewall. Never use it in the platform.
pub struct AssumeEgressIsolated;

#[async_trait]
impl EgressProbe for AssumeEgressIsolated {
    async fn probe(&self, targets: &[SocketAddr]) -> Result<Vec<(SocketAddr, Reach)>, String> {
        Ok(targets
            .iter()
            .map(|t| (*t, Reach::Blocked("not probed (test)".to_owned())))
            .collect())
    }
}

/// The host's own outbound IPv4 address: the source address of a route to
/// a public address (a UDP "connect" sends nothing). `None` without a route.
pub fn host_outbound_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

/// The gateway of the host's IPv4 default route (Linux, from
/// `/proc/net/route`); `None` elsewhere or without one.
pub fn host_default_gateway() -> Option<IpAddr> {
    std::fs::read_to_string("/proc/net/route")
        .ok()
        .and_then(|table| parse_default_gateway(&table))
}

/// The default route's gateway in a `/proc/net/route` table (addresses are
/// hexadecimal in host byte order, little-endian on supported hosts).
pub fn parse_default_gateway(table: &str) -> Option<IpAddr> {
    table.lines().skip(1).find_map(|line| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let (dest, gw, mask) = (cols.get(1)?, cols.get(2)?, cols.get(7)?);
        if *dest != "00000000" || *mask != "00000000" {
            return None;
        }
        let gw = u32::from_str_radix(gw, 16).ok()?;
        (gw != 0).then(|| IpAddr::V4(Ipv4Addr::from(gw.to_le_bytes())))
    })
}

fn is_rfc1918(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.is_private())
}

fn same_slash16(a: IpAddr, b: Ipv4Addr) -> bool {
    matches!(a, IpAddr::V4(a) if a.octets()[..2] == b.octets()[..2])
}

/// The probe targets for an egress network whose gateway is `gateway` on a
/// host whose outbound address is `host_ip`, without knowing the host's
/// default-route gateway (see [`probe_targets_with_lan`]).
pub fn probe_targets(
    config: &SandboxConfig,
    gateway: Option<IpAddr>,
    host_ip: Option<IpAddr>,
) -> Result<Vec<ProbeTarget>, String> {
    probe_targets_with_lan(config, gateway, host_ip, None)
}

/// The probe targets for an egress network whose gateway is `gateway` on a
/// host whose outbound address is `host_ip` and whose default route goes
/// through `lan_gateway`. Fails without a gateway: the host could not be
/// probed.
pub fn probe_targets_with_lan(
    config: &SandboxConfig,
    gateway: Option<IpAddr>,
    host_ip: Option<IpAddr>,
    lan_gateway: Option<IpAddr>,
) -> Result<Vec<ProbeTarget>, String> {
    let gateway = gateway.ok_or("the egress network has no IPv4 gateway")?;
    let mut targets = vec![
        ProbeTarget {
            addr: METADATA_TARGET,
            what: "cloud metadata service",
        },
        ProbeTarget {
            addr: SocketAddr::new(gateway, config.platform_port),
            what: "egress bridge gateway (the host) on the platform port",
        },
    ];
    if let Some(ip) = host_ip.filter(|ip| *ip != gateway && !ip.is_loopback()) {
        targets.push(ProbeTarget {
            addr: SocketAddr::new(ip, config.platform_port),
            what: "the host's own address on the platform port",
        });
    }
    // One private address the host would forward (DOCKER-USER, not INPUT),
    // unless the configuration names one.
    let configured_private = config
        .egress_probe_targets
        .iter()
        .any(|a| is_rfc1918(a.ip()) && a.ip() != gateway);
    if !configured_private {
        let private = match lan_gateway.filter(|ip| is_rfc1918(*ip) && *ip != gateway) {
            Some(ip) => ProbeTarget {
                addr: SocketAddr::new(ip, PRIVATE_TARGET_PORT),
                what: "the host's private default-route gateway",
            },
            None => {
                let ip = FALLBACK_PRIVATE_TARGETS
                    .into_iter()
                    .find(|ip| !same_slash16(gateway, *ip))
                    .unwrap_or(FALLBACK_PRIVATE_TARGETS[0]);
                ProbeTarget {
                    addr: SocketAddr::new(IpAddr::V4(ip), PRIVATE_TARGET_PORT),
                    what: "a private (RFC 1918) address",
                }
            }
        };
        targets.push(private);
    }
    for addr in &config.egress_probe_targets {
        targets.push(ProbeTarget {
            addr: *addr,
            what: "configured probe target",
        });
    }
    let mut seen = std::collections::HashSet::new();
    targets.retain(|t| seen.insert(t.addr));
    Ok(targets)
}

/// The decision: egress is available only when the probe reported every
/// target and none was reached.
pub fn decide(
    targets: &[ProbeTarget],
    outcome: Result<Vec<(SocketAddr, Reach)>, String>,
) -> EgressStatus {
    let results = match outcome {
        Ok(results) => results,
        Err(e) => {
            return EgressStatus::Unavailable {
                reason: format!("the egress probe could not run: {e}"),
            };
        }
    };
    // Several results for one target: a reached one wins.
    let mut by_addr: HashMap<SocketAddr, &Reach> = HashMap::new();
    for (addr, reach) in &results {
        let entry = by_addr.entry(*addr).or_insert(reach);
        if reach.reached() {
            *entry = reach;
        }
    }
    let mut problems = Vec::new();
    for t in targets {
        match by_addr.get(&t.addr) {
            None => problems.push(format!("{} ({}): no result", t.addr, t.what)),
            Some(Reach::Open) => problems.push(format!("{} ({}): connected", t.addr, t.what)),
            Some(Reach::Refused) => problems.push(format!(
                "{} ({}): refused by the target, so it is reachable",
                t.addr, t.what
            )),
            Some(Reach::Blocked(_)) => {}
        }
    }
    if targets.is_empty() {
        problems.push("no probe targets".to_owned());
    }
    if problems.is_empty() {
        EgressStatus::Available
    } else {
        EgressStatus::Unavailable {
            reason: format!(
                "a sandbox on the egress network can reach addresses that must be blocked: {}",
                problems.join("; ")
            ),
        }
    }
}

/// The program the probe container runs (`python3 -c`); its arguments are
/// the targets. One line per target, `PROBE <ip:port> <result>`, then
/// [`DONE_MARKER`].
pub(crate) fn probe_program() -> String {
    format!(
        r#"import errno, socket, sys, threading
res = {{}}
def check(t):
    host, port = t.rsplit(':', 1)
    host = host.strip('[]')
    s = socket.socket(socket.AF_INET6 if ':' in host else socket.AF_INET)
    s.settimeout({CONNECT_TIMEOUT_SECS})
    try:
        s.connect((host, int(port)))
        r = 'open'
    except ConnectionRefusedError:
        r = 'refused'
    except socket.timeout:
        r = 'timeout'
    except OSError as e:
        r = 'error:' + errno.errorcode.get(e.errno, str(e.errno))
    finally:
        s.close()
    res[t] = r
threads = [threading.Thread(target=check, args=(t,)) for t in sys.argv[1:]]
for th in threads: th.start()
for th in threads: th.join()
for t in sys.argv[1:]: print('PROBE', t, res.get(t, 'missing'))
print('{DONE_MARKER}')
"#
    )
}

/// Parse the probe's output; `Err` when it did not finish.
pub(crate) fn parse_output(stdout: &str) -> Result<Vec<(SocketAddr, Reach)>, String> {
    if !stdout.lines().any(|l| l.trim() == DONE_MARKER) {
        let tail: String = stdout
            .chars()
            .rev()
            .take(300)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Err(format!("the probe did not finish (output: {tail:?})"));
    }
    Ok(stdout
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("PROBE")).then_some(())?;
            let addr = words.next()?.parse::<SocketAddr>().ok()?;
            Some((addr, Reach::parse(words.next()?)?))
        })
        .collect())
}

/// Container definition of the probe: the tool image with the tool
/// sandbox's hardening, runtime and identity, attached to the egress
/// network only.
pub(crate) fn probe_container_body(
    config: &SandboxConfig,
    user: &str,
    targets: &[SocketAddr],
) -> ContainerCreateBody {
    let mut cmd = vec!["python3".to_owned(), "-c".to_owned(), probe_program()];
    cmd.extend(targets.iter().map(SocketAddr::to_string));
    let mut host = HostConfig {
        network_mode: Some(config.network.clone()),
        cap_drop: Some(vec!["ALL".to_owned()]),
        security_opt: Some(vec!["no-new-privileges".to_owned()]),
        readonly_rootfs: Some(true),
        privileged: Some(false),
        init: Some(true),
        runtime: Some(config.runtime.clone()),
        ..Default::default()
    };
    let limits = ResourceLimits {
        cpus: 0.5,
        memory_mb: 256,
        pids: 64,
    };
    spec::apply_limits(&mut host, &limits, &config.runtime);
    ContainerCreateBody {
        image: Some(config.image.clone()),
        cmd: Some(cmd),
        env: Some(vec![
            "HOME=/tmp".to_owned(),
            "PYTHONDONTWRITEBYTECODE=1".to_owned(),
        ]),
        user: Some(user.to_owned()),
        labels: Some(HashMap::from([
            (LABEL_MANAGED.to_owned(), "true".to_owned()),
            (LABEL_INSTANCE.to_owned(), config.instance.clone()),
            (LABEL_PURPOSE.to_owned(), PURPOSE_EGRESS_PROBE.to_owned()),
        ])),
        tty: Some(false),
        attach_stdout: Some(false),
        attach_stderr: Some(false),
        attach_stdin: Some(false),
        open_stdin: Some(false),
        host_config: Some(host),
        networking_config: Some(NetworkingConfig {
            endpoints_config: Some(HashMap::from([(
                config.network.clone(),
                EndpointSettings::default(),
            )])),
        }),
        ..Default::default()
    }
}

/// The default probe: a container on the egress network.
pub(crate) struct DockerEgressProbe<'a> {
    pub docker: &'a Docker,
    pub config: &'a SandboxConfig,
    pub user: String,
}

impl DockerEgressProbe<'_> {
    pub(crate) async fn run(
        &self,
        targets: &[SocketAddr],
    ) -> Result<Vec<(SocketAddr, Reach)>, String> {
        let name = format!(
            "agents-egress-probe-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let body = probe_container_body(self.config, &self.user, targets);
        let options = CreateContainerOptionsBuilder::default().name(&name).build();
        let guard = RemoveOnDrop::new(self.docker.clone(), name.clone());
        let result = tokio::time::timeout(PROBE_TIMEOUT, async {
            self.docker
                .create_container(Some(options), body)
                .await
                .map_err(|e| map_err("create egress probe container", e).to_string())?;
            self.docker
                .start_container(&name, None)
                .await
                .map_err(|e| map_err("start egress probe container", e).to_string())?;
            // The wait stream reports a non-zero exit as an error item;
            // either way the container has ended.
            let _ = self.docker.wait_container(&name, None).next().await;
            let options = LogsOptionsBuilder::new().stdout(true).stderr(true).build();
            let mut logs = self.docker.logs(&name, Some(options));
            let mut out = String::new();
            while let Some(item) = logs.next().await {
                let item = item.map_err(|e| map_err("read egress probe output", e).to_string())?;
                out.push_str(&String::from_utf8_lossy(&item.into_bytes()));
            }
            parse_output(&out)
        })
        .await
        .unwrap_or_else(|_| Err("the egress probe timed out".to_owned()));
        let _ = remove_container(self.docker, &name).await;
        guard.disarm();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn config() -> SandboxConfig {
        let mut c = SandboxConfig::new("img", "/d");
        c.platform_port = 8080;
        c
    }

    #[test]
    fn targets_cover_metadata_gateway_host_and_configured() {
        let mut c = config();
        c.egress_probe_targets = vec![addr("10.9.8.7:22"), addr("169.254.169.254:80")];
        let t = probe_targets(
            &c,
            Some("172.20.0.1".parse().unwrap()),
            Some("10.0.0.5".parse().unwrap()),
        )
        .unwrap();
        let addrs: Vec<_> = t.iter().map(|t| t.addr).collect();
        assert_eq!(
            addrs,
            vec![
                METADATA_TARGET,
                addr("172.20.0.1:8080"),
                addr("10.0.0.5:8080"),
                addr("10.9.8.7:22"),
            ]
        );
        // The host address is skipped when it is the gateway or unknown;
        // a private address beyond the host is always probed.
        let t = probe_targets(&config(), Some("172.20.0.1".parse().unwrap()), None).unwrap();
        let addrs: Vec<_> = t.iter().map(|t| t.addr).collect();
        assert_eq!(
            addrs,
            vec![
                METADATA_TARGET,
                addr("172.20.0.1:8080"),
                addr("10.0.0.1:80")
            ]
        );
        assert!(probe_targets(&config(), None, None).is_err());
    }

    #[test]
    fn private_target_prefers_the_lan_gateway_and_avoids_the_egress_subnet() {
        let gw: IpAddr = "172.20.0.1".parse().unwrap();
        let public: IpAddr = "203.0.113.10".parse().unwrap();
        let t = probe_targets_with_lan(
            &config(),
            Some(gw),
            Some(public),
            Some("192.168.5.2".parse().unwrap()),
        )
        .unwrap();
        assert_eq!(t[3].addr, addr("192.168.5.2:80"));
        // A public default gateway is not a private target.
        let t = probe_targets_with_lan(&config(), Some(gw), Some(public), Some(public)).unwrap();
        assert_eq!(t[3].addr, addr("10.0.0.1:80"));
        // The fallback is outside the egress network's /16.
        let t = probe_targets(&config(), Some("10.0.0.1".parse().unwrap()), None).unwrap();
        assert_eq!(t[2].addr, addr("192.168.0.1:80"));
    }

    #[test]
    fn default_route_gateway_is_parsed() {
        let table = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
                     eth0\t0005A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n\
                     eth0\t00000000\t0205A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n";
        assert_eq!(
            parse_default_gateway(table),
            Some("192.168.5.2".parse().unwrap())
        );
        assert_eq!(parse_default_gateway("Iface\tDestination\n"), None);
    }

    fn targets() -> Vec<ProbeTarget> {
        probe_targets(
            &config(),
            Some("172.20.0.1".parse().unwrap()),
            Some("10.0.0.5".parse().unwrap()),
        )
        .unwrap()
    }

    fn all(reach: &Reach) -> Vec<(SocketAddr, Reach)> {
        targets().iter().map(|t| (t.addr, reach.clone())).collect()
    }

    #[test]
    fn available_only_when_every_target_is_blocked() {
        let t = targets();
        assert_eq!(
            decide(&t, Ok(all(&Reach::Blocked("timeout".into())))),
            EgressStatus::Available
        );
        for reach in [Reach::Open, Reach::Refused] {
            for i in 0..t.len() {
                let mut results = all(&Reach::Blocked("error:EHOSTUNREACH".into()));
                results[i].1 = reach.clone();
                let status = decide(&t, Ok(results));
                let EgressStatus::Unavailable { reason } = status else {
                    panic!("{reach:?} at {i} must disable egress");
                };
                assert!(reason.contains(&t[i].addr.to_string()), "{reason}");
            }
        }
    }

    #[test]
    fn a_failed_or_incomplete_probe_fails_closed() {
        let t = targets();
        assert!(decide(&t, Err("no image".into())).is_unavailable());
        let mut results = all(&Reach::Blocked("timeout".into()));
        results.pop();
        assert!(decide(&t, Ok(results)).is_unavailable());
        assert!(decide(&[], Ok(Vec::new())).is_unavailable());
    }

    #[test]
    fn output_is_parsed_and_must_be_complete() {
        let out = "PROBE 169.254.169.254:80 error:EHOSTUNREACH\nPROBE 172.20.0.1:8080 refused\n\
                   PROBE 10.0.0.5:8080 open\nPROBE [fd00::1]:80 timeout\nnoise\nPROBE-DONE\n";
        assert_eq!(
            parse_output(out).unwrap(),
            vec![
                (METADATA_TARGET, Reach::Blocked("error:EHOSTUNREACH".into())),
                (addr("172.20.0.1:8080"), Reach::Refused),
                (addr("10.0.0.5:8080"), Reach::Open),
                (addr("[fd00::1]:80"), Reach::Blocked("timeout".into())),
            ]
        );
        assert!(parse_output("PROBE 169.254.169.254:80 timeout\n").is_err());
        // Words other than the probe's results are no result at all.
        assert_eq!(
            parse_output(
                "PROBE 169.254.169.254:80 missing\nPROBE 10.0.0.1:80 error:\nPROBE-DONE\n"
            )
            .unwrap(),
            vec![]
        );
        assert!(parse_output("").is_err());
    }

    #[test]
    fn probe_container_is_hardened_and_on_the_egress_network_only() {
        let mut c = config();
        c.runtime = "runsc".into();
        c.network = "agents-net".into();
        c.instance = "inst".into();
        let body = probe_container_body(&c, "1000:1000", &[METADATA_TARGET]);
        let host = body.host_config.as_ref().unwrap();
        assert_eq!(host.runtime.as_deref(), Some("runsc"));
        assert_eq!(host.network_mode.as_deref(), Some("agents-net"));
        assert_eq!(host.cap_drop.as_deref(), Some(&["ALL".to_owned()][..]));
        assert_eq!(host.readonly_rootfs, Some(true));
        assert_eq!(host.privileged, Some(false));
        assert!(host.mounts.is_none(), "no host files");
        assert_eq!(body.user.as_deref(), Some("1000:1000"));
        let labels = body.labels.as_ref().unwrap();
        assert_eq!(labels.get(LABEL_INSTANCE).map(String::as_str), Some("inst"));
        assert_eq!(
            labels.get(LABEL_PURPOSE).map(String::as_str),
            Some(PURPOSE_EGRESS_PROBE)
        );
        assert_eq!(
            body.cmd.as_ref().unwrap().last().map(String::as_str),
            Some("169.254.169.254:80")
        );
    }
}
