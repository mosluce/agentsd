//! Black-box acceptance tests of the loop with the real Docker tool sandbox
//! (task 6.4 plus isolation / secret handling). Uses `agents-tools:dev`
//! (built from `images/tools` when missing); skipped when Docker is absent.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_agent_loop::{MessageContext, RunInput, RunResult};
use agents_core::sandbox::ToolSandbox;
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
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

/// Polls up to 15 s for the run's containers to disappear (a session dropped
/// mid-start is removed in the background).
async fn eventually_removed(run_id: RunId) -> bool {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if run_containers(run_id).is_empty() {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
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
        let instance = format!("acc{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir);
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-acc-{instance}");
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
        // A create request that was in flight when a test interrupted a
        // starting session can still complete in the engine after the test
        // ends (the runtime that would remove it is gone), leaving a container
        // in the "created" state. Keep sweeping the instance until it has
        // stayed empty for a while, with an overall bound.
        let label = format!("{LABEL_INSTANCE}={}", self.instance);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut quiet_since = Instant::now();
        loop {
            let ids = containers(&label);
            if !ids.is_empty() {
                let mut args = vec!["rm".to_owned(), "-f".to_owned()];
                args.extend(ids);
                let _ = Command::new("docker").args(&args).output();
                quiet_since = Instant::now();
            }
            if quiet_since.elapsed() >= Duration::from_secs(3) || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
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
}

fn shell(id: &str, cmd: &str) -> (String, String, serde_json::Value) {
    (id.to_owned(), "shell".to_owned(), json!({"command": cmd}))
}

fn push_shell_calls(h: &Harness, calls: &[(&str, &str)]) {
    let owned: Vec<_> = calls.iter().map(|(i, c)| shell(i, c)).collect();
    let refs: Vec<(&str, &str, serde_json::Value)> = owned
        .iter()
        .map(|(i, n, v)| (i.as_str(), n.as_str(), v.clone()))
        .collect();
    h.provider.push_response(tool_use_response(&refs));
}

#[tokio::test]
async fn timeout_removes_container_and_next_message_runs_in_a_fresh_one() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    h.limits.run_timeout = Duration::from_secs(4);
    let Some(env) = Env::new(&data) else { return };

    push_shell_calls(&h, &[("a", "echo before > marker.txt"), ("b", "sleep 600")]);
    let run1 = RunId::new();
    let mut input = h.input_with(run1, thread("dt"), "slow", vec![Arc::new(ShellTool)]);
    input.sandbox = env.dyn_sandbox();
    let started = Instant::now();
    let out = h.agent_loop().run(input).await;
    assert_eq!(out.result, RunResult::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(60));
    assert!(
        run_containers(run1).is_empty(),
        "container removed after timeout"
    );
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);
    // The first command completed before the timeout and persisted.
    assert!(h.agent.workspace_dir.join("marker.txt").exists());

    push_shell_calls(&h, &[("c", "cat marker.txt")]);
    h.provider.push_response(text_response("done"));
    let run2 = RunId::new();
    let mut input = h.input_with(run2, thread("dt"), "again", vec![Arc::new(ShellTool)]);
    input.sandbox = env.dyn_sandbox();
    let out2 = h.agent_loop().run(input).await;
    assert!(out2.result.is_success(), "{:?}", out2.result);
    assert_eq!(out2.conversation_id, out.conversation_id);
    let reqs = h.provider.requests();
    let res = &last_tool_results(reqs.last().unwrap())[0];
    assert_eq!(res["content"], "before\n");
    assert!(run_containers(run2).is_empty());
}

#[tokio::test]
async fn cancellation_removes_the_container() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    let Some(env) = Env::new(&data) else { return };
    push_shell_calls(&h, &[("s", "sleep 600")]);
    let run_id = RunId::new();
    let mut input = h.input_with(run_id, thread("dc"), "x", vec![Arc::new(ShellTool)]);
    input.sandbox = env.dyn_sandbox();
    let out = h
        .agent_loop()
        .run_until(input, async {
            // Wait until the container exists, then cancel.
            let deadline = Instant::now() + Duration::from_secs(30);
            while run_containers(run_id).is_empty() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        })
        .await;
    assert_eq!(out.result, RunResult::Cancelled);
    assert!(
        eventually_removed(run_id).await,
        "container removed after cancel"
    );
    assert_history_valid(&h.history(out.conversation_id.unwrap()).await);
}

