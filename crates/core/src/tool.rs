//! Tools the agent loop offers to the model.
//!
//! A [`Tool`] is either a *sandbox tool* (runs commands in the agent's
//! container through [`LazySandbox`]) or a *platform tool* (runs in the
//! platform process, e.g. Google Drive). Tool failures the model can react to
//! (bad input, missing file, non-zero exit, API error) are returned as an
//! [`ToolOutput`] with `is_error: true`; only failures that make the whole run
//! impossible (the sandbox cannot start) are returned as [`ToolFatal`].

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{Mutex, OnceCell};
use tokio::task::{JoinError, JoinHandle};

use crate::sandbox::{NetworkMode, SandboxError, SandboxSession, ToolSandbox};
use crate::{AgentSpec, RunId};

/// Default upper bound for one sandbox exec started by a tool.
pub const DEFAULT_TOOL_EXEC_TIMEOUT: Duration = Duration::from_secs(120);

/// Result of one tool call, sent back to the model as a `tool_result` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
        }
    }
}

/// A failure that aborts the whole run instead of being fed back to the model.
#[derive(Debug, thiserror::Error)]
pub enum ToolFatal {
    /// The agent's sandbox could not be started.
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
}

/// Per-call context handed to a tool by the loop.
pub struct ToolContext<'a> {
    pub agent: &'a AgentSpec,
    pub run_id: RunId,
    /// The run's conversation (`conversations.id`), when it has one; lets
    /// platform tools attribute metered calls to it (image-generation D7).
    pub conversation_id: Option<uuid::Uuid>,
    /// The run's sandbox, started on first use.
    pub sandbox: &'a LazySandbox,
    /// Upper bound for the `content` of one tool result, in bytes. Tools
    /// truncate longer output and say so in the content.
    pub max_result_bytes: usize,
}

/// What kind of work a tool does, as shown to users in progress updates
/// (discord-progress-feedback design D2). Never carries the tool's input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ToolCategory {
    /// Shell commands in the sandbox.
    Command,
    /// Viewing, creating or editing files in the workspace.
    Files,
    GoogleDrive,
    GoogleCalendar,
    /// The `github_*` tools (github-connector).
    Github,
    /// The agent's schedule tools.
    Schedules,
    /// The agent's skill tools (agent-skills D3).
    Skills,
    /// Generating or editing images (image-generation).
    Images,
    /// Anything else (including tools the model named that do not exist).
    #[default]
    Other,
}

#[async_trait]
pub trait Tool: Send + Sync {
    /// Unique name, as sent to the model (`definition()["name"]`).
    fn name(&self) -> &str;

    /// The tool definition sent to the model in `tools` (a user-defined tool
    /// with `name` / `description` / `input_schema`, or an Anthropic-defined
    /// client tool such as `{"type": "bash_20250124", "name": "bash"}`).
    /// Must be identical on every call so the prompt prefix stays cacheable.
    fn definition(&self) -> serde_json::Value;

    /// Whether the tool runs in the agent's sandbox. The loop runs sandbox
    /// tools of one response one after another (same container) and platform
    /// tools concurrently.
    fn uses_sandbox(&self) -> bool {
        false
    }

    /// The category shown in progress updates.
    fn category(&self) -> ToolCategory {
        ToolCategory::Other
    }

