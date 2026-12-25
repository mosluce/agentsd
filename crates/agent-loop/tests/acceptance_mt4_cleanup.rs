//! Black-box acceptance tests for the multi-tenancy wave 4a cleanup track:
//! when `AgentLoop::run` returns (timeout, cancellation, error, success), no
//! container of that run remains, including one whose creation was still in
//! flight when the run was interrupted.
//!
//! A model sandbox records "containers" the way an engine would: a container
//! exists from the moment its creation is accepted, and it only disappears
//! through `SandboxSession::stop` or `ToolSandbox::remove_run` (dropping a
//! session or a start future does NOT remove it, so best-effort background
//! cleanup cannot hide a leak).

mod common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::RunResult;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxError, SandboxSession, Termination, ToolExecOutput,
    ToolSandbox,
};
use agents_core::{AgentSpec, RunId};
use async_trait::async_trait;
use common::*;
use serde_json::json;

#[derive(Clone, Copy, Debug)]
enum StartMode {
    /// Container accepted after `create`, session returned after `ready`.
    Ok,
    /// Container accepted after `create`, then the start fails after `ready`
    /// (the implementation removes its own container before failing).
    FailCleanly,
    /// Container accepted after `create`, then the start panics after `ready`
    /// without cleaning up.
    Panic,
    /// Container accepted after `create`, then the start never completes.
    Hang,
}

#[derive(Default)]
struct World {
    containers: HashSet<RunId>,
    created: Vec<RunId>,
    stopped_sessions: Vec<RunId>,
    removed_runs: Vec<RunId>,
}

#[derive(Clone)]
struct ModelSandbox {
    world: Arc<Mutex<World>>,
    mode: StartMode,
    create: Duration,
    ready: Duration,
    exec: Duration,
}

impl ModelSandbox {
    fn new(mode: StartMode, create_ms: u64, ready_ms: u64) -> Self {
        Self {
            world: Arc::default(),
            mode,
            create: Duration::from_millis(create_ms),
            ready: Duration::from_millis(ready_ms),
            exec: Duration::from_secs(600),
        }
    }

    fn live(&self) -> Vec<RunId> {
        self.world
            .lock()
            .unwrap()
            .containers
            .iter()
            .copied()
            .collect()
    }

    fn created(&self) -> Vec<RunId> {
        self.world.lock().unwrap().created.clone()
    }

    fn dyn_sandbox(&self) -> Arc<dyn ToolSandbox> {
        Arc::new(self.clone())
    }
}

#[async_trait]
impl ToolSandbox for ModelSandbox {
    async fn start(
        &self,
        _agent: &AgentSpec,
        run_id: RunId,
        _network: NetworkMode,
    ) -> Result<Box<dyn SandboxSession>, SandboxError> {
        tokio::time::sleep(self.create).await;
        {
            let mut w = self.world.lock().unwrap();
            w.containers.insert(run_id);
            w.created.push(run_id);
        }
        tokio::time::sleep(self.ready).await;
        match self.mode {
            StartMode::Ok => Ok(Box::new(ModelSession {
                world: self.world.clone(),
                run_id,
                exec: self.exec,
            })),
            StartMode::FailCleanly => {
                self.world.lock().unwrap().containers.remove(&run_id);
                Err(SandboxError::Unavailable("start failed".into()))
            }
            StartMode::Panic => panic!("engine client panicked during start"),
            StartMode::Hang => {
                std::future::pending::<()>().await;
                unreachable!()
            }
        }
    }

    async fn remove_run(&self, _agent: &AgentSpec, run_id: RunId) -> Result<(), SandboxError> {
        let mut w = self.world.lock().unwrap();
        w.containers.remove(&run_id);
        w.removed_runs.push(run_id);
        Ok(())
    }

    async fn health_check(&self) -> Result<(), SandboxError> {
        Ok(())
    }
}

struct ModelSession {
    world: Arc<Mutex<World>>,
    run_id: RunId,
    exec: Duration,
}

