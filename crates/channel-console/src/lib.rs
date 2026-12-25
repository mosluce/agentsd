//! The console channel (console-webchat): members talk to agents on the
//! console's Chat page, in their own direct messages or in shared sessions.
//!
//! * [`ConsoleChannels`] hands out each tenant's [`ChannelAdapter`]: replies,
//!   notices, scheduled results and proposal notices become transcript
//!   entries (`console_entries`), statuses update the triggering entry, and
//!   progress is kept in memory only (D5).
//! * [`ChatHub`] fans every change of a thread out to the members watching
//!   it (D6); the web side turns it into server-sent events.
//! * [`mentions`] tells whether a session message addresses the session's
//!   agent (D11).
//!
//! Inbound messages do not go through [`ChannelAdapter::run`]: the console
//! writes the member's entry and hands the message to the tenant's
//! [`agents_core::channel::InboundHandler`] itself.

mod adapter;
mod hub;
pub mod mentions;

pub use adapter::{ConsoleChannel, ConsoleChannels, thread_of};
pub use hub::{ChatEvent, ChatHub, HUB_CAPACITY};
pub use mentions::mentions;

/// Adapter kind of the console channel.
pub const KIND: &str = agents_store::CONSOLE_CHANNEL_KIND;

/// Output format hint of the console channel (agent-runtime "Output
/// format"): the Chat page renders Markdown.
pub const FORMAT_HINT: &str = "Replies are shown on a web page that renders Markdown: headings, \
lists, tables, links and code blocks display correctly. Raw HTML is shown as plain text.";

/// Prefix of the conversation keys of scheduled runs delivered to a
/// session (each delivery is its own conversation, as on LINE).
pub const SCHED_PREFIX: &str = "sched:";
