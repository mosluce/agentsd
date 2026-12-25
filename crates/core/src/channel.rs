//! Messaging channel adapters (Discord now; LINE, Slack, Messenger later).

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::order::Turn;

/// Identifies one conversation on one channel.
///
/// `channel_key` is where agents are bound (e.g. a Discord text channel id);
/// `conversation_key` maps to one CLI session (e.g. a Discord thread id).
/// Both are opaque to the core.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConversationRef {
    /// Adapter kind, e.g. `discord`.
    pub channel_kind: String,
    pub channel_key: String,
    pub conversation_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub filename: String,
    pub url: String,
    pub size: u64,
}

/// One message on a channel, where it actually is: for a Discord message
/// that started a new thread this is the parent channel, not the thread.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MessageRef {
    /// Adapter kind, e.g. `discord`.
    pub channel_kind: String,
    /// The channel (or thread) the message was posted in.
    pub channel_key: String,
    pub message_id: String,
}

/// How an adapter routed an inbound message; decides which agent handles it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InboundRoute {
    /// The agent bound to `conversation.channel_key`.
    #[default]
    Bound,
    /// A direct message from an owner of the tenant: handled by the tenant's
    /// default agent, never by a channel binding.
    OwnerDirect,
    /// A console member's direct message with one agent (console-webchat
    /// D2): the agent is the conversation's `channel_key` (its key), never
    /// a channel binding; the author must still be a member of the tenant.
    ConsoleDirect,
}

impl InboundRoute {
    /// Whether the message is a direct message (no bound channel), whose
    /// conversation is never a delivery destination.
    pub fn is_direct(self) -> bool {
        matches!(self, Self::OwnerDirect | Self::ConsoleDirect)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundMessage {
    pub conversation: ConversationRef,
    /// How the adapter routed the message (which agent handles it).
    pub route: InboundRoute,
    /// Adapter-specific message id (used e.g. for attachment directories).
    pub message_id: String,
    /// The triggering message itself (status reactions go here).
    pub source: MessageRef,
    pub author: Author,
    pub text: String,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundMessage {
    /// Full text; the adapter splits it to fit platform limits.
    pub text: String,
}

/// Where to deliver an outbound message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundTarget {
    /// Reply inside an existing conversation.
    Conversation(ConversationRef),
    /// Start a new conversation (e.g. a new thread) in a bound channel.
    NewConversation {
        channel_kind: String,
        channel_key: String,
        title: String,
    },
    /// A direct message to one user through the adapter of `channel_kind`
    /// (e.g. the tenant's Discord bot). Replies to it are not processed.
    DirectMessage {
        /// Adapter kind, e.g. `discord`.
        channel_kind: String,
        /// The recipient's user id on that channel.
        user_id: String,
    },
}

/// What an outbound message is for (see [`ChannelAdapter::send_with`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum OutboundPurpose {
    /// The result of a run triggered by an inbound message.
    #[default]
    Reply,
    /// A scheduled run's result.
    Schedule,
    /// A schedule proposal notice or its decision.
    Proposal,
    /// Platform notices (refusals, errors, confirmations).
    Notice,
}

/// Context of an outbound message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutboundContext {
    pub purpose: OutboundPurpose,
    /// The agent the message comes from, when there is one.
    pub agent: Option<crate::AgentKey>,
}

#[derive(Debug, thiserror::Error)]
pub enum ChannelError {
    #[error("channel error: {0}")]
    Other(String),
}

/// Processing state of an inbound message, shown on that message (e.g. a
/// reaction) by adapters that support it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunStatus {
    /// Accepted, waiting or running.
    Working,
    /// The run finished with a reply.
    Done,
    /// The run failed, timed out or was stopped.
    Failed,
}

/// Receives inbound messages from a channel adapter.
#[async_trait]
pub trait InboundHandler: Send + Sync {
    async fn handle(&self, msg: InboundMessage);

    /// Reserves `msg`'s place in its conversation's order. Called
    /// synchronously when the message is handed over, before its handling
    /// is spawned (see [`crate::order::spawn_handle`]). Handlers that do not
    /// order messages return [`Turn::none`].
    fn reserve(&self, _msg: &InboundMessage) -> Turn {
        Turn::none()
    }

    /// Handles `msg` holding `turn` (from [`InboundHandler::reserve`]).
    async fn handle_in_turn(&self, msg: InboundMessage, turn: Turn) {
        crate::order::in_turn(turn, self.handle(msg)).await
    }

    /// Starts a new, empty conversation in place of the direct-message
    /// conversation `conversation` of the tenant owner `owner` (route
    /// [`InboundRoute::OwnerDirect`]). Waits until a run already in that
    /// conversation has finished (it completes in the old conversation);
    /// messages handled after this returns start from an empty history. The
    /// old history is kept. Fails if `owner` is not an owner of the tenant.
    /// Handlers without direct messages reject it.
    async fn reset_direct_conversation(
        &self,
        _owner: &Author,
        _conversation: ConversationRef,
    ) -> Result<(), ChannelError> {
        Err(ChannelError::Other(
            "direct-message conversations are not supported".into(),
        ))
    }

