//! The platform's agent tool loop. See
//! `openspec/changes/agent-tool-loop/design.md` (D1, D4-D7) and
//! `docs/agent-loop.md`.
//!
//! [`AgentLoop::run`] loads the conversation history from the store, appends
//! the user message, then calls the model and runs the requested tools until
//! the model produces a final reply (or a limit is hit). Every message is
//! appended to the store as soon as it exists, and every model call is
//! metered.
//!
//! Each run's provider and credential source (platform or the tenant's own
//! key) is picked once at the start by a [`ProviderResolver`]
//! (tenant-byok-providers design D3).

pub mod budget;
pub mod compaction;
pub mod history;
pub mod images;
pub mod metering;
mod outcome;
pub mod progress;
pub mod prompt;
pub mod registry;
pub mod resolver;
mod runner;
pub mod tools;
pub mod trace;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use budget::{BudgetGuard, Unlimited};
pub use images::InputImage;
pub use metering::Pricing;
pub use outcome::{RunOutcome, RunResult};
pub use progress::{RunEvent, RunObserver};
pub use prompt::{ChannelHints, MessageContext, PlatformFeatures, SkillEdits, SkillSummary};
pub use registry::{RegistryError, ToolRegistry};
pub use resolver::{
    PlatformResolver, ProviderResolver, ResolvedProvider, TenantKeyRef, TenantKeyResolver,
};
pub use runner::{
    AgentLoop, ConversationTarget, DEFAULT_MAX_MODEL_CALLS, DEFAULT_RUN_TIMEOUT,
    DEFAULT_TOOL_RESULT_MAX_BYTES, LoopLimits, PlannedRun, RunInput, TOOL_PANICKED,
    context_editing_from_config,
};
pub use trace::{RequestSizes, RunTrace, TraceEvent};
