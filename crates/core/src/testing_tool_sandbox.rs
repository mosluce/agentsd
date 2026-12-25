//! In-memory fake of [`ToolSandbox`] / [`SandboxSession`], for tests of the
//! tool loop and its callers. Enabled with the `testing` feature.
//!
//! - Every started session and every exec request is recorded.
//! - Exec results come from a scripted queue; when it is empty, the command
//!   "succeeds" with exit code 0 and echoes its stdin on stdout.
//! - Sessions stopped explicitly and sessions dropped without `stop` are
//!   tracked separately, so tests can assert the caller always stops them.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;

use crate::sandbox::{
    ExecRequest, NetworkMode, SandboxError, SandboxSession, Termination, ToolExecOutput,
    ToolSandbox,
};
use crate::{AgentId, AgentKey, AgentSpec, RunId, TenantId};

/// One session started by [`FakeToolSandbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedSession {
    pub agent: AgentId,
    pub run_id: RunId,
    pub network: NetworkMode,
}

/// One exec recorded by a [`FakeSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedExec {
    pub run_id: RunId,
    pub request: ExecRequest,
    pub timeout: Duration,
}

#[derive(Default)]
struct State {
    started: Vec<StartedSession>,
    stopped: Vec<RunId>,
    dropped_without_stop: Vec<RunId>,
    execs: Vec<RecordedExec>,
    scripted: VecDeque<Result<ToolExecOutput, SandboxError>>,
    start_errors: VecDeque<SandboxError>,
    healthy: Option<String>,
    removed_runs: Vec<RunId>,
    removed_agents: Vec<(TenantId, AgentKey)>,
    removed_tenants: Vec<TenantId>,
    sweeps: Vec<Sweep>,
}

/// One [`ToolSandbox::sweep_orphans`] call seen by [`FakeToolSandbox`]: the
/// age threshold and, for every run started so far, whether the caller
/// reported it as active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sweep {
    pub min_age: Duration,
    pub active: Vec<(RunId, bool)>,
}

/// Fake [`ToolSandbox`]; cheap to clone, clones share state.
#[derive(Clone, Default)]
pub struct FakeToolSandbox {
    state: Arc<Mutex<State>>,
    /// Artificial delay of every exec (to test timeouts / cancellation).
    pub exec_delay: Option<Duration>,
    /// Artificial delay of every `start`, before the session exists (to test
    /// a run interrupted while its container is being created).
    pub start_delay: Option<Duration>,
}

impl FakeToolSandbox {
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Queue the result of the next exec (of any session).
    pub fn push_exec(&self, out: Result<ToolExecOutput, SandboxError>) {
        self.state().scripted.push_back(out);
    }

    /// Queue a successful exec result with `stdout` and `exit_code`.
    pub fn push_output(&self, exit_code: i64, stdout: &str) {
        self.push_exec(Ok(output(exit_code, stdout.as_bytes(), b"")));
    }

    /// Make the next `start` fail with `err`.
    pub fn fail_next_start(&self, err: SandboxError) {
        self.state().start_errors.push_back(err);
    }

    /// Make `health_check` fail with `SandboxError::Unavailable(message)`.
    pub fn set_unhealthy(&self, message: impl Into<String>) {
        self.state().healthy = Some(message.into());
    }

    pub fn started(&self) -> Vec<StartedSession> {
        self.state().started.clone()
    }

    pub fn stopped(&self) -> Vec<RunId> {
        self.state().stopped.clone()
    }

    pub fn dropped_without_stop(&self) -> Vec<RunId> {
        self.state().dropped_without_stop.clone()
    }

    /// Runs passed to [`ToolSandbox::remove_run`].
    pub fn removed_runs(&self) -> Vec<RunId> {
        self.state().removed_runs.clone()
    }

    /// Agents passed to [`ToolSandbox::remove_by_agent`].
    pub fn removed_agents(&self) -> Vec<(TenantId, AgentKey)> {
        self.state().removed_agents.clone()
    }

    /// Tenants passed to [`ToolSandbox::remove_by_tenant`].
    pub fn removed_tenants(&self) -> Vec<TenantId> {
        self.state().removed_tenants.clone()
    }

    /// Calls of [`ToolSandbox::sweep_orphans`].
    pub fn sweeps(&self) -> Vec<Sweep> {
        self.state().sweeps.clone()
    }

    pub fn execs(&self) -> Vec<RecordedExec> {
        self.state().execs.clone()
    }

    /// Number of sessions started but neither stopped nor dropped.
    pub fn live_sessions(&self) -> usize {
        let s = self.state();
        s.started.len() - s.stopped.len() - s.dropped_without_stop.len()
    }
}

/// A [`ToolExecOutput`] that exited normally.
pub fn output(exit_code: i64, stdout: &[u8], stderr: &[u8]) -> ToolExecOutput {
    ToolExecOutput {
        exit_code: Some(exit_code),
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
        termination: Termination::Exited,
        truncated: false,
    }
}

