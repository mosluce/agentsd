//! The loop with the real Docker tool sandbox (task 6.4): tool output reaches
//! the model, and the run's container is removed after a normal run and after
//! a timeout. Uses the tool image `agents-tools:dev` (built from
//! `images/tools` when missing). Skipped when no Docker engine is reachable.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::RunResult;
use agents_agent_loop::history::INTERRUPTED;
use agents_agent_loop::testing::{text_response, tool_use_response};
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

fn ensure_tool_image() {
    let present = Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success());
    if present {
        return;
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
    let status = Command::new("docker")
        .args(["build", "-q", "-t", TOOL_IMAGE])
        .arg(&dir)
        .status();
    assert!(
        status.is_ok_and(|s| s.success()),
        "cannot build {TOOL_IMAGE}; run `docker build -t {TOOL_IMAGE} images/tools`"
    );
}

fn containers_of_run(run_id: RunId) -> Vec<String> {
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={LABEL_RUN}={run_id}"),
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// A Docker sandbox with its own instance label and network, cleaned up on
/// drop.
struct DockerEnv {
    sandbox: Arc<DockerToolSandbox>,
    instance: String,
}

impl DockerEnv {
    fn new(data_dir: &Path) -> Option<Self> {
        if !docker_available() {
            eprintln!("skipping: no Docker engine reachable");
            return None;
        }
        ensure_tool_image();
        let instance = format!("loop{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir);
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-loop-{instance}");
        config.instance = instance.clone();
        Some(Self {
            sandbox: Arc::new(DockerToolSandbox::connect(config).unwrap()),
            instance,
        })
    }
}

impl Drop for DockerEnv {
    fn drop(&mut self) {
        let label = format!("label={LABEL_INSTANCE}={}", self.instance);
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

fn workspace_harness(h: &mut Harness) {
    h.agent.workspace_dir = h
        .dir
        .path()
        .join("agents")
        .join(h.agent.id.as_str())
        .join("workspace");
}

#[tokio::test]
async fn tool_output_from_container_and_container_removed_after_run() {
    let mut h = Harness::new().await;
    workspace_harness(&mut h);
    let Some(env) = DockerEnv::new(h.dir.path()) else {
        return;
    };
    h.provider.push_response(tool_use_response(&[(
        "w",
        "shell",
        json!({"command": "echo hello > note.txt && pwd && cat note.txt"}),
    )]));
    h.provider.push_response(text_response("wrote the note"));

    let run_id = RunId::new();
    let mut input = h.input_with(
        run_id,
        thread("d1"),
        "write a note",
        vec![Arc::new(ShellTool)],
    );
    input.sandbox = env.sandbox.clone() as Arc<dyn ToolSandbox>;
    let out = h.agent_loop().run(input).await;
    assert!(
        matches!(out.result, RunResult::Reply { .. }),
        "{:?}",
        out.result
    );

    let result = &last_tool_results(&h.provider.requests()[1])[0];
    assert_eq!(result["is_error"], false, "{result}");
    assert_eq!(result["content"], "/workspace\nhello\n");
    assert!(h.agent.workspace_dir.join("note.txt").exists());
    assert!(
        containers_of_run(run_id).is_empty(),
        "container must be removed"
    );
}

#[tokio::test]
async fn container_is_removed_after_timeout() {
    let mut h = Harness::new().await;
    workspace_harness(&mut h);
    h.limits.run_timeout = Duration::from_secs(5);
    let Some(env) = DockerEnv::new(h.dir.path()) else {
        return;
    };
    h.provider.push_response(tool_use_response(&[(
        "s",
        "shell",
        json!({"command": "sleep 300"}),
    )]));

    let run_id = RunId::new();
    let mut input = h.input_with(run_id, thread("d2"), "wait", vec![Arc::new(ShellTool)]);
    input.sandbox = env.sandbox.clone() as Arc<dyn ToolSandbox>;
    let started = std::time::Instant::now();
    let out = h.agent_loop().run(input).await;
    assert_eq!(out.result, RunResult::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(60));
    assert!(
        containers_of_run(run_id).is_empty(),
        "container must be removed after timeout"
    );

    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);
    assert_eq!(history.last().unwrap().content[0]["content"], INTERRUPTED);
}
