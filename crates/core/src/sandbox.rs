//! Isolated execution environment (one container per run).
//!
//! The [`ToolSandbox`] trait starts one container per run; the agent loop
//! runs its tool calls in it (Docker implementation in `agents-sandbox`).

use std::time::Duration;

use async_trait::async_trait;

use crate::{AgentKey, AgentSpec, RunId, TenantId};

/// Path at which the agent's workspace is mounted inside the container.
pub const WORKSPACE_MOUNT: &str = "/workspace";

/// Network access of an agent's tool sandbox (agent-tool-loop design D8).
///
/// `None` (the default) gives the container no network at all; `Egress`
/// attaches it to the platform's isolated bridge network for outbound access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    #[default]
    None,
    Egress,
}

/// Whether sandboxes with [`NetworkMode::Egress`] really get outbound
/// access (gvisor-sandbox design D7). The platform probes the egress network
/// at startup: when a sandbox on it can reach the cloud metadata service,
/// the host or a private network (the host firewall of
/// `scripts/egress-firewall.sh` is missing), egress is unavailable and every
/// agent runs without network until the rules are installed and the
/// platform restarts (fail closed).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EgressStatus {
    /// Not probed yet (e.g. the engine was unreachable at startup).
    #[default]
    Unchecked,
    /// The probe found the egress network limited to the public Internet.
    Available,
    /// Egress sandboxes run without network. `reason` is for the operator's
    /// log; it names addresses and probe results, never secrets.
    Unavailable { reason: String },
}

impl EgressStatus {
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }
}

/// Where the console reads the current [`EgressStatus`] from.
pub trait EgressStatusSource: Send + Sync {
    fn egress_status(&self) -> EgressStatus;
}

/// A fixed [`EgressStatus`] (no Docker sandbox, tests).
#[derive(Debug, Clone, Default)]
pub struct FixedEgressStatus(pub EgressStatus);

impl EgressStatusSource for FixedEgressStatus {
    fn egress_status(&self) -> EgressStatus {
        self.0.clone()
    }
}

/// Why the container stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    Exited,
    TimedOut,
    /// Killed because a resource limit (e.g. memory) was exceeded.
    ResourceLimit,
    /// Stopped because the platform is shutting down.
    Cancelled,
}

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    /// The container engine cannot be reached or the runtime image is missing.
    #[error("execution environment unavailable: {0}")]
    Unavailable(String),
    #[error("sandbox error: {0}")]
    Other(String),
}

// Tool sandbox (agent-tool-loop design D7): one long-lived container per run,
// one `exec` per tool call.

/// Default cap on the output kept from one [`ExecRequest`] (stdout and stderr
/// combined), matching the default tool result limit of 100 KiB.
pub const DEFAULT_EXEC_MAX_OUTPUT_BYTES: usize = 100 * 1024;

/// One command executed inside a running [`SandboxSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    /// Written to the process's stdin, then stdin is closed. With `None` the
    /// process gets no stdin.
    pub stdin: Option<Vec<u8>>,
    /// Extra environment variables for this command only.
    pub env: Vec<(String, String)>,
    /// Working directory inside the container; [`WORKSPACE_MOUNT`] when `None`.
    pub workdir: Option<String>,
    /// Maximum number of output bytes kept, stdout and stderr combined;
    /// further output is discarded and [`ToolExecOutput::truncated`] is set.
    pub max_output_bytes: usize,
}

impl ExecRequest {
    /// A request for `argv` with no stdin, no extra environment, the
    /// workspace as working directory and the default output cap.
    pub fn new<I, S>(argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            argv: argv.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// `sh -c <script>`.
    pub fn shell(script: impl Into<String>) -> Self {
        Self::new(["sh".to_owned(), "-c".to_owned(), script.into()])
    }

    /// The effective working directory.
    pub fn workdir(&self) -> &str {
        self.workdir.as_deref().unwrap_or(WORKSPACE_MOUNT)
    }
}

impl Default for ExecRequest {
    fn default() -> Self {
        Self {
            argv: Vec::new(),
            stdin: None,
            env: Vec::new(),
            workdir: None,
            max_output_bytes: DEFAULT_EXEC_MAX_OUTPUT_BYTES,
        }
    }
}

/// Result of one [`SandboxSession::exec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecOutput {
    /// `None` when the engine could not report one (e.g. the process could
    /// not be stopped after a timeout).
    pub exit_code: Option<i64>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// [`Termination::Exited`], [`Termination::TimedOut`] (the command
    /// exceeded its timeout and was killed), [`Termination::ResourceLimit`]
    /// (the command was OOM-killed) or [`Termination::Cancelled`] (the
    /// platform is shutting down).
    pub termination: Termination,
    /// Output beyond [`ExecRequest::max_output_bytes`] was discarded.
    pub truncated: bool,
}

