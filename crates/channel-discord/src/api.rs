//! The few Discord operations the adapter performs, behind a trait so the
//! routing and delivery logic can be tested with a fake.

use agents_core::channel::ChannelError;
use async_trait::async_trait;

use crate::proposals::ProposalCard;

/// Where a message was posted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelPlacement {
    /// A regular channel (not a thread).
    Main,
    /// A thread inside `parent_id`.
    Thread {
        parent_id: String,
        /// Whether the bot itself created the thread.
        created_by_bot: bool,
    },
}

/// All ids are Discord snowflakes rendered as decimal strings.
#[async_trait]
pub trait DiscordApi: Send + Sync {
    async fn placement(&self, channel_id: &str) -> Result<ChannelPlacement, ChannelError>;
    /// Start a public thread from an existing message; returns the thread id.
    async fn create_thread_from_message(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> Result<String, ChannelError>;
    /// Start a public thread without a starter message; returns the thread id.
    async fn create_thread(&self, channel_id: &str, name: &str) -> Result<String, ChannelError>;
    async fn send_message(&self, channel_id: &str, content: &str) -> Result<(), ChannelError>;
    /// Reply to a message (as a message reference).
    async fn reply(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<(), ChannelError>;
    async fn broadcast_typing(&self, channel_id: &str) -> Result<(), ChannelError>;
    /// Open (or reuse) the direct message channel with a user; returns its
    /// channel id. Sending to it can still fail, e.g. when the user does
    /// not accept direct messages from the bot or shares no server with it
    /// (Discord error 50007).
    async fn open_dm(&self, user_id: &str) -> Result<String, ChannelError> {
        Err(ChannelError::Other(format!(
            "direct messages to {user_id} are not supported"
        )))
    }
    /// Post a schedule proposal card (embed and buttons); returns the
    /// message id.
    async fn send_card(
        &self,
        channel_id: &str,
        card: &ProposalCard,
    ) -> Result<String, ChannelError> {
        let _ = card;
        Err(ChannelError::Other(format!(
            "proposal cards in {channel_id} are not supported"
        )))
    }
    /// Replace a posted card's embed and buttons (no buttons: removed).
    async fn edit_card(
        &self,
        channel_id: &str,
        message_id: &str,
        card: &ProposalCard,
    ) -> Result<(), ChannelError> {
        let _ = (message_id, card);
        Err(ChannelError::Other(format!(
            "proposal cards in {channel_id} are not supported"
        )))
    }
    /// Add the bot's reaction `emoji` (a Unicode emoji) to a message.
    async fn create_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), ChannelError> {
        let _ = (message_id, emoji);
        Err(unsupported("reactions", channel_id))
    }
    /// Remove the bot's own reaction `emoji` from a message (needs no
    /// Manage Messages permission).
    async fn delete_own_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), ChannelError> {
        let _ = (message_id, emoji);
        Err(unsupported("reactions", channel_id))
    }
    /// Send one plain message (no mentions); returns its message id.
    async fn send_message_id(
        &self,
        channel_id: &str,
        content: &str,
    ) -> Result<String, ChannelError> {
        let _ = content;
        Err(unsupported("editable messages", channel_id))
    }
    /// Replace the text of one of the bot's own messages.
    async fn edit_message(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<(), ChannelError> {
        let _ = (message_id, content);
        Err(unsupported("editable messages", channel_id))
    }
    /// Delete one of the bot's own messages (needs no extra permission).
    async fn delete_message(&self, channel_id: &str, message_id: &str) -> Result<(), ChannelError> {
        let _ = message_id;
        Err(unsupported("editable messages", channel_id))
    }
    /// The guild a channel or thread belongs to; `None` for a direct
    /// message channel. Used to keep the shared bot's outbound messages in
    /// the sending tenant's claimed guilds.
    async fn channel_guild(&self, channel_id: &str) -> Result<Option<String>, ChannelError> {
        Err(unsupported("channel lookups", channel_id))
    }
}

fn unsupported(what: &str, channel_id: &str) -> ChannelError {
    ChannelError::Other(format!("{what} in {channel_id} are not supported"))
}

/// Discord error code for "Cannot send messages to this user": the user
/// closed their direct messages, blocked the bot, or shares no server with
/// it.
pub const CANNOT_MESSAGE_USER: isize = 50007;
