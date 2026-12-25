//! Dispatch of saved inbound events (inbound-ingress-split D5).
//!
//! The worker's consumer claims events from the inbound queue one chat at a
//! time and hands each to the [`InboundDispatch`] of its source (Discord,
//! LINE). A dispatcher does the ordered part of handling an event (tenant
//! resolution, binding checks, thread creation, LINE buffering, commands)
//! and spawns any agent run instead of awaiting it, so the chat's next event
//! is not held up by a long run.

use async_trait::async_trait;
use chrono::{DateTime, Utc};

/// A claimed event as handed to a dispatcher.
#[derive(Clone, PartialEq, Eq)]
pub struct InboundEvent {
    pub id: String,
    /// `message` / `command` / `component` for Discord; the LINE event type.
    pub kind: String,
    /// The connection that received it: `own:<tenant id>`, `shared` or
    /// `line`.
    pub connection: String,
    pub chat_key: String,
    pub event_ts_ms: i64,
    /// When the ingress saved it.
    pub received_at: DateTime<Utc>,
    pub payload_v: u32,
    /// The normalized event JSON. Never log it.
    pub payload: String,
}

impl std::fmt::Debug for InboundEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboundEvent")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("connection", &self.connection)
            .field("chat_key", &self.chat_key)
            .field("received_at", &self.received_at)
            .field("payload_v", &self.payload_v)
            .finish_non_exhaustive()
    }
}

/// How dispatching an event ended. Either way the event is never handled
/// again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// Handled, or deliberately not handled (not addressed to the bot, ...).
    Done,
    /// Could not be handled; the reason is a short class for the log, never
    /// content (e.g. `unknown_payload_version`, `bad_payload`).
    Skipped(&'static str),
}

/// Handles the claimed events of one source.
#[async_trait]
pub trait InboundDispatch: Send + Sync {
    /// Handles one event. Returns once the ordered part is done; runs are
    /// spawned.
    async fn dispatch(&self, event: InboundEvent) -> DispatchOutcome;

    /// Periodic housekeeping, called about once a minute by the consumer
    /// (e.g. expiring LINE attachment buffers and reply tokens).
    async fn sweep(&self) {}
}
