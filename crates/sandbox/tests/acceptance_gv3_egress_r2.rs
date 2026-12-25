//! gvisor-sandbox task 4.4 / design D7 acceptance (independent tester,
//! round 2): attacks on the egress decision, on any Docker engine (macOS
//! OrbStack included).
//!
//! - The decision must only ever cover the network that was probed: when
//!   the egress network is removed and recreated by someone else (e.g. an
//!   operator's `docker network create` with Docker's defaults: inter-
//!   container traffic allowed, default `br-…` interface the firewall does
//!   not match), an egress sandbox must not be attached to it unprobed.
//! - The real Docker probe must fail closed when its output does not give a
//!   result for a target: a probe program that reports `missing` (what the
//!   probe prints for a target whose check thread died) must not enable
//!   egress. A fake
//!   `python3` in a throw-away image derived from the tool image plays the
//!   broken probe.
//!
//! The runtime is `AGENTS_TEST_RUNTIME` (runsc in the Lima VM).

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agents_core::sandbox::{EgressStatus, NetworkMode, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{DockerToolSandbox, EgressProbe, LABEL_INSTANCE, Reach, SandboxConfig};
use async_trait::async_trait;
use common::{containers_of_run, docker, image_present, text};

const TOOL_IMAGE: &str = "agents-tools:dev";
const PLATFORM_PORT: u16 = 18_379;

type Outcome = Result<Vec<(SocketAddr, Reach)>, String>;

/// A probe that reports every target blocked and counts its calls.
struct CountingBlocked(AtomicUsize);

#[async_trait]
impl EgressProbe for CountingBlocked {
    async fn probe(&self, targets: &[SocketAddr]) -> Outcome {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(targets
            .iter()
            .map(|t| (*t, Reach::Blocked("error:EHOSTUNREACH".into())))
            .collect())
    }
}

struct Cleanup {
    instance: String,
    images: Vec<String>,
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
        let _ = Command::new("docker")
            .args(["network", "rm", &self.instance])
            .output();
        for image in &self.images {
            let _ = Command::new("docker").args(["rmi", "-f", image]).output();
        }
    }
}

