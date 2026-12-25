//! Inbound message routing: decides whether a Discord message starts or
//! continues a conversation, and dispatches it to the platform.

use std::sync::Arc;

use agents_core::channel::{
    Attachment, Author, ChannelError, ConversationRef, InboundHandler, InboundMessage,
    InboundRoute, MessageRef,
};
use agents_core::{AgentId, TenantId};

use crate::KIND;
use crate::access::TenantAccess;
use crate::api::{ChannelPlacement, DiscordApi};
use crate::backend::{AgentDirectory, Bindings};
use crate::inbound::{DiscordMessageV1, PlacementV1};

pub const NOT_BOUND_REPLY: &str =
    "This channel is not bound to an agent yet. An admin can bind one with `/agent bind`.";
/// Reply to an owner's direct message when the tenant has no direct-message
/// agent.
pub const NO_DEFAULT_AGENT_REPLY: &str = "No default agent is set for this workspace yet. \
An owner can choose one in the console's workspace settings.";
/// Discord thread names are limited to 100 chars.
const THREAD_NAME_CHARS: usize = 80;

/// A message as seen by the router, already converted from serenity types.
/// Ids are Discord snowflakes as decimal strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageEvent {
    /// `None` for direct messages (a bot cannot be in a group DM, so this is
    /// always a one-to-one DM channel).
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub message_id: String,
    pub author: Author,
    pub author_is_bot: bool,
    pub mentions_bot: bool,
    /// Message text with the bot mention removed.
    pub text: String,
    pub attachments: Vec<Attachment>,
    /// Where the message was posted, as the ingress saw it; `None` when it
    /// could not tell, and the router looks it up with
    /// [`DiscordApi::placement`].
    pub placement: Option<ChannelPlacement>,
}

impl From<DiscordMessageV1> for MessageEvent {
    /// The router's view of a saved message (inbound-ingress-split D6).
    fn from(msg: DiscordMessageV1) -> Self {
        let placement = match msg.placement {
            PlacementV1::Main => Some(ChannelPlacement::Main),
            PlacementV1::Thread {
                parent_id,
                created_by_bot,
            } => Some(ChannelPlacement::Thread {
                parent_id,
                created_by_bot,
            }),
            PlacementV1::Unknown => None,
        };
        Self {
            guild_id: msg.guild_id,
            channel_id: msg.channel_id,
            message_id: msg.message_id,
            author: Author {
                id: msg.author_id,
                display_name: msg.author_display_name,
            },
            author_is_bot: msg.author_is_bot,
            mentions_bot: msg.mentions_bot,
            text: msg.text,
            attachments: msg
                .attachments
                .into_iter()
                .map(|a| Attachment {
                    filename: a.filename,
                    url: a.url,
                    size: a.size,
                })
                .collect(),
            placement,
        }
    }
}

/// Where the router hands a message that is to run. Called synchronously,
/// in the order the messages are routed, once the ordered part (checks,
/// thread creation) is done; it must not wait for the run
/// (inbound-ingress-split D4).
pub trait MessageHandoff: Send + Sync {
    fn hand_off(&self, msg: InboundMessage);
}

/// [`MessageHandoff`] that spawns the handler's
/// [`InboundHandler::handle_in_turn`]. The message's turn is reserved and
/// the task spawned before the router returns, so the runs of one
/// conversation queue in routing order.
pub struct SpawnHandoff(pub Arc<dyn InboundHandler>);