#[async_trait]
impl SandboxSession for ModelSession {
    async fn exec(
        &self,
        _cmd: ExecRequest,
        _timeout: Duration,
    ) -> Result<ToolExecOutput, SandboxError> {
        tokio::time::sleep(self.exec).await;
        Ok(ToolExecOutput {
            exit_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
            termination: Termination::Exited,
            truncated: false,
        })
    }

    async fn stop(self: Box<Self>) -> Result<(), SandboxError> {
        let mut w = self.world.lock().unwrap();
        w.containers.remove(&self.run_id);
        w.stopped_sessions.push(self.run_id);
        Ok(())
    }
}

fn push_shell(h: &Harness) {
    h.provider.push_response(tool_use_response(&[(
        "s",
        "shell",
        json!({"command": "sleep 600"}),
    )]));
}

/// Runs one interrupted run against `sandbox`; returns its result.
async fn interrupted_run(
    h: &mut Harness,
    sandbox: &ModelSandbox,
    run_id: RunId,
    key: &str,
    at: Duration,
    by_timeout: bool,
) -> RunResult {
    push_shell(h);
    h.limits.run_timeout = if by_timeout {
        at
    } else {
        Duration::from_secs(30)
    };
    let agent_loop = h.agent_loop();
    let mut input = h.input_with(run_id, thread(key), "go", vec![Arc::new(ShellTool)]);
    input.sandbox = sandbox.dyn_sandbox();
    let result = if by_timeout {
        agent_loop.run(input).await.result
    } else {
        agent_loop
            .run_until(input, tokio::time::sleep(at))
            .await
            .result
    };
    h.limits.run_timeout = Duration::from_secs(30);
    result
}

#[tokio::test]
async fn no_container_remains_after_interruption_at_any_point_of_the_start() {
    let mut h = Harness::new().await;
    let sandbox = ModelSandbox::new(StartMode::Ok, 60, 60);
    let mut leaked = Vec::new();
    for (i, at_ms) in [0u64, 5, 30, 59, 61, 90, 119, 121, 160, 300]
        .into_iter()
        .enumerate()
    {
        for by_timeout in [true, false] {
            let run_id = RunId::new();
            let result = interrupted_run(
                &mut h,
                &sandbox,
                run_id,
                &format!("p{i}{by_timeout}"),
                Duration::from_millis(at_ms),
                by_timeout,
            )
            .await;
            let expected = if by_timeout {
                RunResult::TimedOut
            } else {
                RunResult::Cancelled
            };
            assert_eq!(result, expected, "at {at_ms} ms");
            if sandbox.live().contains(&run_id) {
                leaked.push((at_ms, by_timeout));
            }
        }
    }
    assert!(
        leaked.is_empty(),
        "containers left when run returned (at ms, by timeout): {leaked:?}"
    );
    assert!(!sandbox.created().is_empty(), "the sweep reached creation");
}

#[tokio::test]
async fn a_start_that_completes_after_the_interruption_is_stopped_not_dropped() {
    let mut h = Harness::new().await;
    // Interrupted after the container exists but before the session is
    // handed out.
    let sandbox = ModelSandbox::new(StartMode::Ok, 20, 300);
    let run_id = RunId::new();
    let result = interrupted_run(
        &mut h,
        &sandbox,
        run_id,
        "late",
        Duration::from_millis(100),
        true,
    )
    .await;
    assert_eq!(result, RunResult::TimedOut);
    assert!(sandbox.live().is_empty());
    let w = sandbox.world.lock().unwrap();
    assert_eq!(w.created, vec![run_id]);
    assert_eq!(
        w.stopped_sessions,
        vec![run_id],
        "the late session is stopped explicitly"
    );
}

#[tokio::test]
async fn a_start_that_fails_after_the_interruption_leaves_nothing() {
    let mut h = Harness::new().await;
    let sandbox = ModelSandbox::new(StartMode::FailCleanly, 20, 200);
    let run_id = RunId::new();
    let result = interrupted_run(
        &mut h,
        &sandbox,
        run_id,
        "fail",
        Duration::from_millis(80),
        false,
    )
    .await;
    assert_eq!(result, RunResult::Cancelled);
    assert!(sandbox.live().is_empty());
}

