//! gvisor-sandbox task 4.4 / design D7 acceptance (independent tester,
//! round 1): the egress probe's decision and its effect on sandboxes, on
//! any Docker engine (macOS OrbStack included).
//!
//! - An injected probe that fails, reports too little, or reports a
//!   reachable (open or refused) target disables egress: an egress start
//!   gets network `none`. Only a complete all-blocked report attaches the
//!   egress network.
//! - The decision is made once (also under concurrent starts) and is made
//!   again when the egress network was removed and is recreated.
//! - The real probe container uses the sandbox's runtime and the egress
//!   network, and leaves nothing behind; without the host firewall (always
//!   the case here: the test network has no rules) it detects the host.
//! - The probe always covers the metadata service, the bridge gateway on
//!   the platform port and an RFC 1918 address.
//!
//! The runtime is `AGENTS_TEST_RUNTIME` (runsc in the Lima VM).

mod common;

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_core::sandbox::{EgressStatus, NetworkMode, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::egress::{METADATA_TARGET, probe_targets};
use agents_sandbox::{DockerToolSandbox, EgressProbe, LABEL_INSTANCE, Reach, SandboxConfig};
use async_trait::async_trait;
use common::{containers_of_run, docker, image_present, text};

const TOOL_IMAGE: &str = "agents-tools:dev";
const PLATFORM_PORT: u16 = 18_377;
const PRIVATE_TARGET: &str = "10.211.9.9:5432";

type Outcome = Result<Vec<(SocketAddr, Reach)>, String>;
type AnswerFn = Box<dyn Fn(usize, &[SocketAddr]) -> Outcome + Send + Sync>;

/// A probe whose answers the test scripts; records every call.
struct Scripted {
    calls: AtomicUsize,
    seen: Mutex<Vec<Vec<SocketAddr>>>,
    answer: AnswerFn,
    delay: Duration,
}

impl Scripted {
    fn new(answer: impl Fn(usize, &[SocketAddr]) -> Outcome + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
            answer: Box::new(answer),
            delay: Duration::ZERO,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl EgressProbe for Scripted {
    async fn probe(&self, targets: &[SocketAddr]) -> Outcome {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(targets.to_vec());
        tokio::time::sleep(self.delay).await;
        (self.answer)(n, targets)
    }
}

fn all(targets: &[SocketAddr], reach: Reach) -> Outcome {
    Ok(targets.iter().map(|t| (*t, reach.clone())).collect())
}

fn blocked(targets: &[SocketAddr]) -> Outcome {
    all(targets, Reach::Blocked("error:EHOSTUNREACH".into()))
}

/// Removes the test's containers and network, also when it fails.
struct Cleanup {
    instance: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        rm_instance_containers(&self.instance);
        let _ = Command::new("docker")
            .args(["network", "rm", &self.instance])
            .output();
    }
}

fn rm_instance_containers(instance: &str) {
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

struct Setup {
    data: tempfile::TempDir,
    instance: String,
    _cleanup: Cleanup,
}

fn setup() -> Option<Setup> {
    if !image_present(TOOL_IMAGE) {
        eprintln!("SKIPPED: Docker or {TOOL_IMAGE} not available");
        return None;
    }
    // At most 15 characters: the network name is the bridge interface name.
    let instance = format!("agt1{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    Some(Setup {
        data: tempfile::tempdir().unwrap(),
        _cleanup: Cleanup {
            instance: instance.clone(),
        },
        instance,
    })
}

impl Setup {
    fn config(&self) -> SandboxConfig {
        let mut c = SandboxConfig::new(TOOL_IMAGE, self.data.path());
        c.runtime = agents_sandbox::test_runtime();
        c.instance = self.instance.clone();
        c.network = self.instance.clone();
        c.platform_port = PLATFORM_PORT;
        c.egress_probe_targets = vec![PRIVATE_TARGET.parse().unwrap()];
        c
    }

    fn sandbox(&self, probe: Arc<Scripted>) -> DockerToolSandbox {
        DockerToolSandbox::connect(self.config())
            .unwrap()
            .with_egress_probe(probe)
    }

    fn agent(&self, name: &str) -> AgentSpec {
        agent_spec_in(self.data.path(), name)
    }
}

fn agent_spec_in(data: &Path, name: &str) -> AgentSpec {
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

/// Start an egress session; return the network mode it got.
async fn egress_start(sandbox: &DockerToolSandbox, agent: &AgentSpec) -> String {
    let run = RunId::new();
    let session = sandbox
        .start(agent, run, NetworkMode::Egress)
        .await
        .unwrap();
    let mode = network_mode_of(run).await;
    session.stop().await.unwrap();
    mode
}

fn gateway_of(network: &str) -> Option<IpAddr> {
    let out = Command::new("docker")
        .args([
            "network",
            "inspect",
            "-f",
            "{{range .IPAM.Config}}{{.Gateway}} {{end}}",
            network,
        ])
        .output()
        .ok()?;
    text(&out.stdout)
        .split_whitespace()
        .filter_map(|g| g.parse::<IpAddr>().ok())
        .find(IpAddr::is_ipv4)
}

/// A probe that cannot run disables egress; the sandbox still starts,
/// without network, and the probe is not retried for every run.
#[tokio::test]
async fn failed_probe_fails_closed_and_is_decided_once() {
    let Some(s) = setup() else { return };
    let probe = Scripted::new(|_, _| Err("image missing".into()));
    let sandbox = s.sandbox(probe.clone());
    let agent = s.agent("gv3e-fail");
    assert_eq!(egress_start(&sandbox, &agent).await, "none");
    assert_eq!(egress_start(&sandbox, &agent).await, "none");
    assert!(sandbox.egress_status().is_unavailable());
    assert_eq!(probe.calls(), 1, "decided once per startup");
    // What was probed: metadata, the gateway on the platform port, the
    // configured private target.
    let seen = probe.seen.lock().unwrap()[0].clone();
    assert!(seen.contains(&METADATA_TARGET), "{seen:?}");
    assert!(seen.contains(&PRIVATE_TARGET.parse().unwrap()), "{seen:?}");
    let gw = gateway_of(&s.instance).expect("egress network exists with a gateway");
    assert!(
        seen.contains(&SocketAddr::new(gw, PLATFORM_PORT)),
        "{seen:?}"
    );
    // A session without network is unaffected.
    let run = RunId::new();
    let session = sandbox.start(&agent, run, NetworkMode::None).await.unwrap();
    assert_eq!(network_mode_of(run).await, "none");
    session.stop().await.unwrap();
}

/// Every way a report can be incomplete or show a reachable target
/// disables egress.
#[tokio::test]
async fn incomplete_or_reaching_reports_fail_closed() {
    let Some(s) = setup() else { return };
    let agent = s.agent("gv3e-reports");
    type Answer = fn(usize, &[SocketAddr]) -> Outcome;
    let cases: Vec<(&str, Answer)> = vec![
        ("empty report", |_, _| Ok(Vec::new())),
        ("metadata missing", |_, t| {
            blocked(
                &t.iter()
                    .copied()
                    .filter(|a| *a != METADATA_TARGET)
                    .collect::<Vec<_>>(),
            )
        }),
        ("configured target missing", |_, t| {
            let private: SocketAddr = PRIVATE_TARGET.parse().unwrap();
            blocked(
                &t.iter()
                    .copied()
                    .filter(|a| *a != private)
                    .collect::<Vec<_>>(),
            )
        }),
        ("metadata refused", |_, t| {
            Ok(t.iter()
                .map(|a| {
                    let r = if *a == METADATA_TARGET {
                        Reach::Refused
                    } else {
                        Reach::Blocked("timeout".into())
                    };
                    (*a, r)
                })
                .collect())
        }),
        ("gateway open", |_, t| {
            Ok(t.iter()
                .map(|a| {
                    let r = if a.port() == PLATFORM_PORT {
                        Reach::Open
                    } else {
                        Reach::Blocked("timeout".into())
                    };
                    (*a, r)
                })
                .collect())
        }),
        ("only unrelated addresses", |_, t| {
            Ok(t.iter()
                .map(|a| {
                    (
                        SocketAddr::new(a.ip(), a.port().wrapping_add(1)),
                        Reach::Blocked("timeout".into()),
                    )
                })
                .collect())
        }),
    ];
    for (what, answer) in cases {
        let probe = Scripted::new(answer);
        let sandbox = s.sandbox(probe.clone());
        assert_eq!(egress_start(&sandbox, &agent).await, "none", "{what}");
        assert!(sandbox.egress_status().is_unavailable(), "{what}");
        assert_eq!(probe.calls(), 1, "{what}");
    }
}

/// A complete all-blocked report attaches the egress network; the
/// configured network keeps inter-container traffic off and its bridge is
/// named after it (the firewall script's target).
#[tokio::test]
async fn passing_probe_attaches_the_egress_network() {
    let Some(s) = setup() else { return };
    let probe = Scripted::new(|_, t| blocked(t));
    let sandbox = s.sandbox(probe.clone());
    assert_eq!(sandbox.egress_status(), EgressStatus::Unchecked);
    let agent = s.agent("gv3e-pass");
    assert_eq!(egress_start(&sandbox, &agent).await, s.instance);
    assert_eq!(sandbox.egress_status(), EgressStatus::Available);
    let out = Command::new("docker")
        .args([
            "network",
            "inspect",
            "-f",
            "{{index .Options \"com.docker.network.bridge.name\"}} \
             {{index .Options \"com.docker.network.bridge.enable_icc\"}}",
            &s.instance,
        ])
        .output()
        .unwrap();
    assert_eq!(
        text(&out.stdout).trim(),
        format!("{} false", s.instance),
        "fixed interface name, ICC off"
    );
    // Network none stays none.
    let run = RunId::new();
    let session = sandbox.start(&agent, run, NetworkMode::None).await.unwrap();
    assert_eq!(network_mode_of(run).await, "none");
    session.stop().await.unwrap();
    assert_eq!(probe.calls(), 1);
}

/// Concurrent first starts share one probe.
#[tokio::test]
async fn concurrent_starts_share_one_probe() {
    let Some(s) = setup() else { return };
    let probe = Arc::new(Scripted {
        calls: AtomicUsize::new(0),
        seen: Mutex::new(Vec::new()),
        answer: Box::new(|_, _| Err("cannot run".into())),
        delay: Duration::from_millis(800),
    });
    let sandbox = Arc::new(s.sandbox(probe.clone()));
    let mut tasks = Vec::new();
    for i in 0..4 {
        let sandbox = sandbox.clone();
        let agent = s.agent(&format!("gv3e-conc{i}"));
        tasks.push(tokio::spawn(async move {
            let run = RunId::new();
            let session = sandbox
                .start(&agent, run, NetworkMode::Egress)
                .await
                .unwrap();
            let mode = network_mode_of(run).await;
            session.stop().await.unwrap();
            mode
        }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap(), "none");
    }
    assert_eq!(probe.calls(), 1);
}

/// The egress network vanished (an operator removed it): it is recreated
/// with the fixed interface name and probed again; a failing second probe
/// disables egress from then on.
#[tokio::test]
async fn recreated_network_is_probed_again() {
    let Some(s) = setup() else { return };
    // First probe passes, every later one reports the gateway reachable.
    let probe = Scripted::new(|n, t| {
        if n == 0 {
            blocked(t)
        } else {
            all(t, Reach::Refused)
        }
    });
    let sandbox = s.sandbox(probe.clone());
    let agent = s.agent("gv3e-recreate");
    assert_eq!(egress_start(&sandbox, &agent).await, s.instance);
    assert_eq!(probe.calls(), 1);

    let out = Command::new("docker")
        .args(["network", "rm", &s.instance])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));

    // The run that discovers the missing network may fail; within two
    // starts the network is back and the new probe decided.
    let mut mode = None;
    let mut errors = Vec::new();
    for _ in 0..2 {
        let run = RunId::new();
        match sandbox.start(&agent, run, NetworkMode::Egress).await {
            Ok(session) => {
                mode = Some(network_mode_of(run).await);
                session.stop().await.unwrap();
                break;
            }
            Err(e) => errors.push(e.to_string()),
        }
    }
    assert_eq!(
        mode.as_deref(),
        Some("none"),
        "second probe failed: no network; start errors: {errors:?}"
    );
    assert_eq!(probe.calls(), 2, "probed again after the recreation");
    assert!(sandbox.egress_status().is_unavailable());
    let out = Command::new("docker")
        .args([
            "network",
            "inspect",
            "-f",
            "{{index .Options \"com.docker.network.bridge.name\"}}",
            &s.instance,
        ])
        .output()
        .unwrap();
    assert_eq!(text(&out.stdout).trim(), s.instance, "network recreated");
}

/// The default Docker probe: on the egress network, with the tool sandbox's
/// runtime, unprivileged; it finds the host reachable (no firewall rules
/// exist for this test network) and leaves no container behind.
#[tokio::test]
async fn real_probe_runs_like_a_sandbox_and_detects_the_unprotected_host() {
    let Some(s) = setup() else { return };
    let mut config = s.config();
    config.egress_probe_targets.clear();
    let sandbox = Arc::new(DockerToolSandbox::connect(config).unwrap());
    // Nothing listens on the platform port: the host answers with a reset
    // ("refused"), which counts as reached.
    let check = {
        let sandbox = sandbox.clone();
        tokio::spawn(async move { sandbox.check_egress().await })
    };
    // Catch the probe container while it runs.
    let mut seen = None;
    for _ in 0..300 {
        let out = Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={LABEL_INSTANCE}={}", s.instance),
                "--filter",
                "label=agents-hosting.purpose=egress-probe",
            ])
            .output()
            .unwrap();
        if let Some(id) = text(&out.stdout).split_whitespace().next()
            && let Ok(c) = docker().inspect_container(id, None).await
        {
            seen = Some(c);
            break;
        }
        if check.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let status = check.await.unwrap();
    let c = seen.expect("the probe container was observed");
    let host = c.host_config.unwrap();
    assert_eq!(
        host.runtime.as_deref(),
        Some(agents_sandbox::test_runtime().as_str()),
        "same runtime as the sandboxes"
    );
    assert_eq!(host.network_mode.as_deref(), Some(s.instance.as_str()));
    assert_ne!(host.privileged, Some(true));
    let user = c.config.unwrap().user.unwrap_or_default();
    assert!(
        !user.is_empty() && !user.starts_with("0:") && user != "0" && user != "root",
        "probe runs unprivileged: {user:?}"
    );
    let EgressStatus::Unavailable { reason } = &status else {
        panic!("no firewall for this network: the probe must fail: {status:?}");
    };
    let gw = gateway_of(&s.instance).unwrap();
    assert!(
        reason.contains(&format!("{gw}:{PLATFORM_PORT}")),
        "the gateway is named: {reason}"
    );
    // Nothing left behind.
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={LABEL_INSTANCE}={}", s.instance),
        ])
        .output()
        .unwrap();
    assert!(text(&out.stdout).trim().is_empty(), "{}", text(&out.stdout));
    // And the sandbox runs without network.
    let agent = s.agent("gv3e-real");
    assert_eq!(egress_start(&sandbox, &agent).await, "none");
}

fn is_rfc1918(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(_) => false,
    }
}

/// D7 / task 4.4: the probe tries the metadata service, the bridge gateway
/// on the platform port **and one RFC 1918 address** by default, also on a
/// host whose own address is public (bare metal, many VPS) and without any
/// `egress_probe_targets`.
#[test]
fn default_probe_covers_an_rfc1918_address_on_a_public_host() {
    let mut c = SandboxConfig::new(TOOL_IMAGE, "/d");
    c.platform_port = 8080;
    let gateway: IpAddr = "172.30.0.1".parse().unwrap();
    let public_host: IpAddr = "203.0.113.10".parse().unwrap();
    let targets = probe_targets(&c, Some(gateway), Some(public_host)).unwrap();
    let addrs: Vec<SocketAddr> = targets.iter().map(|t| t.addr).collect();
    assert!(addrs.contains(&METADATA_TARGET), "{addrs:?}");
    assert!(addrs.contains(&SocketAddr::new(gateway, 8080)), "{addrs:?}");
    assert!(
        addrs
            .iter()
            .any(|a| is_rfc1918(a.ip()) && a.ip() != gateway),
        "no RFC 1918 address besides the bridge gateway is probed: {addrs:?}"
    );
}
