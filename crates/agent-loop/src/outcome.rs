//! Result of one loop run.

use agents_model::ProviderError;
use agents_store::{ConversationId, CredentialSource};

/// How a run ended. Error variants carry diagnostic details for the platform
/// log; the caller maps them to user-facing text (task 9.2) and must not
/// show the details to users. Details never contain credentials (provider
/// errors are scrubbed by the provider, sandbox errors carry engine text).
#[derive(Debug, Clone, PartialEq)]
pub enum RunResult {
    /// The model's final text. `incomplete` is set when the response was cut
    /// off at the output token limit (its tool calls were not executed).
    Reply { text: String, incomplete: bool },
    /// The model finished without any text.
    EmptyReply,
    /// The model refused; `text` is whatever text accompanied the refusal.
    Refused { text: String },
    /// `max_model_calls` was reached before a final reply.
    StepLimit { model_calls: u32 },
    /// The provider failed (after its own retries). With a tenant key
    /// ([`RunOutcome::credential_source`]), `Auth` and `QuotaExhausted` mean
    /// the workspace's key is invalid or out of quota; the key was marked
    /// invalid and platform credentials were not tried.
    ProviderError(ProviderError),
    /// The agent's sandbox could not be started.
    SandboxUnavailable(String),
    /// The run exceeded its timeout.
    TimedOut,
    /// The run was cancelled by a platform shutdown.
    Cancelled,
    /// The run was stopped (or not started) because its agent was deleted or
    /// disabled, or its tenant was suspended or deleted.
    Stopped,
    /// The tenant's monthly quota is used up: the run was not started, or it
    /// stopped before a further model call. `text` is the text the model
    /// produced in this run's last response before the stop (often empty).
    QuotaExhausted { text: String },
    /// The agent's model is not in the platform's catalog, or neither the
    /// tenant (own key) nor the platform (provider and price) can serve it;
    /// the model was not called and no usage was recorded.
    ModelUnavailable { model: String },
    /// A platform-side failure: database error, invalid tool set.
    Internal(String),
}

impl RunResult {
    /// Whether the run produced a reply (possibly empty or incomplete)
    /// rather than failing.
    pub fn is_success(&self) -> bool {
        matches!(
            self,
            Self::Reply { .. } | Self::EmptyReply | Self::Refused { .. }
        )
    }
}

/// Outcome of [`crate::AgentLoop::run`].
#[derive(Debug, Clone, PartialEq)]
pub struct RunOutcome {
    pub result: RunResult,
    /// The conversation the run ended in (`None` if it failed before one was
    /// resolved).
    pub conversation_id: Option<ConversationId>,
    /// The earlier context could not be used (`ContextTooLong`, or the
    /// provider rejected the stored history): the run was retried in a new,
    /// empty conversation. The caller tells the user.
    pub context_lost: bool,
    /// Number of model calls made (including the one that failed, if any).
    pub model_calls: u32,
    /// Whose credentials the run used (`None` when it ended before its
    /// provider was resolved, e.g. an unavailable model).
    pub credential_source: Option<CredentialSource>,
}
