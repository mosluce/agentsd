//! Round 2 Docker acceptance tests for the loop engine with the real
//! `DockerToolSandbox` (image `agents-tools:dev`): container reuse within a
//! run, exec timeout, hardening against sandbox escape, and container removal
//! on non-success exit paths. Skipped when Docker is not reachable.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agents_agent_loop::RunResult;
use agents_agent_loop::testing::{text_response, tool_use_response, usage};
use agents_core::sandbox::ToolSandbox;
use agents_core::{AgentSpec, RunId};
use agents_model::ProviderError;
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, LABEL_RUN, SandboxConfig};
use common::*;
use serde_json::{Value, json};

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
        let instance = format!("r2{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir);
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-r2-{instance}");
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

fn set_workspace(agent: &mut AgentSpec, data_dir: &Path) {
    agent.workspace_dir = data_dir
        .join("agents")
        .join(agent.id.as_str())
        .join("workspace");
    std::fs::create_dir_all(&agent.workspace_dir).unwrap();
}

fn push_shell(h: &Harness, calls: &[(&str, &str)]) {
    let owned: Vec<(&str, &str, Value)> = calls
        .iter()
        .map(|(id, cmd)| (*id, "shell", json!({"command": cmd})))
        .collect();
    h.provider.push_response(tool_use_response(&owned));
}

async fn run_shell(
    h: &Harness,
    env: &Env,
    run_id: RunId,
    key: &str,
) -> agents_agent_loop::RunOutcome {
    let mut input = h.input_with(run_id, thread(key), "go", vec![Arc::new(ShellTool)]);
    input.sandbox = env.dyn_sandbox();
    h.agent_loop().run(input).await
}

#[tokio::test]
async fn one_container_per_run_tmp_is_per_run_workspace_persists() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    let Some(env) = Env::new(&data) else { return };

    push_shell(
        &h,
        &[(
            "a",
            "echo run1 > /tmp/scratch && echo kept > /workspace/keep && hostname",
        )],
    );
    push_shell(&h, &[("b", "cat /tmp/scratch && hostname")]);
    h.provider.push_response(text_response("done"));
    let run1 = RunId::new();
    let out = run_shell(&h, &env, run1, "reuse").await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let reqs = h.provider.requests();
    let first = last_tool_results(&reqs[1])[0]["content"]
        .as_str()
        .unwrap()
        .trim()
        .to_owned();
    let second = last_tool_results(&reqs[2])[0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        second.starts_with("run1\n"),
        "tool calls of one run share /tmp: {second}"
    );
    assert!(
        second.trim().ends_with(&first),
        "same container: {first} vs {second}"
    );
    assert!(run_containers(run1).is_empty());

    push_shell(&h, &[("c", "cat /tmp/scratch; cat /workspace/keep")]);
    h.provider.push_response(text_response("done"));
    let run2 = RunId::new();
    let out2 = run_shell(&h, &env, run2, "reuse").await;
    assert!(out2.result.is_success(), "{:?}", out2.result);
    let res = &last_tool_results(h.provider.requests().last().unwrap())[0];
    let text = res["content"].as_str().unwrap();
    assert!(
        !text.contains("run1"),
        "/tmp must not survive the run: {text}"
    );
    assert!(text.contains("kept"), "/workspace persists: {text}");
    assert!(run_containers(run2).is_empty());
}

#[tokio::test]
async fn exec_timeout_kills_the_command_and_the_loop_continues() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    h.limits.exec_timeout = Duration::from_secs(2);
    h.limits.run_timeout = Duration::from_secs(60);
    let Some(env) = Env::new(&data) else { return };

    push_shell(&h, &[("slow", "sleep 120"), ("after", "echo still-alive")]);
    h.provider
        .push_response(text_response("handled the timeout"));
    let run_id = RunId::new();
    let started = Instant::now();
    let out = run_shell(&h, &env, run_id, "exect").await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "handled the timeout".into(),
            incomplete: false
        }
    );
    assert!(
        started.elapsed() < Duration::from_secs(45),
        "exec timeout not enforced: {:?}",
        started.elapsed()
    );
    let res = last_tool_results(&h.provider.requests()[1]);
    assert_eq!(res[0]["is_error"], true, "{}", res[0]);
    assert_eq!(res[1]["is_error"], false, "{}", res[1]);
    assert_eq!(res[1]["content"], "still-alive\n");
    assert!(run_containers(run_id).is_empty());
}

#[tokio::test]
async fn sandbox_is_hardened_against_escape() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    let Some(env) = Env::new(&data) else { return };

    push_shell(
        &h,
        &[
            ("uid", "id -u"),
            ("caps", "grep CapEff /proc/self/status"),
            (
                "sock",
                "ls /var/run/docker.sock /run/docker.sock 2>&1; echo done",
            ),
            ("rofs", "touch /etc/escape 2>&1 || echo READONLY"),
            (
                "db",
                "find / -name 'agents.db*' -not -path '/proc/*' 2>/dev/null | head; echo end",
            ),
        ],
    );
    h.provider.push_response(text_response("checked"));
    let run_id = RunId::new();
    let out = run_shell(&h, &env, run_id, "hard").await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let res = last_tool_results(&h.provider.requests()[1]);
    let text = |i: usize| res[i]["content"].as_str().unwrap().to_owned();
    assert_ne!(text(0).trim(), "0", "runs as root");
    let cap = text(1);
    assert!(
        cap.trim().ends_with("0000000000000000"),
        "capabilities not dropped: {cap}"
    );
    assert!(
        !text(2)
            .lines()
            .any(|l| l.contains("docker.sock") && !l.contains("No such")),
        "docker socket visible: {}",
        text(2)
    );
    assert!(
        text(3).contains("READONLY"),
        "root fs writable: {}",
        text(3)
    );
    assert_eq!(
        text(4).trim(),
        "end",
        "platform database visible in sandbox: {}",
        text(4)
    );
    assert!(run_containers(run_id).is_empty());
}

#[tokio::test]
async fn container_removed_on_step_limit_and_provider_error() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    h.limits.max_model_calls = 1;
    let Some(env) = Env::new(&data) else { return };

    push_shell(&h, &[("a", "echo hi")]);
    let run1 = RunId::new();
    let out = run_shell(&h, &env, run1, "exit1").await;
    assert_eq!(out.result, RunResult::StepLimit { model_calls: 1 });
    assert!(run_containers(run1).is_empty(), "leaked on step limit");

    h.limits.max_model_calls = 5;
    push_shell(&h, &[("b", "echo hi")]);
    h.provider.push_error(
        ProviderError::QuotaExhausted("credit balance too low".into()),
        vec![usage(5, 0)],
    );
    let run2 = RunId::new();
    let out = run_shell(&h, &env, run2, "exit2").await;
    assert!(
        matches!(
            out.result,
            RunResult::ProviderError(ProviderError::QuotaExhausted(_))
        ),
        "{:?}",
        out.result
    );
    assert!(run_containers(run2).is_empty(), "leaked on provider error");
    assert_history_valid(&h.history(out.conversation_id.unwrap()).await);
}
