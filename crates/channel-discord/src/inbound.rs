//! Discord events as saved in the inbound queue (inbound-ingress-split D6,
//! D7): the contract between the ingress (which builds them from gateway
//! events) and the worker (which dispatches them).
//!
//! Only fields the worker needs are kept. Values only the gateway cache can
//! tell (the bot's managed roles, whether the channel is a thread) are
//! resolved by the ingress at receive time; nothing here depends on tenant
//! data. Changing a field's meaning or removing one requires a new
//! [`DISCORD_PAYLOAD_V`]; adding an optional field does not.

use std::collections::BTreeMap;

use agents_store::{InboundSource, NewInboundEvent};
use serde::{Deserialize, Serialize};

/// Format version of [`DiscordMessageV1`] and [`DiscordInteractionV1`]
/// payloads.
pub const DISCORD_PAYLOAD_V: u32 = 1;

/// `kind` of a saved message.
pub const KIND_MESSAGE: &str = "message";
/// `kind` of a saved slash command.
pub const KIND_COMMAND: &str = "command";
/// `kind` of a saved component (button) press.
pub const KIND_COMPONENT: &str = "component";

/// Discord's epoch (2015-01-01) in milliseconds since the Unix epoch.
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

/// Creation time of a snowflake id (milliseconds since the Unix epoch);
/// `0` when `id` is not a snowflake.
pub fn snowflake_ms(id: &str) -> i64 {
    id.parse::<u64>()
        .map(|v| (v >> 22) as i64 + DISCORD_EPOCH_MS)
        .unwrap_or(0)
}

/// The ordering unit of a Discord chat (design D4): the channel or thread
/// the event happened in, or the direct-message channel.
pub fn chat_key(guild_id: Option<&str>, channel_id: &str) -> String {
    match guild_id {
        Some(_) => format!("discord:ch:{channel_id}"),
        None => format!("discord:dm:{channel_id}"),
    }
}

/// Where a guild message was posted, as seen by the ingress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlacementV1 {
    /// A regular channel, or a direct message.
    Main,
    Thread {
        parent_id: String,
        /// Whether the bot that received the message created the thread.
        created_by_bot: bool,
    },
    /// Neither the cache nor the REST fallback could tell; the worker
    /// looks it up itself.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentV1 {
    pub filename: String,
    pub url: String,
    pub size: u64,
}

/// A MESSAGE_CREATE (kind [`KIND_MESSAGE`]).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscordMessageV1 {
    /// `None` for direct messages.
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub message_id: String,
    pub author_id: String,
    /// Server nickname, else global display name, else user name.
    pub author_display_name: String,
    pub author_is_bot: bool,
    /// The user id of the bot that received the message.
    pub bot_user_id: String,
    /// Whether the message mentions that bot or its managed role.
    pub mentions_bot: bool,
    /// Message text with the bot mention removed.
    pub text: String,
    pub attachments: Vec<AttachmentV1>,
    pub placement: PlacementV1,
}

impl std::fmt::Debug for DiscordMessageV1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordMessageV1")
            .field("guild_id", &self.guild_id)
            .field("channel_id", &self.channel_id)
            .field("message_id", &self.message_id)
            .field("author_id", &self.author_id)
            .field("author_is_bot", &self.author_is_bot)
            .field("mentions_bot", &self.mentions_bot)
            .field("text", &"<redacted>")
            .field("attachments", &self.attachments.len())
            .field("placement", &self.placement)
            .finish_non_exhaustive()
    }
}

impl DiscordMessageV1 {
    /// The queue row for this message received on `connection`
    /// (`own:<tenant id>` or `shared`).
    pub fn to_inbound(&self, connection: &str) -> NewInboundEvent {
        NewInboundEvent {
            id: format!("discord:msg:{}", self.message_id),
            source: InboundSource::Discord,
            kind: KIND_MESSAGE.to_owned(),
            connection: connection.to_owned(),
            chat_key: chat_key(self.guild_id.as_deref(), &self.channel_id),
            event_ts_ms: snowflake_ms(&self.message_id),
            payload_v: DISCORD_PAYLOAD_V,
            payload: serde_json::to_string(self).expect("message payload serializes"),
        }
    }
}

/// What was invoked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionDataV1 {
    /// A slash command. `name` is the full path separated by spaces
    /// (`agent bind`, `schedule list`, `new`); `options` are the leaf
    /// options' values as strings.
    Command {
        name: String,
        options: BTreeMap<String, String>,
    },
    /// A message component (button) press.
    Component {
        /// The message the button is on.
        message_id: String,
        custom_id: String,
    },
}

/// An INTERACTION_CREATE the ingress has already deferred (kind
/// [`KIND_COMMAND`] or [`KIND_COMPONENT`]). The worker answers through the
/// interaction webhook with `application_id` and `token`, which stays valid
/// for 15 minutes after the interaction.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscordInteractionV1 {
    pub interaction_id: String,
    /// Never log it.
    pub token: String,
    pub application_id: String,
    /// `None` in direct messages.
    pub guild_id: Option<String>,
    /// The channel (or thread) the interaction happened in.
    pub channel_id: String,
    /// The parent channel when `channel_id` is a thread, `None` otherwise or
    /// when the ingress could not tell.
    pub thread_parent_id: Option<String>,
    pub user_id: String,
    pub user_display_name: String,
    /// The user's roles in the guild (empty in direct messages).
    pub role_ids: Vec<String>,
    pub data: InteractionDataV1,
}

impl std::fmt::Debug for DiscordInteractionV1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordInteractionV1")
            .field("interaction_id", &self.interaction_id)
            .field("token", &"<redacted>")
            .field("application_id", &self.application_id)
            .field("guild_id", &self.guild_id)
            .field("channel_id", &self.channel_id)
            .field("thread_parent_id", &self.thread_parent_id)
            .field("user_id", &self.user_id)
            .field("data", &self.data)
            .finish_non_exhaustive()
    }
}

impl DiscordInteractionV1 {
    /// The queue row for this interaction received on `connection`.
    pub fn to_inbound(&self, connection: &str) -> NewInboundEvent {
        let kind = match self.data {
            InteractionDataV1::Command { .. } => KIND_COMMAND,
            InteractionDataV1::Component { .. } => KIND_COMPONENT,
        };
        NewInboundEvent {
            id: format!("discord:ix:{}", self.interaction_id),
            source: InboundSource::Discord,
            kind: kind.to_owned(),
            connection: connection.to_owned(),
            chat_key: chat_key(self.guild_id.as_deref(), &self.channel_id),
            event_ts_ms: snowflake_ms(&self.interaction_id),
            payload_v: DISCORD_PAYLOAD_V,
            payload: serde_json::to_string(self).expect("interaction payload serializes"),
        }
    }
}
