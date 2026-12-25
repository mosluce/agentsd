//! gvisor-sandbox track A acceptance (independent tester, round 1): the
//! runtime of real tool containers (tasks 1.3, 2.1).
//!
//! - the library default is gVisor and the test switch defaults to `runc`
//!   unless `AGENTS_TEST_RUNTIME` is set;
//! - a container started with the test runtime carries that runtime and
//!   every hardening option, as the engine reports it (`docker inspect`);
//! - asking for `runsc` on an engine without it fails the start and leaves
//!   no container behind: never a silent fallback to `runc`.
//!
//! Docker tests are skipped when no engine is reachable.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Once;
use std::time::Duration;

use agents_core::RunId;
use agents_core::sandbox::{ExecRequest, NetworkMode, Termination, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_sandbox::{
    DEFAULT_RUNTIME, DockerToolSandbox, LABEL_INSTANCE, SandboxConfig, TEST_RUNTIME_ENV,
};
use common::{image_present, text};

const TOOL_IMAGE: &str = "agents-tools:dev";

fn docker_available() -> bool {
    Command::new("docker")
        .arg("info")
        .output()
        .is_ok_and(|o| o.status.success())
}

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

fn containers_of_instance(instance: &str) -> Vec<String> {
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={LABEL_INSTANCE}={instance}"),
        ])
        .output()
        .unwrap();
    text(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

struct Cleanup(String);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for id in containers_of_instance(&self.0) {
            let _ = Command::new("docker").args(["rm", "-f", &id]).output();
        }
    }
}

fn instance() -> String {
    format!("gv1t{}", &uuid::Uuid::new_v4().simple().to_string()[..10])
}

fn engine_has(runtime: &str) -> bool {
    Command::new("docker")
        .args([
            "info",
            "--format",
            "{{range $k, $v := .Runtimes}}{{$k}} {{end}}",
        ])
        .output()
        .is_ok_and(|o| text(&o.stdout).split_whitespace().any(|r| r == runtime))
}

fn inspect(id: &str, format: &str) -> String {
    let out = Command::new("docker")
        .args(["inspect", "-f", format, id])
        .output()
        .unwrap();
    text(&out.stdout).trim().to_owned()
}

#[test]
fn library_default_is_runsc_and_test_switch_defaults_to_runc() {
    assert_eq!(DEFAULT_RUNTIME, "runsc");
    assert_eq!(SandboxConfig::new("img", "/d").runtime, "runsc");
    assert_eq!(TEST_RUNTIME_ENV, "AGENTS_TEST_RUNTIME");
    match std::env::var(TEST_RUNTIME_ENV) {
        Ok(v) if !v.trim().is_empty() => assert_eq!(agents_sandbox::test_runtime(), v.trim()),
        _ => assert_eq!(agents_sandbox::test_runtime(), "runc"),
    }
}

#[tokio::test]
async fn container_has_the_test_runtime_and_every_hardening_option() {
    if !docker_available() {
        eprintln!("skipped: no Docker engine reachable");
        return;
    }
    build_tool_image();
    let inst = instance();
    let _cleanup = Cleanup(inst.clone());
    let data_dir = tempfile::tempdir().unwrap();
    let runtime = agents_sandbox::test_runtime();
    let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
    config.runtime = runtime.clone();
    config.instance = inst.clone();
    let sandbox = DockerToolSandbox::connect(config).unwrap();

    let mut agent = agent_spec(&format!("{inst}-a"));
    agent.workspace_dir = data_dir.path().join("agents").join("a").join("workspace");
    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    let ids = containers_of_instance(&inst);
    assert_eq!(ids.len(), 1, "{ids:?}");
    let id = &ids[0];

    assert_eq!(inspect(id, "{{.HostConfig.Runtime}}"), runtime);
    assert!(inspect(id, "{{json .HostConfig.CapDrop}}").contains("ALL"));
    assert!(inspect(id, "{{json .HostConfig.SecurityOpt}}").contains("no-new-privileges"));
    assert_eq!(inspect(id, "{{.HostConfig.ReadonlyRootfs}}"), "true");
    assert_eq!(inspect(id, "{{.HostConfig.Privileged}}"), "false");
    assert_eq!(inspect(id, "{{.HostConfig.Init}}"), "true");
    assert_eq!(inspect(id, "{{.HostConfig.NetworkMode}}"), "none");

    let out = session
        .exec(
            ExecRequest::shell("id -u; echo ok > /workspace/f && cat /workspace/f"),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert_eq!(out.termination, Termination::Exited);
    assert_eq!(out.exit_code, Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.contains("ok"), "{stdout}");
    assert_ne!(
        stdout.lines().next().unwrap_or("").trim(),
        "0",
        "never root"
    );

    session.stop().await.unwrap();
    assert!(containers_of_instance(&inst).is_empty());
}

#[tokio::test]
async fn runsc_on_an_engine_without_it_fails_and_never_falls_back() {
    if !docker_available() {
        eprintln!("skipped: no Docker engine reachable");
        return;
    }
    if engine_has("runsc") {
        eprintln!("skipped: the engine has runsc registered");
        return;
    }
    build_tool_image();
    let inst = instance();
    let _cleanup = Cleanup(inst.clone());
    let data_dir = tempfile::tempdir().unwrap();
    let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
    config.runtime = "runsc".to_owned();
    config.instance = inst.clone();
    let sandbox = DockerToolSandbox::connect(config).unwrap();

    let registered = sandbox.registered_runtimes().await.unwrap();
    assert!(!registered.iter().any(|r| r == "runsc"), "{registered:?}");
    assert!(registered.iter().any(|r| r == "runc"), "{registered:?}");

    let mut agent = agent_spec(&format!("{inst}-a"));
    agent.workspace_dir = data_dir.path().join("agents").join("a").join("workspace");
    let started = sandbox.start(&agent, RunId::new(), NetworkMode::None).await;
    if let Ok(session) = started {
        // A container came up although runsc does not exist: whatever it
        // runs under, that is a fallback.
        let ids = containers_of_instance(&inst);
        let runtimes: Vec<String> = ids
            .iter()
            .map(|id| inspect(id, "{{.HostConfig.Runtime}}"))
            .collect();
        let _ = session.stop().await;
        panic!("start with runsc succeeded on an engine without runsc: {runtimes:?}");
    }
    // Nothing is left running under another runtime.
    let leftovers: Vec<(String, String)> = containers_of_instance(&inst)
        .into_iter()
        .map(|id| {
            let state = inspect(&id, "{{.State.Status}} {{.HostConfig.Runtime}}");
            (id, state)
        })
        .collect();
    assert!(
        leftovers.iter().all(|(_, s)| !s.starts_with("running")),
        "a container runs although runsc is missing: {leftovers:?}"
    );
}