    /// Run the tool. Never panics; errors the model can act on are returned
    /// as `Ok(ToolOutput { is_error: true, .. })`.
    async fn call(
        &self,
        ctx: &ToolContext<'_>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolFatal>;
}

/// Upper bound [`LazySandbox::stop`] waits for a start that was still in
/// flight when the run was interrupted, before abandoning it.
pub const START_SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

type StartResult = Result<Box<dyn SandboxSession>, SandboxError>;

/// The run's sandbox session, started the first time a tool needs it (a run
/// that only chats never starts a container) and stopped by the loop when the
/// run ends.
///
/// The start runs in its own task, so a caller that is cancelled (run
/// timeout, cancellation) while the container is being created or started
/// does not abandon it half-way: [`LazySandbox::stop`] waits for that start
/// to settle and removes what it produced. When `stop` returns, no container
/// of the run is left (see [`LazySandbox::stop`] for the bounded fallback).
pub struct LazySandbox {
    sandbox: Arc<dyn ToolSandbox>,
    agent: AgentSpec,
    run_id: RunId,
    network: NetworkMode,
    exec_timeout: Duration,
    session: OnceCell<Box<dyn SandboxSession>>,
    /// The start task while it runs; left here when its caller was dropped.
    pending: Mutex<Option<JoinHandle<StartResult>>>,
    settle_timeout: Duration,
}

impl LazySandbox {
    pub fn new(
        sandbox: Arc<dyn ToolSandbox>,
        agent: AgentSpec,
        run_id: RunId,
        exec_timeout: Duration,
    ) -> Self {
        let network = agent.network;
        Self {
            sandbox,
            agent,
            run_id,
            network,
            exec_timeout,
            session: OnceCell::new(),
            pending: Mutex::new(None),
            settle_timeout: START_SETTLE_TIMEOUT,
        }
    }

    /// The session, starting the container on first call. A failed start is
    /// retried on the next call.
    pub async fn session(&self) -> Result<&dyn SandboxSession, SandboxError> {
        let session = self.session.get_or_try_init(|| self.start()).await?;
        Ok(session.as_ref())
    }

    /// Start (or keep waiting for a start left behind by a cancelled caller)
    /// in a separate task, so that dropping this future never drops the
    /// start half-way.
    async fn start(&self) -> StartResult {
        let mut pending = self.pending.lock().await;
        let handle = pending.get_or_insert_with(|| {
            let sandbox = self.sandbox.clone();
            let agent = self.agent.clone();
            let (run_id, network) = (self.run_id, self.network);
            tokio::spawn(async move { sandbox.start(&agent, run_id, network).await })
        });
        let joined = handle.await;
        *pending = None;
        joined.unwrap_or_else(|e| Err(start_failed(&e)))
    }

    /// Per-exec timeout tools should pass to [`SandboxSession::exec`].
    pub fn exec_timeout(&self) -> Duration {
        self.exec_timeout
    }

    /// Whether a container was started.
    pub fn started(&self) -> bool {
        self.session.initialized()
    }