#[tokio::test]
async fn a_start_that_panics_after_the_interruption_is_removed_by_run() {
    let mut h = Harness::new().await;
    let sandbox = ModelSandbox::new(StartMode::Panic, 20, 150);
    let run_id = RunId::new();
    let result = interrupted_run(
        &mut h,
        &sandbox,
        run_id,
        "panic",
        Duration::from_millis(60),
        true,
    )
    .await;
    assert_eq!(result, RunResult::TimedOut);
    assert!(
        sandbox.live().is_empty(),
        "container of a panicked start must be removed before run returns"
    );
    let w = sandbox.world.lock().unwrap();
    assert!(w.removed_runs.contains(&run_id));
}

#[tokio::test]
async fn a_start_that_never_settles_is_bounded_and_removed_by_run() {
    let mut h = Harness::new().await;
    let sandbox = ModelSandbox::new(StartMode::Hang, 20, 0);
    let run_id = RunId::new();
    let started = Instant::now();
    let result = interrupted_run(
        &mut h,
        &sandbox,
        run_id,
        "hang",
        Duration::from_millis(100),
        true,
    )
    .await;
    assert_eq!(result, RunResult::TimedOut);
    assert!(
        started.elapsed() < Duration::from_secs(45),
        "the wait for an in-flight start is bounded: {:?}",
        started.elapsed()
    );
    assert!(sandbox.live().is_empty(), "hung start's container removed");
    assert!(sandbox.world.lock().unwrap().removed_runs.contains(&run_id));
}

#[tokio::test]
async fn a_start_failure_without_interruption_ends_the_run_with_nothing_left() {
    let h = Harness::new().await;
    let sandbox = ModelSandbox::new(StartMode::FailCleanly, 10, 10);
    push_shell(&h);
    h.provider.push_response(text_response("unused"));
    let run_id = RunId::new();
    let mut input = h.input_with(run_id, thread("err"), "go", vec![Arc::new(ShellTool)]);
    input.sandbox = sandbox.dyn_sandbox();
    let out = h.agent_loop().run(input).await;
    assert!(
        matches!(out.result, RunResult::SandboxUnavailable(_)),
        "{:?}",
        out.result
    );
    assert!(sandbox.live().is_empty());
    if let Some(c) = out.conversation_id {
        assert_history_valid(&h.history(c).await);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_concurrent_interrupted_runs_leave_no_container() {
    let h = Harness::new().await;
    let sandbox = ModelSandbox::new(StartMode::Ok, 40, 40);
    let mut runs = Vec::new();
    for i in 0..24u64 {
        let run_id = RunId::new();
        let at = Duration::from_millis((i * 7) % 130);
        let by_timeout = i % 2 == 0;
        push_shell(&h);
        let mut limits = h.limits;
        limits.run_timeout = if by_timeout {
            at
        } else {
            Duration::from_secs(30)
        };
        let agent_loop = agents_agent_loop::AgentLoop::new(
            Arc::new(h.provider.clone()),
            h.store.clone(),
            h.pricing.clone(),
            limits,
        );
        let mut input = h.input_with(
            run_id,
            thread(&format!("c{i}")),
            "go",
            vec![Arc::new(ShellTool)],
        );
        input.sandbox = sandbox.dyn_sandbox();
        let sandbox = sandbox.clone();
        runs.push(async move {
            let out = if by_timeout {
                agent_loop.run(input).await
            } else {
                agent_loop.run_until(input, tokio::time::sleep(at)).await
            };
            // Checked at the instant this run returns, while other runs are
            // still starting containers.
            let left = sandbox.live().contains(&run_id);
            (i, out.result, left)
        });
    }
    let results = futures::future::join_all(runs).await;
    let leaked: Vec<u64> = results
        .iter()
        .filter(|(_, _, left)| *left)
        .map(|(i, _, _)| *i)
        .collect();
    for (i, r, _) in &results {
        assert!(
            matches!(r, RunResult::TimedOut | RunResult::Cancelled),
            "run {i}: {r:?}"
        );
    }
    assert!(leaked.is_empty(), "runs that left a container: {leaked:?}");
    assert!(sandbox.live().is_empty());
}