#[async_trait]
impl ToolSandbox for FakeToolSandbox {
    async fn start(
        &self,
        agent: &AgentSpec,
        run_id: RunId,
        network: NetworkMode,
    ) -> Result<Box<dyn SandboxSession>, SandboxError> {
        if let Some(d) = self.start_delay {
            tokio::time::sleep(d).await;
        }
        let mut s = self.state();
        if let Some(err) = s.start_errors.pop_front() {
            return Err(err);
        }
        s.started.push(StartedSession {
            agent: agent.id.clone(),
            run_id,
            network,
        });
        Ok(Box::new(FakeSession {
            run_id,
            state: self.state.clone(),
            exec_delay: self.exec_delay,
            stopped: false,
        }))
    }

    async fn remove_run(&self, _agent: &AgentSpec, run_id: RunId) -> Result<(), SandboxError> {
        self.state().removed_runs.push(run_id);
        Ok(())
    }

    async fn remove_by_agent(
        &self,
        tenant: TenantId,
        key: AgentKey,
    ) -> Result<usize, SandboxError> {
        self.state().removed_agents.push((tenant, key));
        Ok(0)
    }

    async fn remove_by_tenant(&self, tenant: TenantId) -> Result<usize, SandboxError> {
        self.state().removed_tenants.push(tenant);
        Ok(0)
    }

    async fn sweep_orphans(
        &self,
        is_active: &(dyn Fn(RunId) -> bool + Send + Sync),
        min_age: Duration,
    ) -> Result<usize, SandboxError> {
        let runs: Vec<RunId> = self.state().started.iter().map(|s| s.run_id).collect();
        let active = runs.into_iter().map(|r| (r, is_active(r))).collect();
        self.state().sweeps.push(Sweep { min_age, active });
        Ok(0)
    }

    async fn health_check(&self) -> Result<(), SandboxError> {
        match &self.state().healthy {
            Some(msg) => Err(SandboxError::Unavailable(msg.clone())),
            None => Ok(()),
        }
    }
}

/// Session handed out by [`FakeToolSandbox::start`].
pub struct FakeSession {
    run_id: RunId,
    state: Arc<Mutex<State>>,
    exec_delay: Option<Duration>,
    stopped: bool,
}

#[async_trait]
impl SandboxSession for FakeSession {
    async fn exec(
        &self,
        cmd: ExecRequest,
        timeout: Duration,
    ) -> Result<ToolExecOutput, SandboxError> {
        if let Some(d) = self.exec_delay {
            tokio::time::sleep(d).await;
        }
        let mut s = lock(&self.state);
        let stdin = cmd.stdin.clone().unwrap_or_default();
        s.execs.push(RecordedExec {
            run_id: self.run_id,
            request: cmd,
            timeout,
        });
        match s.scripted.pop_front() {
            Some(out) => out,
            None => Ok(output(0, &stdin, b"")),
        }
    }

    async fn stop(mut self: Box<Self>) -> Result<(), SandboxError> {
        self.stopped = true;
        lock(&self.state).stopped.push(self.run_id);
        Ok(())
    }
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        if !self.stopped {
            lock(&self.state).dropped_without_stop.push(self.run_id);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::agent_spec;

    #[tokio::test]
    async fn records_sessions_and_execs() {
        let sandbox = FakeToolSandbox::new();
        sandbox.push_output(3, "scripted");
        let agent = agent_spec("a");
        let run = RunId::new();
        let session = sandbox
            .start(&agent, run, NetworkMode::Egress)
            .await
            .unwrap();
        let first = session
            .exec(ExecRequest::shell("ls"), Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(first.exit_code, Some(3));
        assert_eq!(first.stdout, b"scripted");
        let mut req = ExecRequest::new(["cat"]);
        req.stdin = Some(b"echo".to_vec());
        let second = session.exec(req, Duration::from_secs(2)).await.unwrap();
        assert_eq!(second.stdout, b"echo");
        assert_eq!(sandbox.live_sessions(), 1);
        session.stop().await.unwrap();

        assert_eq!(
            sandbox.started(),
            vec![StartedSession {
                agent: agent.id.clone(),
                run_id: run,
                network: NetworkMode::Egress
            }]
        );
        let execs = sandbox.execs();
        assert_eq!(execs.len(), 2);
        assert_eq!(execs[0].request.argv, ["sh", "-c", "ls"]);
        assert_eq!(execs[1].timeout, Duration::from_secs(2));
        assert_eq!(sandbox.stopped(), vec![run]);
        assert!(sandbox.dropped_without_stop().is_empty());
        assert_eq!(sandbox.live_sessions(), 0);
    }

    #[tokio::test]
    async fn tracks_drops_and_failures() {
        let sandbox = FakeToolSandbox::new();
        let agent = agent_spec("a");
        sandbox.fail_next_start(SandboxError::Unavailable("down".into()));
        assert!(matches!(
            sandbox
                .start(&agent, RunId::new(), NetworkMode::None)
                .await
                .err(),
            Some(SandboxError::Unavailable(_))
        ));
        let run = RunId::new();
        drop(sandbox.start(&agent, run, NetworkMode::None).await.unwrap());
        assert_eq!(sandbox.dropped_without_stop(), vec![run]);
        assert_eq!(sandbox.live_sessions(), 0);

        assert!(sandbox.health_check().await.is_ok());
        sandbox.set_unhealthy("no engine");
        assert!(sandbox.health_check().await.is_err());
    }
}