    /// Stop and remove the container, if one was started. A start still in
    /// flight (its caller was cancelled) is awaited first, for at most
    /// [`START_SETTLE_TIMEOUT`]; past that it is aborted. Whenever a start
    /// did not hand out a session (failed, panicked or aborted), whatever it
    /// may have left is removed with [`ToolSandbox::remove_run`].
    pub async fn stop(self) -> Result<(), SandboxError> {
        let Self {
            sandbox,
            agent,
            run_id,
            session,
            pending,
            settle_timeout,
            ..
        } = self;
        if let Some(session) = session.into_inner() {
            return session.stop().await;
        }
        let Some(mut handle) = pending.into_inner() else {
            return Ok(());
        };
        match tokio::time::timeout(settle_timeout, &mut handle).await {
            Ok(Ok(Ok(session))) => return session.stop().await,
            Ok(Ok(Err(e))) => {
                tracing::debug!(agent = %agent.id, %run_id, error = %e, "interrupted sandbox start failed");
            }
            Ok(Err(e)) => {
                tracing::warn!(agent = %agent.id, %run_id, error = %e, "interrupted sandbox start panicked");
            }
            Err(_) => {
                tracing::warn!(agent = %agent.id, %run_id, "sandbox start did not settle; aborting it");
                handle.abort();
                // Wait until the aborted start future is dropped (which runs
                // its own cleanup guards) before removing by name. It may
                // have completed just before the abort took effect.
                if let Ok(Ok(session)) = handle.await {
                    return session.stop().await;
                }
            }
        }
        sandbox.remove_run(&agent, run_id).await
    }
}

fn start_failed(err: &JoinError) -> SandboxError {
    if err.is_panic() {
        SandboxError::Other("sandbox start panicked".to_owned())
    } else {
        SandboxError::Other("sandbox start was aborted".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::ExecRequest;
    use crate::testing::agent_spec;
    use crate::testing_tool_sandbox::FakeToolSandbox;

    #[tokio::test]
    async fn sandbox_starts_once_on_first_use_and_stops() {
        let fake = FakeToolSandbox::new();
        let lazy = LazySandbox::new(
            Arc::new(fake.clone()),
            agent_spec("a"),
            RunId::new(),
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        assert!(!lazy.started());
        assert!(fake.started().is_empty());
        for _ in 0..2 {
            let s = lazy.session().await.unwrap();
            s.exec(ExecRequest::shell("true"), lazy.exec_timeout())
                .await
                .unwrap();
        }
        assert!(lazy.started());
        assert_eq!(fake.started().len(), 1);
        lazy.stop().await.unwrap();
        assert_eq!(fake.stopped().len(), 1);
        assert_eq!(fake.live_sessions(), 0);
    }

    fn slow_start(delay: Duration) -> (FakeToolSandbox, LazySandbox, RunId) {
        let mut fake = FakeToolSandbox::new();
        fake.start_delay = Some(delay);
        let run_id = RunId::new();
        let lazy = LazySandbox::new(
            Arc::new(fake.clone()),
            agent_spec("a"),
            run_id,
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        (fake, lazy, run_id)
    }

    #[tokio::test]
    async fn stop_waits_for_a_start_interrupted_in_flight_and_stops_its_session() {
        let (fake, lazy, run_id) = slow_start(Duration::from_millis(300));
        // The caller (e.g. the run's timeout) gives up while the container
        // is still being created.
        let interrupted = tokio::time::timeout(Duration::from_millis(20), lazy.session()).await;
        assert!(interrupted.is_err());
        assert!(fake.started().is_empty(), "start still in flight");
        lazy.stop().await.unwrap();
        // When stop returns, the start has settled and its session is gone.
        assert_eq!(fake.started().len(), 1);
        assert_eq!(fake.stopped(), vec![run_id]);
        assert!(fake.dropped_without_stop().is_empty());
        assert_eq!(fake.live_sessions(), 0);
        assert!(fake.removed_runs().is_empty());
    }

    #[tokio::test]
    async fn a_retried_call_reuses_the_start_left_in_flight() {
        let (fake, lazy, run_id) = slow_start(Duration::from_millis(200));
        let interrupted = tokio::time::timeout(Duration::from_millis(20), lazy.session()).await;
        assert!(interrupted.is_err());
        lazy.session().await.unwrap();
        assert_eq!(fake.started().len(), 1);
        lazy.stop().await.unwrap();
        assert_eq!(fake.stopped(), vec![run_id]);
        assert_eq!(fake.live_sessions(), 0);
    }

    #[tokio::test]
    async fn a_start_that_never_settles_is_aborted_and_removed_by_run() {
        let (fake, mut lazy, run_id) = slow_start(Duration::from_secs(3600));
        lazy.settle_timeout = Duration::from_millis(50);
        let interrupted = tokio::time::timeout(Duration::from_millis(20), lazy.session()).await;
        assert!(interrupted.is_err());
        let started = std::time::Instant::now();
        lazy.stop().await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5), "bounded wait");
        assert!(fake.started().is_empty());
        assert_eq!(fake.removed_runs(), vec![run_id]);
    }

    #[tokio::test]
    async fn a_failed_interrupted_start_is_cleaned_up_by_run() {
        let (fake, lazy, run_id) = slow_start(Duration::from_millis(100));
        fake.fail_next_start(SandboxError::Unavailable("down".into()));
        let interrupted = tokio::time::timeout(Duration::from_millis(10), lazy.session()).await;
        assert!(interrupted.is_err());
        lazy.stop().await.unwrap();
        assert!(fake.started().is_empty());
        assert_eq!(fake.removed_runs(), vec![run_id]);
    }

    #[tokio::test]
    async fn unused_sandbox_never_starts() {
        let fake = FakeToolSandbox::new();
        let lazy = LazySandbox::new(
            Arc::new(fake.clone()),
            agent_spec("a"),
            RunId::new(),
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        lazy.stop().await.unwrap();
        assert!(fake.started().is_empty());
    }
}