impl MessageHandoff for SpawnHandoff {
    fn hand_off(&self, msg: InboundMessage) {
        // The turn is reserved before the spawn, so the runs of one
        // conversation start in routing order.
        agents_core::order::spawn_handle(self.0.clone(), msg);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IgnoreReason {
    /// Authored by a bot (including this one).
    FromBot,
    /// A direct message from someone who is not an owner of the tenant (or
    /// whose owner check failed): ignored without any reply or reaction.
    DirectMessage,
    GuildNotAllowed(String),
    /// On the platform's shared bot: the guild is not claimed by any active
    /// shared-mode workspace.
    GuildNotLinked(String),
    /// Main-channel message without a mention, or a message in a thread the
    /// bot did not create, or in an unbound channel without a mention.
    NotAddressed,
    /// No text and no attachments.
    Empty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteOutcome {
    Ignored(IgnoreReason),
    /// Replied that the channel is not bound.
    NotBound,
    /// Replied that the bound agent is disabled.
    AgentDisabled(AgentId),
    /// Replied that the bound agent no longer exists in the configuration.
    AgentUnknown(AgentId),
    /// Replied to an owner's direct message that the tenant has no
    /// default agent.
    NoDefaultAgent,
    /// On the platform's shared bot: replied to a direct message from an
    /// owner of several workspaces that they must choose one in the
    /// console. Nothing ran.
    DmWorkspaceNotChosen,
    Dispatched(ConversationRef),
}

/// Routes the messages received by one tenant's bot. The access policy,
/// bindings and agent directory are all scoped to that tenant, so a message
/// can only ever reach that tenant's agents.
#[derive(Clone)]
pub struct MessageRouter {
    tenant: Option<TenantId>,
    access: Arc<dyn TenantAccess>,
    bindings: Arc<dyn Bindings>,
    agents: Arc<dyn AgentDirectory>,
}

impl MessageRouter {
    pub fn new(
        access: Arc<dyn TenantAccess>,
        bindings: Arc<dyn Bindings>,
        agents: Arc<dyn AgentDirectory>,
    ) -> Self {
        Self {
            tenant: None,
            access,
            bindings,
            agents,
        }
    }

    /// Tags the router with the tenant whose bot it serves (log fields).
    pub fn with_tenant(mut self, tenant: TenantId) -> Self {
        self.tenant = Some(tenant);
        self
    }

    /// The tenant this router serves, if tagged.
    pub fn tenant(&self) -> Option<TenantId> {
        self.tenant
    }

    fn tenant_field(&self) -> String {
        self.tenant
            .map_or_else(|| "none".to_owned(), |t| t.to_string())
    }

    /// Route one message: reply, ignore, or create the thread (if needed)
    /// and hand an [`InboundMessage`] to `handoff` (which does not wait for
    /// the run).
    pub async fn route(
        &self,
        api: &dyn DiscordApi,
        handoff: &dyn MessageHandoff,
        ev: MessageEvent,
    ) -> Result<RouteOutcome, ChannelError> {
        use RouteOutcome::Ignored;

        if ev.author_is_bot {
            return Ok(Ignored(IgnoreReason::FromBot));
        }
        let Some(guild) = ev.guild_id.as_deref() else {
            return self.route_direct(api, handoff, ev).await;
        };
        let allowed = self
            .access
            .check_guild(guild)
            .await
            .map_err(|e| ChannelError::Other(format!("guild check failed: {e}")))?;
        if !allowed {
            tracing::warn!(
                tenant_id = %self.tenant_field(),
                guild_id = %guild,
                "ignoring message from a guild that is not allowed"
            );
            return Ok(Ignored(IgnoreReason::GuildNotAllowed(guild.to_owned())));
        }

        let placement = match ev.placement.clone() {
            Some(placement) => placement,
            None => api.placement(&ev.channel_id).await?,
        };
        let (bound_channel, thread) = match placement {
            ChannelPlacement::Main if ev.mentions_bot => (ev.channel_id.clone(), None),
            ChannelPlacement::Thread {
                parent_id,
                created_by_bot,
            } if created_by_bot || ev.mentions_bot => (parent_id, Some(ev.channel_id.clone())),
            _ => return Ok(Ignored(IgnoreReason::NotAddressed)),
        };

        let bound = self
            .bindings
            .get(&bound_channel)
            .await
            .map_err(|e| ChannelError::Other(format!("binding lookup failed: {e}")))?;
        let Some(agent) = bound else {
            if !ev.mentions_bot {
                return Ok(Ignored(IgnoreReason::NotAddressed));
            }
            api.reply(&ev.channel_id, &ev.message_id, NOT_BOUND_REPLY)
                .await?;
            return Ok(RouteOutcome::NotBound);
        };

        match self.agents.lookup(&agent).await {
            None => {
                tracing::warn!(
                    tenant_id = %self.tenant_field(),
                    agent = %agent,
                    channel = %bound_channel,
                    "channel bound to unknown agent"
                );
                let text = format!("The agent `{agent}` bound to this channel no longer exists.");
                api.reply(&ev.channel_id, &ev.message_id, &text).await?;
                return Ok(RouteOutcome::AgentUnknown(agent));
            }
            Some(info) if info.disabled => {
                let text = format!("The agent `{agent}` ({}) is disabled.", info.name);
                api.reply(&ev.channel_id, &ev.message_id, &text).await?;
                return Ok(RouteOutcome::AgentDisabled(agent));
            }
            Some(_) => {}
        }

        if ev.text.trim().is_empty() && ev.attachments.is_empty() {
            return Ok(Ignored(IgnoreReason::Empty));
        }

        let conversation_key = match thread {
            Some(thread) => thread,
            None => {
                api.create_thread_from_message(
                    &ev.channel_id,
                    &ev.message_id,
                    &thread_name(&ev.text),
                )
                .await?
            }
        };
        let conversation = ConversationRef {
            channel_kind: KIND.to_owned(),
            channel_key: bound_channel,
            conversation_key,
        };
        handoff.hand_off(InboundMessage {
            route: Default::default(),
            conversation: conversation.clone(),
            // Where the message is: the thread it was posted in, or the
            // bound channel when it started a new thread.
            source: MessageRef {
                channel_kind: KIND.to_owned(),
                channel_key: ev.channel_id,
                message_id: ev.message_id.clone(),
            },
            message_id: ev.message_id,
            author: ev.author,
            text: ev.text,
            attachments: ev.attachments,
        });
        Ok(RouteOutcome::Dispatched(conversation))
    }

    /// A direct message (no guild): only the tenant's owners are served, by
    /// the tenant's default agent, in the DM channel itself (no
    /// thread). The guild allow-list does not apply. Everyone else is
    /// ignored without a reply or reaction; a failed owner check counts as
    /// "not an owner".
    async fn route_direct(
        &self,
        api: &dyn DiscordApi,
        handoff: &dyn MessageHandoff,
        ev: MessageEvent,
    ) -> Result<RouteOutcome, ChannelError> {
        let owner = match self.access.check_owner(&ev.author.id).await {
            Ok(owner) => owner,
            Err(e) => {
                tracing::warn!(
                    tenant_id = %self.tenant_field(),
                    error = %e,
                    "owner check failed; ignoring direct message"
                );
                false
            }
        };
        if !owner {
            tracing::debug!(
                tenant_id = %self.tenant_field(),
                user_id = %ev.author.id,
                "ignoring direct message from a user who is not an owner"
            );
            return Ok(RouteOutcome::Ignored(IgnoreReason::DirectMessage));
        }

        let direct = self
            .agents
            .default_agent()
            .await
            .map_err(|e| ChannelError::Other(format!("default agent lookup failed: {e}")))?;
        // An agent deleted since the setting was read counts as not set.
        let info = match &direct {
            Some(agent) => self.agents.lookup(agent).await,
            None => None,
        };
        let (Some(agent), Some(info)) = (direct, info) else {
            api.reply(&ev.channel_id, &ev.message_id, NO_DEFAULT_AGENT_REPLY)
                .await?;
            return Ok(RouteOutcome::NoDefaultAgent);
        };
        if info.disabled {
            let text = format!("The default agent `{agent}` ({}) is disabled.", info.name);
            api.reply(&ev.channel_id, &ev.message_id, &text).await?;
            return Ok(RouteOutcome::AgentDisabled(agent));
        }

        if ev.text.trim().is_empty() && ev.attachments.is_empty() {
            return Ok(RouteOutcome::Ignored(IgnoreReason::Empty));
        }

        let conversation = direct_conversation(&ev.channel_id);
        handoff.hand_off(InboundMessage {
            route: InboundRoute::OwnerDirect,
            conversation: conversation.clone(),
            source: MessageRef {
                channel_kind: KIND.to_owned(),
                channel_key: ev.channel_id,
                message_id: ev.message_id.clone(),
            },
            message_id: ev.message_id,
            author: ev.author,
            text: ev.text,
            attachments: ev.attachments,
        });
        Ok(RouteOutcome::Dispatched(conversation))
    }
}

/// The conversation of a direct-message channel: both keys are the DM
/// channel id (one DM channel per user and bot, so one conversation per
/// owner).
pub fn direct_conversation(dm_channel_id: &str) -> ConversationRef {
    ConversationRef {
        channel_kind: KIND.to_owned(),
        channel_key: dm_channel_id.to_owned(),
        conversation_key: dm_channel_id.to_owned(),
    }
}

/// Remove mentions of the bot (`<@id>` and `<@!id>`) and trim.
pub fn strip_bot_mention(content: &str, bot_id: &str) -> String {
    content
        .replace(&format!("<@{bot_id}>"), "")
        .replace(&format!("<@!{bot_id}>"), "")
        .trim()
        .to_owned()
}

/// Removes mentions of the bot's managed role (`<@&role_id>`). Discord's
/// autocomplete offers this role next to the bot user, so users often mention
/// it when they mean the bot.
pub fn strip_role_mentions(content: &str, role_ids: &[String]) -> String {
    role_ids
        .iter()
        .fold(content.to_owned(), |text, id| {
            text.replace(&format!("<@&{id}>"), "")
        })
        .trim()
        .to_owned()
}

/// Ids of the roles Discord manages for the bot (`role.tags.bot_id` equals
/// the bot's user id), from `(role_id, tags.bot_id)` pairs of a guild.
pub fn managed_role_ids<'a>(
    roles: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    bot_id: &str,
) -> Vec<String> {
    roles
        .into_iter()
        .filter(|(_, tag)| *tag == Some(bot_id))
        .map(|(id, _)| id.to_owned())
        .collect()
}

/// Whether a message addresses the bot: it mentions the bot user, or one of
/// the bot's managed roles. Mentions of other users or roles do not count.
pub fn mentions_bot<'a>(
    mentioned_users: impl IntoIterator<Item = &'a str>,
    mentioned_roles: impl IntoIterator<Item = &'a str>,
    bot_id: &str,
    bot_role_ids: &[String],
) -> bool {
    mentioned_users.into_iter().any(|u| u == bot_id)
        || mentioned_roles
            .into_iter()
            .any(|r| bot_role_ids.iter().any(|b| b == r))
}

/// Message text with mentions of the bot user and its managed roles removed.
pub fn clean_text(content: &str, bot_id: &str, bot_role_ids: &[String]) -> String {
    strip_role_mentions(&strip_bot_mention(content, bot_id), bot_role_ids)
}

/// Thread name from the first line of the message.
pub fn thread_name(text: &str) -> String {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty());
    match first {
        None => "Conversation".to_owned(),
        Some(line) if line.chars().count() <= THREAD_NAME_CHARS => line.to_owned(),
        Some(line) => {
            let mut name: String = line.chars().take(THREAD_NAME_CHARS - 1).collect();
            name.push('…');
            name
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::commands::tests::{MemBindings, directory, policy};

    /// Records every API call; threads are numbered `t1`, `t2`, …
    #[derive(Default)]
    pub(crate) struct FakeApi {
        pub threads: Mutex<HashMap<String, ChannelPlacement>>,
        pub calls: Mutex<Vec<String>>,
        /// Calls starting with one of these prefixes are logged, then fail.
        pub failing: Mutex<Vec<String>>,
        /// Full content of every `send_message`, in order.
        pub sent: Mutex<Vec<String>>,
        /// Number of [`DiscordApi::placement`] lookups.
        pub placements: Mutex<usize>,
    }

    impl FakeApi {
        /// Log `call`; fail it when it matches a prefix in `failing`.
        fn op(&self, call: String) -> Result<(), ChannelError> {
            let fails = self
                .failing
                .lock()
                .unwrap()
                .iter()
                .any(|p| call.starts_with(p.as_str()));
            self.log(call.clone());
            if fails {
                Err(ChannelError::Other(format!("fake failure: {call}")))
            } else {
                Ok(())
            }
        }

        fn with_thread(self, thread: &str, parent: &str, by_bot: bool) -> Self {
            self.threads.lock().unwrap().insert(
                thread.into(),
                ChannelPlacement::Thread {
                    parent_id: parent.into(),
                    created_by_bot: by_bot,
                },
            );
            self
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn log(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    #[async_trait]
    impl DiscordApi for FakeApi {
        async fn placement(&self, channel_id: &str) -> Result<ChannelPlacement, ChannelError> {
            *self.placements.lock().unwrap() += 1;
            Ok(self
                .threads
                .lock()
                .unwrap()
                .get(channel_id)
                .cloned()
                .unwrap_or(ChannelPlacement::Main))
        }
        async fn create_thread_from_message(
            &self,
            channel_id: &str,
            message_id: &str,
            name: &str,
        ) -> Result<String, ChannelError> {
            self.log(format!("thread_from {channel_id} {message_id} {name}"));
            Ok("t-new".into())
        }
        async fn create_thread(
            &self,
            channel_id: &str,
            name: &str,
        ) -> Result<String, ChannelError> {
            self.log(format!("thread {channel_id} {name}"));
            Ok(format!("t{}", self.calls.lock().unwrap().len()))
        }
        async fn send_message(&self, channel_id: &str, content: &str) -> Result<(), ChannelError> {
            self.log(format!("send {channel_id} {}", content.chars().count()));
            self.sent.lock().unwrap().push(content.to_owned());
            Ok(())
        }
        async fn reply(
            &self,
            channel_id: &str,
            message_id: &str,
            content: &str,
        ) -> Result<(), ChannelError> {
            self.log(format!("reply {channel_id} {message_id} {content}"));
            Ok(())
        }
        async fn broadcast_typing(&self, channel_id: &str) -> Result<(), ChannelError> {
            self.log(format!("typing {channel_id}"));
            Ok(())
        }
        async fn create_reaction(
            &self,
            channel_id: &str,
            message_id: &str,
            emoji: &str,
        ) -> Result<(), ChannelError> {
            self.op(format!("react {channel_id} {message_id} {emoji}"))
        }
        async fn delete_own_reaction(
            &self,
            channel_id: &str,
            message_id: &str,
            emoji: &str,
        ) -> Result<(), ChannelError> {
            self.op(format!("unreact {channel_id} {message_id} {emoji}"))
        }
        async fn send_message_id(
            &self,
            channel_id: &str,
            content: &str,
        ) -> Result<String, ChannelError> {
            self.op(format!("send_id {channel_id} {content}"))?;
            Ok(format!("p{}", self.calls.lock().unwrap().len()))
        }
        async fn edit_message(
            &self,
            channel_id: &str,
            message_id: &str,
            content: &str,
        ) -> Result<(), ChannelError> {
            self.op(format!("edit {channel_id} {message_id} {content}"))
        }
        async fn delete_message(
            &self,
            channel_id: &str,
            message_id: &str,
        ) -> Result<(), ChannelError> {
            self.op(format!("delete {channel_id} {message_id}"))
        }
        async fn edit_card(
            &self,
            channel_id: &str,
            message_id: &str,
            _card: &crate::proposals::ProposalCard,
        ) -> Result<(), ChannelError> {
            self.op(format!("edit_card {channel_id} {message_id}"))
        }
    }

    /// Records every handed-off message.
    #[derive(Default)]
    struct Inbox(Mutex<Vec<InboundMessage>>);

    impl MessageHandoff for Inbox {
        fn hand_off(&self, msg: InboundMessage) {
            self.0.lock().unwrap().push(msg);
        }
    }

    impl Inbox {
        fn taken(&self) -> Vec<InboundMessage> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    fn router(bound: &[(&str, &str)]) -> MessageRouter {
        MessageRouter::new(policy(), Arc::new(MemBindings::with(bound)), directory())
    }

    /// A saved message (as the ingress stores it) whose placement the
    /// ingress could not tell: the router looks it up in the fake.
    pub(crate) fn payload(
        guild: Option<&str>,
        channel: &str,
        mention: bool,
        text: &str,
    ) -> DiscordMessageV1 {
        DiscordMessageV1 {
            guild_id: guild.map(str::to_owned),
            channel_id: channel.into(),
            message_id: "m1".into(),
            author_id: "u1".into(),
            author_display_name: "Alice".into(),
            author_is_bot: false,
            bot_user_id: "42".into(),
            mentions_bot: mention,
            text: text.into(),
            attachments: vec![],
            placement: PlacementV1::Unknown,
        }
    }

    fn event(channel: &str, mention: bool, text: &str) -> MessageEvent {
        payload(Some("100"), channel, mention, text).into()
    }

    #[tokio::test]
    async fn mention_in_bound_channel_creates_thread_and_dispatches() {
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = router(&[("c1", "agent-a")])
            .route(
                &api,
                &inbox,
                event("c1", true, "Summarize the report\nplease"),
            )
            .await
            .unwrap();
        let expected = ConversationRef {
            channel_kind: "discord".into(),
            channel_key: "c1".into(),
            conversation_key: "t-new".into(),
        };
        assert_eq!(out, RouteOutcome::Dispatched(expected.clone()));
        assert_eq!(api.calls(), vec!["thread_from c1 m1 Summarize the report"]);
        let msgs = inbox.taken();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].conversation, expected);
        assert_eq!(msgs[0].message_id, "m1");
        assert_eq!(msgs[0].author.id, "u1");
        assert_eq!(msgs[0].text, "Summarize the report\nplease");
        // The message that started the thread lives in the bound channel.
        assert_eq!(
            msgs[0].source,
            MessageRef {
                channel_kind: "discord".into(),
                channel_key: "c1".into(),
                message_id: "m1".into(),
            }
        );
    }

    #[tokio::test]
    async fn source_of_thread_message_is_the_thread() {
        let api = FakeApi::default()
            .with_thread("t9", "c1", true)
            .with_thread("t8", "c1", false);
        let inbox = Inbox::default();
        let r = router(&[("c1", "agent-a")]);
        r.route(&api, &inbox, event("t9", false, "follow-up"))
            .await
            .unwrap();
        // A mention in a thread the bot did not create: still the thread.
        r.route(&api, &inbox, event("t8", true, "hi"))
            .await
            .unwrap();
        let sources: Vec<_> = inbox.taken().into_iter().map(|m| m.source).collect();
        let at = |thread: &str| MessageRef {
            channel_kind: "discord".into(),
            channel_key: thread.into(),
            message_id: "m1".into(),
        };
        assert_eq!(sources, vec![at("t9"), at("t8")]);
    }

    #[tokio::test]
    async fn message_in_bot_thread_dispatches_without_mention() {
        let api = FakeApi::default().with_thread("t9", "c1", true);
        let inbox = Inbox::default();
        let out = router(&[("c1", "agent-a")])
            .route(&api, &inbox, event("t9", false, "follow-up"))
            .await
            .unwrap();
        let expected = ConversationRef {
            channel_kind: "discord".into(),
            channel_key: "c1".into(),
            conversation_key: "t9".into(),
        };
        assert_eq!(out, RouteOutcome::Dispatched(expected.clone()));
        assert!(api.calls().is_empty(), "no new thread: {:?}", api.calls());
        assert_eq!(inbox.taken()[0].conversation, expected);
    }

    #[tokio::test]
    async fn foreign_thread_needs_a_mention() {
        let api = FakeApi::default().with_thread("t9", "c1", false);
        let inbox = Inbox::default();
        let r = router(&[("c1", "agent-a")]);
        let out = r
            .route(&api, &inbox, event("t9", false, "hi"))
            .await
            .unwrap();
        assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::NotAddressed));
        let out = r
            .route(&api, &inbox, event("t9", true, "hi"))
            .await
            .unwrap();
        assert!(matches!(out, RouteOutcome::Dispatched(c) if c.conversation_key == "t9"));
    }

    #[tokio::test]
    async fn main_channel_without_mention_is_ignored() {
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = router(&[("c1", "agent-a")])
            .route(&api, &inbox, event("c1", false, "chatter"))
            .await
            .unwrap();
        assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::NotAddressed));
        assert!(api.calls().is_empty() && inbox.taken().is_empty());
    }

