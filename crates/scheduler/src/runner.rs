//! How a scheduled run is executed (the platform's agent tool loop in
//! `agentsd`; fakes in tests).

use agents_core::AgentSpec;
use agents_core::channel::ConversationRef;
use agents_store::{ConversationId, Schedule};
use async_trait::async_trait;

/// Result of executing one scheduled run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledRun {
    /// Whether the run produced a reply.
    pub succeeded: bool,
    /// Text delivered to the schedule's channel: the reply, or a
    /// user-facing failure text. Never empty.
    pub text: String,
    /// Failure details recorded with the run (platform side only, never
    /// secrets); empty on success.
    pub detail: String,
    /// The conversation holding the run's history, if one was created.
    pub conversation: Option<ConversationId>,
}

/// Executes the prompts of scheduled runs.
#[async_trait]
pub trait ScheduledRunner: Send + Sync {
    /// Runs `schedule`'s prompt for `agent` in a new conversation (never an
    /// earlier run's context).
    async fn run(&self, agent: &AgentSpec, schedule: &Schedule) -> ScheduledRun;

    /// Called once the result was delivered to `conversation`, so follow-up
    /// messages there continue the run's conversation.
    async fn delivered(
        &self,
        agent: &AgentSpec,
        run: &ScheduledRun,
        conversation: &ConversationRef,
    );
}