#[tokio::test]
async fn shell_state_does_not_persist_between_tool_calls() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    let Some(env) = Env::new(&data) else { return };
    push_shell_calls(
        &h,
        &[
            ("1", "cd /tmp && export ACC_VAR=set && pwd"),
            ("2", "pwd; echo \"var=[${ACC_VAR:-}]\""),
        ],
    );
    h.provider.push_response(text_response("ok"));
    let mut input = h.input("state", "x", vec![Arc::new(ShellTool)]);
    input.sandbox = env.dyn_sandbox();
    let out = h.agent_loop().run(input).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let res = last_tool_results(&h.provider.requests()[1]);
    assert_eq!(res[0]["content"], "/tmp\n");
    assert_eq!(res[1]["content"], "/workspace\nvar=[]\n");
}

#[tokio::test]
async fn container_environment_holds_no_platform_secrets() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    let Some(env) = Env::new(&data) else { return };
    push_shell_calls(&h, &[("e", "env")]);
    h.provider.push_response(text_response("ok"));
    let mut input = h.input("envchk", "env", vec![Arc::new(ShellTool)]);
    input.sandbox = env.dyn_sandbox();
    let out = h.agent_loop().run(input).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let res = &last_tool_results(&h.provider.requests()[1])[0];
    assert_eq!(res["is_error"], false);
    let dump = res["content"].as_str().unwrap();
    assert!(dump.contains("PATH="), "env output: {dump}");
    for line in dump.lines() {
        let name = line
            .split('=')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        for bad in [
            "ANTHROPIC",
            "AWS_",
            "GOOGLE",
            "SECRET",
            "TOKEN",
            "API_KEY",
            "MASTER_KEY",
        ] {
            assert!(!name.contains(bad), "sensitive variable in sandbox: {name}");
        }
    }
    // No value of a sensitive host variable reaches the container.
    for (k, v) in std::env::vars() {
        let up = k.to_ascii_uppercase();
        if ["KEY", "SECRET", "TOKEN", "PASSWORD"]
            .iter()
            .any(|p| up.contains(p))
            && v.len() >= 8
        {
            assert!(!dump.contains(&v), "host {k} leaked into sandbox");
        }
    }
}

#[tokio::test]
async fn agents_cannot_see_each_others_workspace() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    let Some(env) = Env::new(&data) else { return };

    push_shell_calls(&h, &[("w", "echo ALPHA-PRIVATE > private.txt")]);
    h.provider.push_response(text_response("saved"));
    let mut input = h.input("iso", "save", vec![Arc::new(ShellTool)]);
    input.sandbox = env.dyn_sandbox();
    assert!(h.agent_loop().run(input).await.result.is_success());
    assert!(h.agent.workspace_dir.join("private.txt").exists());

    let mut beta = agent_spec("beta");
    set_workspace(&mut beta, &data);
    h.register(&beta).await;
    push_shell_calls(
        &h,
        &[
            ("r1", "cat /workspace/private.txt"),
            (
                "r2",
                "cat ../agents/alpha/workspace/private.txt; cat /workspace/../alpha/workspace/private.txt",
            ),
            (
                "r3",
                "timeout 30 grep -rsl 'ALPHA-PRIV''ATE' / --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev 2>/dev/null | head -5; true",
            ),
        ],
    );
    h.provider.push_response(text_response("nothing"));
    let out = h
        .agent_loop()
        .run(RunInput {
            agent: &beta,
            run_id: RunId::new(),
            conversation: thread("iso"),
            user_text: "read alpha".into(),
            context: MessageContext::default(),
            tools: vec![Arc::new(ShellTool)],
            sandbox: env.dyn_sandbox(),
            observer: None,
            skills: Vec::new(),
            trace: None,
        })
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let res = last_tool_results(h.provider.requests().last().unwrap());
    assert_eq!(res[0]["is_error"], true, "{}", res[0]);
    for r in &res {
        assert!(
            !r["content"].as_str().unwrap().contains("ALPHA-PRIVATE"),
            "beta read alpha's file: {r}"
        );
    }
    let history = h.history(out.conversation_id.unwrap()).await;
    assert!(!format!("{history:?}").contains("ALPHA-PRIVATE"));
}