    #[tokio::test]
    async fn mention_in_unbound_channel_replies_without_dispatch() {
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = router(&[("c1", "agent-a")])
            .route(&api, &inbox, event("c2", true, "hello"))
            .await
            .unwrap();
        assert_eq!(out, RouteOutcome::NotBound);
        assert_eq!(api.calls(), vec![format!("reply c2 m1 {NOT_BOUND_REPLY}")]);
        assert!(inbox.taken().is_empty());
    }

    #[tokio::test]
    async fn bot_thread_in_unbound_channel_is_ignored_silently() {
        let api = FakeApi::default().with_thread("t9", "c2", true);
        let inbox = Inbox::default();
        let out = router(&[])
            .route(&api, &inbox, event("t9", false, "hello"))
            .await
            .unwrap();
        assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::NotAddressed));
        assert!(api.calls().is_empty());
    }

    #[tokio::test]
    async fn disabled_agent_replies_without_dispatch() {
        let inbox = Inbox::default();
        let r = router(&[("c1", "agent-off")]);
        let api = FakeApi::default().with_thread("t9", "c1", true);
        for ev in [event("c1", true, "hello"), event("t9", false, "hello")] {
            let channel = ev.channel_id.clone();
            let out = r.route(&api, &inbox, ev).await.unwrap();
            assert_eq!(
                out,
                RouteOutcome::AgentDisabled(AgentId::new("agent-off").unwrap())
            );
            let last = api.calls().pop().unwrap();
            assert!(
                last.starts_with(&format!("reply {channel} m1")) && last.contains("disabled"),
                "{last}"
            );
        }
        assert!(inbox.taken().is_empty());
        assert!(api.calls().iter().all(|c| !c.starts_with("thread")));
    }

    #[tokio::test]
    async fn binding_to_removed_agent_replies() {
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = router(&[("c1", "ghost")])
            .route(&api, &inbox, event("c1", true, "hello"))
            .await
            .unwrap();
        assert_eq!(
            out,
            RouteOutcome::AgentUnknown(AgentId::new("ghost").unwrap())
        );
        assert!(inbox.taken().is_empty());
    }

    #[tokio::test]
    async fn bot_messages_are_ignored() {
        let api = FakeApi::default().with_thread("t9", "c1", true);
        let inbox = Inbox::default();
        let r = router(&[("c1", "agent-a")]);
        for channel in ["c1", "t9"] {
            let mut ev = event(channel, true, "I am a bot");
            ev.author_is_bot = true;
            let out = r.route(&api, &inbox, ev).await.unwrap();
            assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::FromBot));
        }
        assert!(api.calls().is_empty() && inbox.taken().is_empty());
    }

    const OWNER: &str = "7";
    const DM: &str = "800";

    /// Access whose every check fails (a database outage).
    struct BrokenAccess;

    #[async_trait]
    impl TenantAccess for BrokenAccess {
        async fn check_guild(&self, _: &str) -> Result<bool, crate::BackendError> {
            Err(crate::BackendError("db down".into()))
        }
        async fn check_admin(&self, _: &crate::Invoker) -> Result<bool, crate::BackendError> {
            Err(crate::BackendError("db down".into()))
        }
        async fn check_owner(&self, _: &str) -> Result<bool, crate::BackendError> {
            Err(crate::BackendError("db down".into()))
        }
    }

    /// Router of a tenant whose owner is [`OWNER`] (user `1` is an admin
    /// only) and whose default agent is `direct`.
    fn dm_router(direct: Option<&str>) -> MessageRouter {
        let mut agents = (*directory()).clone();
        if let Some(a) = direct {
            agents = agents.with_default_agent(AgentId::new(a).unwrap());
        }
        let access = (*policy()).clone().with_owners([OWNER]);
        MessageRouter::new(
            Arc::new(access),
            Arc::new(MemBindings::with(&[(DM, "agent-b")])),
            Arc::new(agents),
        )
    }

    fn dm_event(author: &str, text: &str) -> MessageEvent {
        let mut ev = event(DM, false, text);
        ev.guild_id = None;
        ev.author.id = author.into();
        ev
    }

    fn dm_conversation() -> ConversationRef {
        ConversationRef {
            channel_kind: "discord".into(),
            channel_key: DM.into(),
            conversation_key: DM.into(),
        }
    }

    #[tokio::test]
    async fn owner_direct_message_goes_to_the_default_agent_without_thread() {
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = dm_router(Some("agent-a"))
            .route(&api, &inbox, dm_event(OWNER, "remember Falcon"))
            .await
            .unwrap();
        assert_eq!(out, RouteOutcome::Dispatched(dm_conversation()));
        // No thread, no reply, no guild check (the DM has no allowed guild).
        assert!(api.calls().is_empty(), "{:?}", api.calls());
        let msgs = inbox.taken();
        assert_eq!(msgs.len(), 1);
        let m = &msgs[0];
        assert_eq!(m.route, InboundRoute::OwnerDirect);
        assert_eq!(m.conversation, dm_conversation());
        assert_eq!(
            m.source,
            MessageRef {
                channel_kind: "discord".into(),
                channel_key: DM.into(),
                message_id: "m1".into(),
            }
        );
        assert_eq!(m.author.id, OWNER);
        assert_eq!(m.text, "remember Falcon");
    }

    #[tokio::test]
    async fn owner_direct_message_passes_attachments() {
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let mut ev = dm_event(OWNER, "");
        let file = Attachment {
            filename: "report.pdf".into(),
            url: "https://cdn.discordapp.com/attachments/800/1/report.pdf".into(),
            size: 1234,
        };
        ev.attachments = vec![file.clone()];
        let out = dm_router(Some("agent-a"))
            .route(&api, &inbox, ev)
            .await
            .unwrap();
        assert_eq!(out, RouteOutcome::Dispatched(dm_conversation()));
        let msgs = inbox.taken();
        assert_eq!(msgs[0].attachments, vec![file]);
        assert_eq!(msgs[0].message_id, "m1");
    }

    #[tokio::test]
    async fn direct_messages_from_non_owners_are_ignored_silently() {
        // An admin of this tenant, a non-member, an owner of another tenant
        // (not a member here); then a bot.
        let r = dm_router(Some("agent-a"));
        for author in ["1", "9", "other-tenant-owner"] {
            let api = FakeApi::default();
            let inbox = Inbox::default();
            let out = r.route(&api, &inbox, dm_event(author, "hi")).await.unwrap();
            assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::DirectMessage));
            assert!(api.calls().is_empty(), "{author}: {:?}", api.calls());
            assert!(inbox.taken().is_empty());
        }
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let mut ev = dm_event(OWNER, "hi");
        ev.author_is_bot = true;
        let out = r.route(&api, &inbox, ev).await.unwrap();
        assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::FromBot));
        assert!(api.calls().is_empty() && inbox.taken().is_empty());
    }

    #[tokio::test]
    async fn owner_check_error_fails_closed() {
        let r = MessageRouter::new(
            Arc::new(BrokenAccess),
            Arc::new(MemBindings::default()),
            Arc::new(
                (*directory())
                    .clone()
                    .with_default_agent(AgentId::new("agent-a").unwrap()),
            ),
        );
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = r.route(&api, &inbox, dm_event(OWNER, "hi")).await.unwrap();
        assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::DirectMessage));
        assert!(api.calls().is_empty() && inbox.taken().is_empty());
    }

    #[tokio::test]
    async fn owner_without_default_agent_gets_an_explanation() {
        // Not set, and set to an agent that no longer exists.
        for direct in [None, Some("ghost")] {
            let api = FakeApi::default();
            let inbox = Inbox::default();
            let out = dm_router(direct)
                .route(&api, &inbox, dm_event(OWNER, "hi"))
                .await
                .unwrap();
            assert_eq!(out, RouteOutcome::NoDefaultAgent);
            // The DM channel's binding (if any) is never used.
            assert_eq!(
                api.calls(),
                vec![format!("reply {DM} m1 {NO_DEFAULT_AGENT_REPLY}")]
            );
            assert!(NO_DEFAULT_AGENT_REPLY.contains("console"));
            assert!(inbox.taken().is_empty());
        }
    }

    #[tokio::test]
    async fn owner_with_disabled_default_agent_gets_an_explanation() {
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = dm_router(Some("agent-off"))
            .route(&api, &inbox, dm_event(OWNER, "hi"))
            .await
            .unwrap();
        assert_eq!(
            out,
            RouteOutcome::AgentDisabled(AgentId::new("agent-off").unwrap())
        );
        let calls = api.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(
            calls[0].starts_with(&format!("reply {DM} m1 ")) && calls[0].contains("disabled"),
            "{calls:?}"
        );
        // No status reaction, no run.
        assert!(!calls[0].starts_with("react"));
        assert!(inbox.taken().is_empty());
    }

    #[tokio::test]
    async fn empty_owner_direct_message_is_ignored() {
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = dm_router(Some("agent-a"))
            .route(&api, &inbox, dm_event(OWNER, "  "))
            .await
            .unwrap();
        assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::Empty));
        assert!(api.calls().is_empty() && inbox.taken().is_empty());
    }

    #[tokio::test]
    async fn empty_mention_is_ignored() {
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = router(&[("c1", "agent-a")])
            .route(&api, &inbox, event("c1", true, "   "))
            .await
            .unwrap();
        assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::Empty));
        assert!(api.calls().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn disallowed_guild_is_ignored_and_logged() {
        let logs = log_capture::Capture::default();
        agents_core::testing::ensure_log_capture();
        let _guard = tracing::subscriber::set_default(logs.clone());

        let api = FakeApi::default();
        let inbox = Inbox::default();
        let mut ev = event("c1", true, "hello");
        ev.guild_id = Some("666".into());
        let tenant = TenantId::random();
        let out = router(&[("c1", "agent-a")])
            .with_tenant(tenant)
            .route(&api, &inbox, ev)
            .await
            .unwrap();
        assert_eq!(
            out,
            RouteOutcome::Ignored(IgnoreReason::GuildNotAllowed("666".into()))
        );
        assert!(api.calls().is_empty() && inbox.taken().is_empty());
        let lines = logs.lines();
        assert!(
            lines.iter().any(|l| l.contains("WARN")
                && l.contains("guild_id=666")
                && l.contains(&format!("tenant_id={tenant}"))),
            "{lines:?}"
        );
    }

    #[test]
    fn mention_is_stripped() {
        assert_eq!(strip_bot_mention("<@42> hello <@!42>", "42"), "hello");
        assert_eq!(strip_bot_mention("<@43> hello", "42"), "<@43> hello");
    }

    #[test]
    fn bot_role_mention_is_stripped() {
        let roles = vec!["7".to_owned()];
        assert_eq!(strip_role_mentions("<@&7> 你好", &roles), "你好");
        assert_eq!(strip_role_mentions("<@&8> hi", &roles), "<@&8> hi");
        assert_eq!(strip_role_mentions("<@&7> hi", &[]), "<@&7> hi");
    }

    #[test]
    fn managed_role_mention_counts_as_bot_mention() {
        let roles = managed_role_ids([("7", Some("42")), ("8", None), ("9", Some("43"))], "42");
        assert_eq!(roles, vec!["7".to_owned()]);
        let none: [&str; 0] = [];
        assert!(mentions_bot(none, ["7"], "42", &roles));
        assert!(mentions_bot(["42"], none, "42", &roles));
        // Another bot's managed role, a plain role or another user: no.
        assert!(!mentions_bot(none, ["9"], "42", &roles));
        assert!(!mentions_bot(none, ["8"], "42", &roles));
        assert!(!mentions_bot(["43"], none, "42", &roles));
        assert_eq!(clean_text("<@&7> 你好 <@42>", "42", &roles), "你好");
    }

    #[tokio::test]
    async fn managed_role_mention_in_bound_channel_creates_thread() {
        // Spec "提及 bot 的受管理身分組": same as mentioning the bot.
        let roles = managed_role_ids([("7", Some("42"))], "42");
        let none: [&str; 0] = [];
        let content = "<@&7> what's new?";
        let mut ev = event("c1", mentions_bot(none, ["7"], "42", &roles), "");
        ev.text = clean_text(content, "42", &roles);
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = router(&[("c1", "agent-a")])
            .route(&api, &inbox, ev)
            .await
            .unwrap();
        assert!(
            matches!(&out, RouteOutcome::Dispatched(c) if c.conversation_key == "t-new"),
            "{out:?}"
        );
        assert_eq!(api.calls(), vec!["thread_from c1 m1 what's new?"]);
        assert_eq!(inbox.taken()[0].text, "what's new?");
    }

    /// The ingress' placement is used as is; only `unknown` is looked up.
    #[tokio::test]
    async fn placement_from_the_payload_is_used_without_a_lookup() {
        // The fake would say "main channel": the payload says otherwise.
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let r = router(&[("c1", "agent-a")]);
        let mut msg = payload(Some("100"), "t9", false, "follow-up");
        msg.placement = PlacementV1::Thread {
            parent_id: "c1".into(),
            created_by_bot: true,
        };
        let out = r.route(&api, &inbox, msg.into()).await.unwrap();
        assert!(
            matches!(&out, RouteOutcome::Dispatched(c) if c.channel_key == "c1" && c.conversation_key == "t9"),
            "{out:?}"
        );
        assert_eq!(*api.placements.lock().unwrap(), 0);
        assert!(api.calls().is_empty(), "{:?}", api.calls());

        // A thread someone else created needs a mention.
        let mut msg = payload(Some("100"), "t8", false, "hi");
        msg.placement = PlacementV1::Thread {
            parent_id: "c1".into(),
            created_by_bot: false,
        };
        let out = r.route(&api, &inbox, msg.into()).await.unwrap();
        assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::NotAddressed));

        // Main channel from the payload, even if the fake knows a thread.
        let api = FakeApi::default().with_thread("c1", "c0", true);
        let mut msg = payload(Some("100"), "c1", true, "start");
        msg.placement = PlacementV1::Main;
        let out = r.route(&api, &inbox, msg.into()).await.unwrap();
        assert!(
            matches!(&out, RouteOutcome::Dispatched(c) if c.conversation_key == "t-new"),
            "{out:?}"
        );
        assert_eq!(*api.placements.lock().unwrap(), 0);
        assert_eq!(inbox.taken().len(), 2);
    }

    #[tokio::test]
    async fn unknown_placement_is_looked_up() {
        let api = FakeApi::default().with_thread("t9", "c1", true);
        let inbox = Inbox::default();
        let out = router(&[("c1", "agent-a")])
            .route(&api, &inbox, event("t9", false, "follow-up"))
            .await
            .unwrap();
        assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
        assert_eq!(*api.placements.lock().unwrap(), 1);
    }

    #[test]
    fn payload_fields_become_the_event() {
        let mut msg = payload(None, "800", false, "hi");
        msg.attachments = vec![crate::inbound::AttachmentV1 {
            filename: "a.png".into(),
            url: "https://cdn.discordapp.com/a.png".into(),
            size: 7,
        }];
        msg.placement = PlacementV1::Main;
        let ev: MessageEvent = msg.into();
        assert_eq!(ev.guild_id, None);
        assert_eq!(ev.author.id, "u1");
        assert_eq!(ev.author.display_name, "Alice");
        assert_eq!(ev.placement, Some(ChannelPlacement::Main));
        assert_eq!(
            ev.attachments,
            vec![Attachment {
                filename: "a.png".into(),
                url: "https://cdn.discordapp.com/a.png".into(),
                size: 7,
            }]
        );
    }

    /// The spawned handoff reaches the handler without the router waiting
    /// for the run.
    #[tokio::test]
    async fn spawn_handoff_does_not_wait_for_the_run() {
        struct Slow(tokio::sync::mpsc::UnboundedSender<String>);
        #[async_trait]
        impl InboundHandler for Slow {
            async fn handle(&self, msg: InboundMessage) {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                let _ = self.0.send(msg.text);
            }
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handoff = SpawnHandoff(Arc::new(Slow(tx)));
        let api = FakeApi::default();
        let started = std::time::Instant::now();
        let out = router(&[("c1", "agent-a")])
            .route(&api, &handoff, event("c1", true, "hello"))
            .await
            .unwrap();
        assert!(matches!(out, RouteOutcome::Dispatched(_)));
        assert!(started.elapsed() < std::time::Duration::from_millis(200));
        assert_eq!(rx.recv().await.unwrap(), "hello");
    }

    #[test]
    fn thread_names_are_short_first_lines() {
        assert_eq!(thread_name("\n  first line \nsecond"), "first line");
        assert_eq!(thread_name("  "), "Conversation");
        let long = "字".repeat(200);
        let name = thread_name(&long);
        assert_eq!(name.chars().count(), THREAD_NAME_CHARS);
        assert!(name.ends_with('…'));
    }

    /// Minimal `tracing` subscriber that records formatted events.
    pub(crate) mod log_capture {
        use std::fmt::Write as _;
        use std::sync::{Arc, Mutex};

        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};

        #[derive(Clone, Default)]
        pub struct Capture(Arc<Mutex<Vec<String>>>);

        impl Capture {
            pub fn lines(&self) -> Vec<String> {
                self.0.lock().unwrap().clone()
            }
        }

        struct Fields(String);

        impl Visit for Fields {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, " {}={:?}", field.name(), value);
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                let _ = write!(self.0, " {}={}", field.name(), value);
            }
        }

        impl Subscriber for Capture {
            fn enabled(&self, _: &Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn event(&self, event: &Event<'_>) {
                let mut fields = Fields(event.metadata().level().to_string());
                event.record(&mut fields);
                self.0.lock().unwrap().push(fields.0);
            }
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
        }
    }
}