/// Starts one tool sandbox per run.
#[async_trait]
pub trait ToolSandbox: Send + Sync {
    /// Create and start the run's container for `agent`: its workspace at
    /// [`WORKSPACE_MOUNT`], the agent's resource limits, no platform files or
    /// credentials, and `network` access. Failing to start is reported as
    /// [`SandboxError::Unavailable`].
    async fn start(
        &self,
        agent: &AgentSpec,
        run_id: RunId,
        network: NetworkMode,
    ) -> Result<Box<dyn SandboxSession>, SandboxError>;

    /// Check the engine is reachable and the tool image exists.
    async fn health_check(&self) -> Result<(), SandboxError>;

    /// Create `agent`'s workspace if needed and hand it to the identity its
    /// containers run as, exactly as [`ToolSandbox::start`] does. Called
    /// before the platform writes files into the workspace outside a run
    /// (message attachments), so that those files can be given to that
    /// identity too. The default does nothing.
    async fn prepare_workspace(&self, agent: &AgentSpec) -> Result<(), SandboxError> {
        let _ = agent;
        Ok(())
    }

    /// Remove whatever is left of the container of `agent`'s run `run_id`,
    /// if anything (no container is not an error). Last-resort cleanup for a
    /// start that was abandoned before it handed out a session; a started
    /// session is removed with [`SandboxSession::stop`] instead.
    async fn remove_run(&self, agent: &AgentSpec, run_id: RunId) -> Result<(), SandboxError> {
        let _ = (agent, run_id);
        Ok(())
    }

    /// Remove every container of this platform instance that belongs to
    /// `tenant`'s agent `key` (any run, any state), selected by the
    /// tenant-id and agent-key labels. Called after the agent's runs were
    /// cancelled when it is deleted. Returns how many were removed.
    async fn remove_by_agent(
        &self,
        tenant: TenantId,
        key: AgentKey,
    ) -> Result<usize, SandboxError> {
        let _ = (tenant, key);
        Ok(0)
    }

    /// Like [`ToolSandbox::remove_by_agent`], for every agent of `tenant`.
    async fn remove_by_tenant(&self, tenant: TenantId) -> Result<usize, SandboxError> {
        let _ = tenant;
        Ok(0)
    }

    /// Periodic orphan cleanup: remove this instance's containers whose run
    /// is not active (`is_active` returns `false` for its run id) and that
    /// were created at least `min_age` ago. Containers of other instances
    /// are never touched. Returns how many were removed.
    async fn sweep_orphans(
        &self,
        is_active: &(dyn Fn(RunId) -> bool + Send + Sync),
        min_age: Duration,
    ) -> Result<usize, SandboxError> {
        let _ = (is_active, min_age);
        Ok(0)
    }
}

/// A running tool sandbox; commands share its filesystem (`/workspace` and
/// `/tmp`) until [`SandboxSession::stop`].
#[async_trait]
pub trait SandboxSession: Send + Sync {
    /// Run `cmd` in the container and wait for it, killing it after
    /// `timeout`. A non-zero exit is a normal result, not an error.
    async fn exec(
        &self,
        cmd: ExecRequest,
        timeout: Duration,
    ) -> Result<ToolExecOutput, SandboxError>;

    /// Remove the container. Implementations must also clean up (eventually)
    /// when a session is dropped without being stopped.
    async fn stop(self: Box<Self>) -> Result<(), SandboxError>;
}

#[cfg(test)]
mod tool_tests {
    use super::*;

    #[test]
    fn exec_request_defaults() {
        let req = ExecRequest::shell("ls");
        assert_eq!(req.argv, ["sh", "-c", "ls"]);
        assert_eq!(req.workdir(), WORKSPACE_MOUNT);
        assert_eq!(req.max_output_bytes, DEFAULT_EXEC_MAX_OUTPUT_BYTES);
        assert!(req.stdin.is_none() && req.env.is_empty());
    }
}