#[tokio::test]
async fn cancelling_while_the_container_is_starting_never_leaks_it() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    let Some(env) = Env::new(&data) else { return };
    let mut leaked = Vec::new();
    for (i, delay_ms) in [0u64, 20, 50, 100, 150, 250, 400, 700]
        .into_iter()
        .enumerate()
    {
        push_shell_calls(&h, &[("s", "sleep 600")]);
        let run_id = RunId::new();
        let key = format!("early{i}");
        let mut input = h.input_with(run_id, thread(&key), "x", vec![Arc::new(ShellTool)]);
        input.sandbox = env.dyn_sandbox();
        let out = h
            .agent_loop()
            .run_until(input, tokio::time::sleep(Duration::from_millis(delay_ms)))
            .await;
        assert_eq!(out.result, RunResult::Cancelled, "delay {delay_ms}");
        if !eventually_removed(run_id).await {
            leaked.push(delay_ms);
        }
        if let Some(c) = out.conversation_id {
            assert_history_valid(&h.history(c).await);
        }
    }
    assert!(
        leaked.is_empty(),
        "containers leaked for cancel delays (ms): {leaked:?}"
    );
}

/// Stricter than the test above: the container must already be gone when
/// the run returns, even when it timed out or was cancelled while the
/// container was still being created or started.
#[tokio::test]
async fn interrupting_the_start_leaves_no_container_when_the_run_returns() {
    let mut h = Harness::new().await;
    let data = h.dir.path().to_path_buf();
    set_workspace(&mut h.agent, &data);
    let Some(env) = Env::new(&data) else { return };
    let mut leaked = Vec::new();
    for (i, delay_ms) in [0u64, 10, 30, 60, 100, 150, 250, 400, 700]
        .into_iter()
        .enumerate()
    {
        for timed_out in [false, true] {
            let delay = Duration::from_millis(delay_ms);
            h.limits.run_timeout = if timed_out {
                delay
            } else {
                Duration::from_secs(30)
            };
            let agent_loop = h.agent_loop();
            push_shell_calls(&h, &[("s", "sleep 600")]);
            let run_id = RunId::new();
            let key = format!("strict{i}{timed_out}");
            let mut input = h.input_with(run_id, thread(&key), "x", vec![Arc::new(ShellTool)]);
            input.sandbox = env.dyn_sandbox();
            let out = if timed_out {
                agent_loop.run(input).await
            } else {
                agent_loop.run_until(input, tokio::time::sleep(delay)).await
            };
            let expected = if timed_out {
                RunResult::TimedOut
            } else {
                RunResult::Cancelled
            };
            assert_eq!(out.result, expected, "delay {delay_ms}");
            if !run_containers(run_id).is_empty() {
                leaked.push((delay_ms, timed_out));
            }
            if let Some(c) = out.conversation_id {
                assert_history_valid(&h.history(c).await);
            }
        }
    }
    assert!(
        leaked.is_empty(),
        "containers left when the run returned (delay ms, timed out): {leaked:?}"
    );
}
