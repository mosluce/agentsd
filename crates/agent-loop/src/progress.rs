//! Progress events of a run (discord-progress-feedback design D1).
//!
//! The loop reports what it is doing to an optional [`RunObserver`]: model
//! calls, tool calls (category only, never the input, output or error text)
//! and the text the model wrote alongside its tool calls. Observers must
//! return immediately; the loop never waits for them.

use agents_core::tool::ToolCategory;

/// One step of a run, in the order the loop takes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    /// The loop is about to make model call number `n` (1-based) of the run.
    ModelCall { n: u32 },
    /// A tool call of the latest response is starting. `id` is the
    /// `tool_use` id and pairs it with its [`RunEvent::ToolFinished`].
    ToolStarted { id: String, category: ToolCategory },
    /// That tool call finished; `ok` is false when its result is an error
    /// (including unknown tools and invalid input).
    ToolFinished { id: String, ok: bool },
    /// Text of a response that also requests tools (e.g. "Let me check the
    /// calendar first"), sent before its tools start. Not sent for the final
    /// reply.
    Narration { text: String },
}

/// Receives the [`RunEvent`]s of one run.
pub trait RunObserver: Send + Sync {
    /// Called synchronously from the loop: must not block (record the event
    /// and return).
    fn on_event(&self, event: RunEvent);
}