    /// Starts a new, empty conversation in place of the bound conversation
    /// `conversation` (route [`InboundRoute::Bound`]; e.g. a LINE group's
    /// `@OA /new`, which has no threads). Waits until a run already in that
    /// conversation has finished (it completes in the old conversation);
    /// messages handled after this returns start from an empty history. The
    /// old history is kept. Handlers without such conversations reject it.
    async fn reset_conversation(&self, _conversation: ConversationRef) -> Result<(), ChannelError> {
        Err(ChannelError::Other(
            "resetting a bound conversation is not supported".into(),
        ))
    }
}

/// Download access for attachment URLs that need more than a plain GET
/// (line-shared-oa D6): e.g. `line-content:<message id>` needs LINE's
/// content endpoint with a bearer token. The platform asks each registered
/// access in turn; the first that recognizes the URL decides the request.
/// The headers may hold credentials: never log them, and never hand them
/// to the sandbox.
pub trait AttachmentAccess: Send + Sync {
    /// The real URL and extra request headers for `url`, or `None` when this
    /// access does not handle `url`.
    fn resolve(&self, url: &str) -> Option<AttachmentRequest>;
}

/// The request [`AttachmentAccess::resolve`] decided. `Debug` omits header
/// values.
#[derive(Clone, PartialEq, Eq)]
pub struct AttachmentRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

impl std::fmt::Debug for AttachmentRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("AttachmentRequest")
            .field("url", &self.url)
            .field("headers", &names)
            .finish()
    }
}

#[async_trait]
pub trait ChannelAdapter: Send + Sync {
    /// Adapter kind, e.g. `discord`.
    fn kind(&self) -> &'static str;

    /// Connect and dispatch inbound messages until shutdown.
    async fn run(&self, handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError>;

    /// Send a message; returns the conversation it was delivered to.
    async fn send(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError>;

    /// [`ChannelAdapter::send`] with what the message is for. Adapters whose
    /// delivery cost depends on it (LINE: reply is free, push is billed and
    /// recorded) use the context; the default ignores it.
    async fn send_with(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
        _context: OutboundContext,
    ) -> Result<ConversationRef, ChannelError> {
        self.send(target, msg).await
    }

    /// Show a "working on it" indicator in the conversation (best effort).
    async fn indicate_working(&self, conversation: &ConversationRef) -> Result<(), ChannelError>;

    /// Show `status` on the message `msg` (replacing the status the adapter
    /// set there before). Adapters without such a feature do nothing.
    async fn set_status(&self, _msg: &MessageRef, _status: RunStatus) -> Result<(), ChannelError> {
        Ok(())
    }

    /// Post a progress message into `conversation` and return its id, or
    /// `None` when the adapter cannot edit messages (no progress then).
    /// `text` fits in one message (the caller keeps it short).
    async fn post_progress(
        &self,
        _conversation: &ConversationRef,
        _text: &str,
    ) -> Result<Option<String>, ChannelError> {
        Ok(None)
    }

    /// Replace the text of progress message `id`.
    async fn edit_progress(
        &self,
        _conversation: &ConversationRef,
        _id: &str,
        _text: &str,
    ) -> Result<(), ChannelError> {
        Ok(())
    }

    /// Delete progress message `id`.
    async fn delete_progress(
        &self,
        _conversation: &ConversationRef,
        _id: &str,
    ) -> Result<(), ChannelError> {
        Ok(())
    }
}

/// The channel adapters of each tenant (multi-tenancy design D6): every
/// tenant talks to its users through its own bot, so outbound messages are
/// sent through the adapter of the tenant they belong to.
pub trait TenantChannels: Send + Sync {
    /// `tenant`'s adapter of `kind`, or `None` if the tenant has no such
    /// channel right now (e.g. its bot is not connected).
    fn channel(&self, tenant: crate::TenantId, kind: &str) -> Option<Arc<dyn ChannelAdapter>>;

    /// Whether this platform supports channels of `kind` at all.
    fn supports(&self, kind: &str) -> bool;
}

/// [`TenantChannels`] with the same adapters for every tenant (tests and
/// single-channel setups).
#[derive(Clone, Default)]
pub struct SharedChannels {
    channels: Vec<Arc<dyn ChannelAdapter>>,
}

impl SharedChannels {
    pub fn new(channels: Vec<Arc<dyn ChannelAdapter>>) -> Self {
        Self { channels }
    }
}

impl TenantChannels for SharedChannels {
    fn channel(&self, _tenant: crate::TenantId, kind: &str) -> Option<Arc<dyn ChannelAdapter>> {
        self.channels.iter().find(|c| c.kind() == kind).cloned()
    }

    fn supports(&self, kind: &str) -> bool {
        self.channels.iter().any(|c| c.kind() == kind)
    }
}