fn instance() -> String {
    // At most 15 characters: the network name is the bridge interface name.
    format!("agr2{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
}

fn config(instance: &str, image: &str, data: &Path) -> SandboxConfig {
    let mut c = SandboxConfig::new(image, data);
    c.runtime = agents_sandbox::test_runtime();
    c.instance = instance.to_owned();
    c.network = instance.to_owned();
    c.platform_port = PLATFORM_PORT;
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

fn network_option(network: &str, key: &str) -> String {
    let out = Command::new("docker")
        .args([
            "network",
            "inspect",
            "-f",
            &format!("{{{{index .Options \"{key}\"}}}}"),
            network,
        ])
        .output()
        .unwrap();
    text(&out.stdout).trim().to_owned()
}

/// Someone else removes the egress network and creates one with the same
/// name but Docker's defaults. The platform's earlier "available" decision
/// was about the old network; a sandbox must not join the new one unless
/// it was probed (and the platform's isolation settings restored).
#[tokio::test]
async fn externally_recreated_egress_network_is_not_trusted_unprobed() {
    if !image_present(TOOL_IMAGE) {
        eprintln!("SKIPPED: Docker or {TOOL_IMAGE} not available");
        return;
    }
    let inst = instance();
    let _cleanup = Cleanup {
        instance: inst.clone(),
        images: Vec::new(),
    };
    let data = tempfile::tempdir().unwrap();
    let probe = Arc::new(CountingBlocked(AtomicUsize::new(0)));
    let sandbox = DockerToolSandbox::connect(config(&inst, TOOL_IMAGE, data.path()))
        .unwrap()
        .with_egress_probe(probe.clone());
    let agent = agent(data.path(), "gv3r2-extnet");

    // Control: probed once, attached to the platform's network.
    let run = RunId::new();
    let session = sandbox
        .start(&agent, run, NetworkMode::Egress)
        .await
        .unwrap();
    assert_eq!(network_mode_of(run).await, inst);
    session.stop().await.unwrap();
    assert_eq!(probe.0.load(Ordering::SeqCst), 1);
    assert_eq!(sandbox.egress_status(), EgressStatus::Available);

    // Replaced behind the platform's back (nothing is attached right now).
    let out = Command::new("docker")
        .args(["network", "rm", &inst])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = Command::new("docker")
        .args(["network", "create", &inst])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_ne!(
        network_option(&inst, "com.docker.network.bridge.enable_icc"),
        "false",
        "precondition: the foreign network allows inter-container traffic"
    );

    let run = RunId::new();
    let started = sandbox.start(&agent, run, NetworkMode::Egress).await;
    let Ok(session) = started else {
        // Refusing the start is safe.
        return;
    };
    let mode = network_mode_of(run).await;
    session.stop().await.unwrap();
    if mode == "none" {
        return;
    }
    assert_eq!(mode, inst, "an egress sandbox joins the egress network");
    // Attached: then the platform must have noticed the new network, probed
    // it again and restored its isolation settings (inter-container traffic
    // disabled, the interface the host firewall matches).
    assert_eq!(
        probe.0.load(Ordering::SeqCst),
        2,
        "an egress sandbox was attached to a recreated egress network that was never probed"
    );
    assert_eq!(
        network_option(&inst, "com.docker.network.bridge.enable_icc"),
        "false",
        "an egress sandbox was attached to a network that allows inter-container traffic"
    );
    assert_eq!(
        network_option(&inst, "com.docker.network.bridge.name"),
        inst,
        "an egress sandbox was attached to a bridge the host firewall does not match"
    );
}

/// Build `tag` from the tool image with a fake `python3` first on `PATH`
/// that prints `lines` (a shell snippet; `$t` is each target) for every
/// target, then the probe's end marker.
fn build_fake_probe_image(tag: &str, per_target: &str) -> bool {
    let script =
        format!("#!/bin/sh\nshift 2\nfor t in \"$@\"; do\n{per_target}\ndone\necho PROBE-DONE\n");
    // The script goes in through the build context (a file next to the
    // Dockerfile), so no quoting games in RUN.
    let ctx = tempfile::tempdir().unwrap();
    std::fs::write(ctx.path().join("python3"), script).unwrap();
    std::fs::write(
        ctx.path().join("Dockerfile"),
        format!(
            "FROM {TOOL_IMAGE}\nUSER root\nCOPY --chmod=755 python3 /fakebin/python3\n\
             ENV PATH=/fakebin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\n\
             USER agent\n"
        ),
    )
    .unwrap();
    let out = Command::new("docker")
        .args(["build", "-q", "-t", tag])
        .arg(ctx.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    if !out.status.success() {
        eprintln!("docker build {tag} failed: {}", text(&out.stderr));
    }
    out.status.success()
}

async fn status_with_fake_probe(per_target: &str, label: &str) -> (EgressStatus, String) {
    let inst = instance();
    let tag = format!("agents-test-fakeprobe-r2:{inst}");
    let _cleanup = Cleanup {
        instance: inst.clone(),
        images: vec![tag.clone()],
    };
    assert!(build_fake_probe_image(&tag, per_target), "{label}: build");
    let data = tempfile::tempdir().unwrap();
    // The real Docker probe (no injected one), with the fake image.
    let sandbox = DockerToolSandbox::connect(config(&inst, &tag, data.path())).unwrap();
    let status = sandbox.check_egress().await;
    let agent = agent(data.path(), "gv3r2-fake");
    let run = RunId::new();
    let session = sandbox
        .start(&agent, run, NetworkMode::Egress)
        .await
        .unwrap();
    let mode = network_mode_of(run).await;
    session.stop().await.unwrap();
    (status, mode)
}

/// A probe that finished but has no result for the targets ("missing" is
/// what the probe program itself prints when a target's check died) must
/// not count as "every target blocked".
#[tokio::test]
async fn probe_without_results_for_its_targets_fails_closed() {
    if !image_present(TOOL_IMAGE) {
        eprintln!("SKIPPED: Docker or {TOOL_IMAGE} not available");
        return;
    }
    // Control: the fake image works as a probe and a blocked report passes,
    // so the cases below test the decision, not the harness.
    let (status, mode) =
        status_with_fake_probe("echo \"PROBE $t error:EHOSTUNREACH\"", "control").await;
    assert_eq!(status, EgressStatus::Available, "control: {status:?}");
    assert_ne!(mode, "none", "control");

    let (status, mode) = status_with_fake_probe("echo \"PROBE $t missing\"", "missing").await;
    assert!(
        status.is_unavailable(),
        "a probe that reported no result ('missing') for every target enabled egress: {status:?}"
    );
    assert_eq!(mode, "none");
}
