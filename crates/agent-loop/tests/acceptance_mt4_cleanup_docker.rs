//! Black-box acceptance tests (wave 4a cleanup track) with the real Docker
//! tool sandbox: when `AgentLoop::run` returns after an interruption at any
//! point of the container's creation, start or use, the run's container is
//! already gone (checked immediately, no polling), also under parallel load.
//! Skipped when Docker is absent.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::testing::tool_use_response;
use agents_agent_loop::{AgentLoop, RunResult};
use agents_core::RunId;
use agents_core::sandbox::ToolSandbox;
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, LABEL_RUN, SandboxConfig};
use common::*;
use serde_json::json;

const TOOL_IMAGE: &str = "agents-tools:dev";

fn docker_available() -> bool {
    Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ensure_image() {
    let present = Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success());
    if !present {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        let ok = Command::new("docker")
            .args(["build", "-q", "-t", TOOL_IMAGE])
            .arg(&dir)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "cannot build {TOOL_IMAGE}");
    }
}

fn containers(label: &str) -> Vec<String> {
    let out = Command::new("docker")
        .args(["ps", "-aq", "--filter", &format!("label={label}")])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn run_containers(run_id: RunId) -> Vec<String> {
    containers(&format!("{LABEL_RUN}={run_id}"))
}

struct Env {
    sandbox: Arc<DockerToolSandbox>,
    instance: String,
}

impl Env {
    fn new(data_dir: &Path) -> Option<Self> {
        if !docker_available() {
            eprintln!("skipping: Docker not reachable");
            return None;
        }
        ensure_image();
        let instance = format!("mt4c{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir);
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-mt4c-{instance}");
        config.instance = instance.clone();
        Some(Self {
            sandbox: Arc::new(DockerToolSandbox::connect(config).unwrap()),
            instance,
        })
    }

    fn dyn_sandbox(&self) -> Arc<dyn ToolSandbox> {
        self.sandbox.clone()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for id in containers(&format!("{LABEL_INSTANCE}={}", self.instance)) {
            let _ = Command::new("docker").args(["rm", "-f", &id]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.sandbox.config().network])
            .output();
    }
}

fn push_shell(h: &Harness) {
    h.provider.push_response(tool_use_response(&[(
        "s",
        "shell",
        json!({"command": "sleep 600"}),
    )]));
}

/// Several runs at once, each interrupted (alternately by timeout and by
/// cancellation) at a different delay; every run's container must be gone
/// at the moment that run returns, while other runs are still creating
/// theirs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_runs_interrupted_during_start_leave_no_container_on_return() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    h.agent.workspace_dir = data
        .join("agents")
        .join(h.agent.id.as_str())
        .join("workspace");
    let Some(env) = Env::new(&data) else { return };

    let mut leaked = Vec::new();
    for round in 0..3u64 {
        let mut runs = Vec::new();
        for i in 0..8u64 {
            let run_id = RunId::new();
            let at = Duration::from_millis(round * 37 + i * 90);
            let by_timeout = (i + round) % 2 == 0;
            push_shell(&h);
            let mut limits = h.limits;
            limits.run_timeout = if by_timeout {
                at
            } else {
                Duration::from_secs(30)
            };
            let agent_loop = AgentLoop::new(
                Arc::new(h.provider.clone()),
                h.store.clone(),
                h.pricing.clone(),
                limits,
            );
            let mut input = h.input_with(
                run_id,
                thread(&format!("r{round}i{i}")),
                "go",
                vec![Arc::new(ShellTool)],
            );
            input.sandbox = env.dyn_sandbox();
            runs.push(async move {
                let out = if by_timeout {
                    agent_loop.run(input).await
                } else {
                    agent_loop.run_until(input, tokio::time::sleep(at)).await
                };
                let left = !run_containers(run_id).is_empty();
                (at, by_timeout, out.result, left)
            });
        }
        for (at, by_timeout, result, left) in futures::future::join_all(runs).await {
            let expected = if by_timeout {
                RunResult::TimedOut
            } else {
                RunResult::Cancelled
            };
            assert_eq!(result, expected, "at {at:?}");
            if left {
                leaked.push((at, by_timeout));
            }
        }
    }
    assert!(
        leaked.is_empty(),
        "containers left when the run returned (delay, by timeout): {leaked:?}"
    );
    assert!(
        containers(&format!("{LABEL_INSTANCE}={}", env.instance)).is_empty(),
        "no container of this instance remains"
    );
}

/// The original flaky scenario, repeated: a run that times out while its
/// tool runs leaves no container at the moment it returns.
#[tokio::test]
async fn repeated_timeouts_during_exec_leave_no_container_on_return() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    h.agent.workspace_dir = data
        .join("agents")
        .join(h.agent.id.as_str())
        .join("workspace");
    let Some(env) = Env::new(&data) else { return };
    h.limits.run_timeout = Duration::from_secs(2);
    for i in 0..4 {
        push_shell(&h);
        let run_id = RunId::new();
        let mut input = h.input_with(
            run_id,
            thread(&format!("x{i}")),
            "go",
            vec![Arc::new(ShellTool)],
        );
        input.sandbox = env.dyn_sandbox();
        let out = h.agent_loop().run(input).await;
        assert_eq!(out.result, RunResult::TimedOut);
        assert!(
            run_containers(run_id).is_empty(),
            "iteration {i}: container left after timeout"
        );
    }
}
