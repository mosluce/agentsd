//! LINE channel adapter: the platform's shared LINE official account
//! (line-shared-oa).
//!
//! Layers, each testable without LINE:
//!
//! - [`api`]: the Messaging API behind the [`LineApi`] trait
//!   ([`HttpLineApi`] in production); [`testing`] has a fake.
//! - [`events`]: the webhook event model, parsed from LINE's JSON.
//! - [`webhook`]: `POST /webhooks/line`: signature check, saving the events
//!   to the inbound queue (durable de-duplication) before answering; served
//!   with the channel secret and the store only (the ingress).
//! - [`format`]: plain-text conversion and splitting for LINE, and the
//!   system-prompt [`FORMAT_HINT`].
//! - [`resolver`]: per-event tenant resolution (the only source of the
//!   tenant an event is handled for).
//! - [`buffer`]: attachments without a mention, kept in memory for a short
//!   time.
//! - [`replies`]: pending reply tokens per conversation.
//! - [`dispatch`]: what each event does (claim, link, run, notices); the
//!   worker's consumer hands it claimed events from the inbound queue.
//! - [`adapter`]: the [`ChannelAdapter`](agents_core::channel::ChannelAdapter)
//!   of one tenant (reply first, push fallback, push usage, loading).
//! - [`departures`]: leaving groups whose claim was deleted.
//! - [`service`]: [`LineService`], everything wired together.

pub mod adapter;
pub mod api;
pub mod buffer;
pub mod departures;
pub mod dispatch;
pub mod events;
pub mod format;
pub mod keyword;
pub mod replies;
pub mod resolver;
pub mod service;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod webhook;

pub use api::{BotInfo, HttpLineApi, LineApi, LineApiError, LineMessage, LoadingTarget};
pub use events::{EventKind, LineEvent, MessageContent, Source};
pub use format::{
    FORMAT_HINT, LINE_TEXT_LIMIT, MAX_OBJECTS_PER_REQUEST, split_for_line, to_plain_text,
};
pub use service::{LineService, LineServiceDeps};

/// Channel kind reported in [`agents_core::channel::ConversationRef`].
pub const KIND: &str = "line";

/// `channel_key` of every 1:1 conversation (design D4); the
/// `conversation_key` is the linked owner's Discord user id.
pub const DM_CHANNEL_KEY: &str = "dm";

/// Scheme of attachment URLs that LINE's content endpoint serves
/// (`line-content:<message id>`, design D6).
pub const CONTENT_SCHEME: &str = "line-content:";

/// Route of the webhook on the public listener.
pub const WEBHOOK_PATH: &str = "/webhooks/line";
