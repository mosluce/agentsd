//! [`ChannelAdapter`] implementation backed by serenity.

use std::sync::Arc;

use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, MessageRef, OutboundMessage,
    OutboundTarget, RunStatus,
};
use async_trait::async_trait;
use serenity::all::{
    AutoArchiveDuration, ButtonStyle, Cache, ChannelId, ChannelType, CreateActionRow,
    CreateAllowedMentions, CreateButton, CreateEmbed, CreateEmbedFooter, CreateMessage,
    CreateThread, EditMessage, GuildChannel, Http, MessageId, ReactionType, UserId,
};

use crate::KIND;
use crate::api::{CANNOT_MESSAGE_USER, ChannelPlacement, DiscordApi};
use crate::proposals::{ButtonAction, ProposalCard};
use crate::split::{DISCORD_MESSAGE_LIMIT, split_message};
use crate::tables::render_tables;

/// Outbound side of one tenant's bot as a [`ChannelAdapter`]: replies,
/// scheduled results and typing indicators go through the tenant's own bot
/// (its REST client from the [`crate::BotSupervisor`]). Inbound messages
/// arrive through the supervisor's connection, so [`ChannelAdapter::run`]
/// returns immediately.
pub struct TenantDiscordChannel {
    api: Arc<dyn DiscordApi>,
}

impl TenantDiscordChannel {
    pub fn new(api: Arc<dyn DiscordApi>) -> Self {
        Self { api }
    }
}

#[async_trait]
impl ChannelAdapter for TenantDiscordChannel {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn run(&self, _handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        Ok(())
    }

    async fn send(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        deliver(&*self.api, target, msg).await
    }

    async fn indicate_working(&self, conversation: &ConversationRef) -> Result<(), ChannelError> {
        check_kind(&conversation.channel_kind)?;
        self.api
            .broadcast_typing(&conversation.conversation_key)
            .await
    }

    async fn set_status(&self, msg: &MessageRef, status: RunStatus) -> Result<(), ChannelError> {
        set_status(&*self.api, msg, status).await
    }

    async fn post_progress(
        &self,
        conversation: &ConversationRef,
        text: &str,
    ) -> Result<Option<String>, ChannelError> {
        check_kind(&conversation.channel_kind)?;
        let id = self
            .api
            .send_message_id(&conversation.conversation_key, &truncate_message(text))
            .await?;
        Ok(Some(id))
    }

    async fn edit_progress(
        &self,
        conversation: &ConversationRef,
        id: &str,
        text: &str,
    ) -> Result<(), ChannelError> {
        check_kind(&conversation.channel_kind)?;
        self.api
            .edit_message(&conversation.conversation_key, id, &truncate_message(text))
            .await
    }

    async fn delete_progress(
        &self,
        conversation: &ConversationRef,
        id: &str,
    ) -> Result<(), ChannelError> {
        check_kind(&conversation.channel_kind)?;
        self.api
            .delete_message(&conversation.conversation_key, id)
            .await
    }
}

/// Reaction shown while a message is queued or being worked on.
pub const STATUS_WORKING: &str = "👀";
/// Reaction shown when the run finished with a reply.
pub const STATUS_DONE: &str = "✅";
/// Reaction shown when the run failed, timed out or was stopped.
pub const STATUS_FAILED: &str = "❌";

/// Show `status` as the bot's reaction on `msg`: `Working` adds 👀; `Done`
/// and `Failed` remove the bot's own 👀, then add ✅ or ❌. Every step is
/// attempted; the first error is returned (callers treat it as best effort).
pub async fn set_status(
    api: &dyn DiscordApi,
    msg: &MessageRef,
    status: RunStatus,
) -> Result<(), ChannelError> {
    check_kind(&msg.channel_kind)?;
    let (channel, message) = (msg.channel_key.as_str(), msg.message_id.as_str());
    let finished = match status {
        RunStatus::Working => return api.create_reaction(channel, message, STATUS_WORKING).await,
        RunStatus::Done => STATUS_DONE,
        RunStatus::Failed => STATUS_FAILED,
    };
    let removed = api
        .delete_own_reaction(channel, message, STATUS_WORKING)
        .await;
    let added = api.create_reaction(channel, message, finished).await;
    removed.and(added)
}

/// `text` cut to one Discord message (counted in chars, so a multibyte
/// char is never split).
fn truncate_message(text: &str) -> std::borrow::Cow<'_, str> {
    match text.char_indices().nth(DISCORD_MESSAGE_LIMIT) {
        None => text.into(),
        Some((end, _)) => text[..end].into(),
    }
}

/// Deliver `msg` to `target`, with Markdown tables rendered as aligned code
/// blocks (Discord does not render tables) and split into Discord-sized
/// messages. A [`OutboundTarget::NewConversation`] creates a new thread in
/// the channel.
pub async fn deliver(
    api: &dyn DiscordApi,
    target: OutboundTarget,
    msg: OutboundMessage,
) -> Result<ConversationRef, ChannelError> {
    let conversation = match target {
        OutboundTarget::Conversation(conv) => {
            check_kind(&conv.channel_kind)?;
            conv
        }
        OutboundTarget::NewConversation {
            channel_kind,
            channel_key,
            title,
        } => {
            check_kind(&channel_kind)?;
            let name = crate::router::thread_name(&title);
            let thread = api.create_thread(&channel_key, &name).await?;
            ConversationRef {
                channel_kind,
                channel_key,
                conversation_key: thread,
            }
        }
        OutboundTarget::DirectMessage {
            channel_kind,
            user_id,
        } => {
            check_kind(&channel_kind)?;
            let dm = api.open_dm(&user_id).await?;
            ConversationRef {
                channel_kind,
                channel_key: user_id,
                conversation_key: dm,
            }
        }
    };
    let text = render_tables(&msg.text);
    for chunk in split_message(&text, DISCORD_MESSAGE_LIMIT) {
        api.send_message(&conversation.conversation_key, &chunk)
            .await?;
    }
    Ok(conversation)
}

fn check_kind(kind: &str) -> Result<(), ChannelError> {
    if kind == KIND {
        Ok(())
    } else {
        Err(ChannelError::Other(format!(
            "conversation of kind `{kind}` sent to the discord adapter"
        )))
    }
}

fn parse_id(id: &str) -> Result<u64, ChannelError> {
    id.parse::<u64>()
        .ok()
        .filter(|&n| n != 0)
        .ok_or_else(|| ChannelError::Other(format!("invalid discord id {id:?}")))
}

fn http_err(what: &str) -> impl FnOnce(serenity::Error) -> ChannelError + '_ {
    move |e| {
        let code = match &e {
            serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(r)) => {
                Some(r.error.code)
            }
            _ => None,
        };
        if code == Some(CANNOT_MESSAGE_USER) {
            ChannelError::Other(format!("discord {what} failed: {CANNOT_MESSAGE_USER_TEXT}"))
        } else {
            ChannelError::Other(format!("discord {what} failed: {e}"))
        }
    }
}

/// Shown (e.g. in the console's schedule list) when a direct message could
/// not be delivered.
pub const CANNOT_MESSAGE_USER_TEXT: &str = "the recipient does not accept direct messages from \
     this bot or shares no server with it (Discord error 50007)";

/// [`DiscordApi`] over serenity's HTTP client (and gateway cache, when
/// running inside the event loop).
#[derive(Clone)]
pub(crate) struct SerenityApi {
    http: Arc<Http>,
    cache: Option<Arc<Cache>>,
}

impl SerenityApi {
    pub(crate) fn new(http: Arc<Http>, cache: Option<Arc<Cache>>) -> Self {
        Self { http, cache }
    }

    /// Look a channel or thread up in the gateway cache (only allowed guilds
    /// are of interest, so scanning the few cached guilds is cheap).
    fn cached_channel(&self, id: ChannelId) -> Option<GuildChannel> {
        let cache = self.cache.as_ref()?;
        cache.guilds().into_iter().find_map(|gid| {
            let guild = cache.guild(gid)?;
            guild
                .channels
                .get(&id)
                .or_else(|| guild.threads.iter().find(|t| t.id == id))
                .cloned()
        })
    }

    async fn bot_id(&self) -> Result<UserId, ChannelError> {
        match &self.cache {
            Some(cache) => Ok(cache.current_user().id),
            None => Ok(self
                .http
                .get_current_user()
                .await
                .map_err(http_err("get current user"))?
                .id),
        }
    }
}

/// Messages from agents must never ping users, roles or @everyone.
pub(crate) fn no_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
}

/// The embed of a proposal card.
pub(crate) fn card_embed(card: &ProposalCard) -> CreateEmbed {
    card.fields.iter().fold(
        CreateEmbed::new()
            .title(&card.title)
            .description(&card.description)
            .colour(card.color)
            .footer(CreateEmbedFooter::new(&card.footer)),
        |embed, f| embed.field(&f.name, &f.value, f.inline),
    )
}

/// The card's buttons as one action row; none when the card has no
/// buttons (which removes them on an edit).
pub(crate) fn card_components(card: &ProposalCard) -> Vec<CreateActionRow> {
    if card.buttons.is_empty() {
        return Vec::new();
    }
    let buttons = card
        .buttons
        .iter()
        .map(|b| {
            CreateButton::new(&b.custom_id)
                .label(&b.label)
                .style(match b.action {
                    ButtonAction::Approve => ButtonStyle::Success,
                    ButtonAction::Reject => ButtonStyle::Danger,
                })
        })
        .collect();
    vec![CreateActionRow::Buttons(buttons)]
}

#[async_trait]
impl DiscordApi for SerenityApi {
    async fn placement(&self, channel_id: &str) -> Result<ChannelPlacement, ChannelError> {
        let id = ChannelId::new(parse_id(channel_id)?);
        let channel = match self.cached_channel(id) {
            Some(ch) => ch,
            None => id
                .to_channel(&*self.http)
                .await
                .map_err(http_err("get channel"))?
                .guild()
                .ok_or_else(|| {
                    ChannelError::Other(format!("{channel_id} is not a guild channel"))
                })?,
        };
        let is_thread = matches!(
            channel.kind,
            ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::NewsThread
        );
        match (is_thread, channel.parent_id) {
            (true, Some(parent)) => Ok(ChannelPlacement::Thread {
                parent_id: parent.to_string(),
                created_by_bot: channel.owner_id == Some(self.bot_id().await?),
            }),
            _ => Ok(ChannelPlacement::Main),
        }
    }

    async fn create_thread_from_message(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> Result<String, ChannelError> {
        let thread = ChannelId::new(parse_id(channel_id)?)
            .create_thread_from_message(
                &*self.http,
                MessageId::new(parse_id(message_id)?),
                CreateThread::new(name).auto_archive_duration(AutoArchiveDuration::OneDay),
            )
            .await
            .map_err(http_err("create thread"))?;
        Ok(thread.id.to_string())
    }

    async fn create_thread(&self, channel_id: &str, name: &str) -> Result<String, ChannelError> {
        let thread = ChannelId::new(parse_id(channel_id)?)
            .create_thread(
                &*self.http,
                CreateThread::new(name)
                    .kind(ChannelType::PublicThread)
                    .auto_archive_duration(AutoArchiveDuration::OneDay),
            )
            .await
            .map_err(http_err("create thread"))?;
        Ok(thread.id.to_string())
    }

    async fn send_message(&self, channel_id: &str, content: &str) -> Result<(), ChannelError> {
        ChannelId::new(parse_id(channel_id)?)
            .send_message(
                &*self.http,
                CreateMessage::new()
                    .content(content)
                    .allowed_mentions(no_mentions()),
            )
            .await
            .map_err(http_err("send message"))?;
        Ok(())
    }

    async fn reply(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<(), ChannelError> {
        let channel = ChannelId::new(parse_id(channel_id)?);
        let message = MessageId::new(parse_id(message_id)?);
        channel
            .send_message(
                &*self.http,
                CreateMessage::new()
                    .content(content)
                    .reference_message((channel, message))
                    .allowed_mentions(no_mentions()),
            )
            .await
            .map_err(http_err("reply"))?;
        Ok(())
    }

    async fn broadcast_typing(&self, channel_id: &str) -> Result<(), ChannelError> {
        ChannelId::new(parse_id(channel_id)?)
            .broadcast_typing(&*self.http)
            .await
            .map_err(http_err("typing"))
    }

    async fn send_card(
        &self,
        channel_id: &str,
        card: &ProposalCard,
    ) -> Result<String, ChannelError> {
        let message = ChannelId::new(parse_id(channel_id)?)
            .send_message(
                &*self.http,
                CreateMessage::new()
                    .embed(card_embed(card))
                    .components(card_components(card))
                    .allowed_mentions(no_mentions()),
            )
            .await
            .map_err(http_err("send proposal card"))?;
        Ok(message.id.to_string())
    }

    async fn edit_card(
        &self,
        channel_id: &str,
        message_id: &str,
        card: &ProposalCard,
    ) -> Result<(), ChannelError> {
        ChannelId::new(parse_id(channel_id)?)
            .edit_message(
                &*self.http,
                MessageId::new(parse_id(message_id)?),
                EditMessage::new()
                    .embed(card_embed(card))
                    .components(card_components(card))
                    .allowed_mentions(no_mentions()),
            )
            .await
            .map_err(http_err("edit proposal card"))?;
        Ok(())
    }

    async fn open_dm(&self, user_id: &str) -> Result<String, ChannelError> {
        let channel = UserId::new(parse_id(user_id)?)
            .create_dm_channel(&*self.http)
            .await
            .map_err(http_err("open direct message"))?;
        Ok(channel.id.to_string())
    }

    async fn create_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), ChannelError> {
        ChannelId::new(parse_id(channel_id)?)
            .create_reaction(
                &*self.http,
                MessageId::new(parse_id(message_id)?),
                ReactionType::Unicode(emoji.to_owned()),
            )
            .await
            .map_err(http_err("add reaction"))
    }

    async fn delete_own_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), ChannelError> {
        // No user id: removes the bot's own reaction.
        ChannelId::new(parse_id(channel_id)?)
            .delete_reaction(
                &*self.http,
                MessageId::new(parse_id(message_id)?),
                None,
                ReactionType::Unicode(emoji.to_owned()),
            )
            .await
            .map_err(http_err("remove reaction"))
    }

    async fn send_message_id(
        &self,
        channel_id: &str,
        content: &str,
    ) -> Result<String, ChannelError> {
        let message = ChannelId::new(parse_id(channel_id)?)
            .send_message(
                &*self.http,
                CreateMessage::new()
                    .content(content)
                    .allowed_mentions(no_mentions()),
            )
            .await
            .map_err(http_err("send message"))?;
        Ok(message.id.to_string())
    }

    async fn edit_message(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<(), ChannelError> {
        ChannelId::new(parse_id(channel_id)?)
            .edit_message(
                &*self.http,
                MessageId::new(parse_id(message_id)?),
                EditMessage::new()
                    .content(content)
                    .allowed_mentions(no_mentions()),
            )
            .await
            .map_err(http_err("edit message"))?;
        Ok(())
    }

    async fn delete_message(&self, channel_id: &str, message_id: &str) -> Result<(), ChannelError> {
        ChannelId::new(parse_id(channel_id)?)
            .delete_message(&*self.http, MessageId::new(parse_id(message_id)?))
            .await
            .map_err(http_err("delete message"))
    }

    async fn channel_guild(&self, channel_id: &str) -> Result<Option<String>, ChannelError> {
        let id = ChannelId::new(parse_id(channel_id)?);
        if let Some(ch) = self.cached_channel(id) {
            return Ok(Some(ch.guild_id.to_string()));
        }
        let channel = id
            .to_channel(&*self.http)
            .await
            .map_err(http_err("get channel"))?;
        Ok(channel.guild().map(|ch| ch.guild_id.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::tests::FakeApi;

    fn text(len: usize) -> OutboundMessage {
        OutboundMessage {
            text: "a ".repeat(len / 2),
        }
    }

    #[tokio::test]
    async fn sends_chunks_into_existing_thread() {
        let api = FakeApi::default();
        let conv = ConversationRef {
            channel_kind: KIND.into(),
            channel_key: "c1".into(),
            conversation_key: "t1".into(),
        };
        let out = deliver(&api, OutboundTarget::Conversation(conv.clone()), text(4500))
            .await
            .unwrap();
        assert_eq!(out, conv);
        let calls = api.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 3);
        assert!(calls.iter().all(|c| c.starts_with("send t1 ")));
    }

    fn conversation() -> ConversationRef {
        ConversationRef {
            channel_kind: KIND.into(),
            channel_key: "c1".into(),
            conversation_key: "t1".into(),
        }
    }

    #[tokio::test]
    async fn tables_are_sent_as_aligned_code_blocks() {
        let api = FakeApi::default();
        let msg = OutboundMessage {
            text: "Prices:\n\n| 代號 | 名稱 | 漲跌 |\n|---|---|---:|\n\
                   | 2330 | **台積電** | +1.2% |\n| TSM | `TSMC` | -0.5% |\n\nDone."
                .into(),
        };
        deliver(&api, OutboundTarget::Conversation(conversation()), msg)
            .await
            .unwrap();
        let sent = api.sent.lock().unwrap().clone();
        assert_eq!(
            sent,
            vec![
                "Prices:\n\n```\n\
                 代號  名稱     漲跌\n\
                 ----  ------  -----\n\
                 2330  台積電  +1.2%\n\
                 TSM   TSMC    -0.5%\n\
                 ```\n\nDone."
            ]
        );
    }

    #[tokio::test]
    async fn long_table_is_split_with_balanced_fences() {
        let api = FakeApi::default();
        let rows: String = (0..120)
            .map(|i| format!("| {i} | 台積電 {i} | {} |\n", 1000 + i))
            .collect();
        let msg = OutboundMessage {
            text: format!("Intro\n\n| # | name | close |\n|---|---|---:|\n{rows}\nOutro"),
        };
        deliver(&api, OutboundTarget::Conversation(conversation()), msg)
            .await
            .unwrap();
        let sent = api.sent.lock().unwrap().clone();
        assert!(sent.len() >= 2, "{} messages", sent.len());
        for (i, m) in sent.iter().enumerate() {
            assert!(
                m.chars().count() <= DISCORD_MESSAGE_LIMIT,
                "message {i} has {} chars",
                m.chars().count()
            );
            let fences = m
                .lines()
                .filter(|l| l.trim_start().starts_with("```"))
                .count();
            assert_eq!(fences % 2, 0, "message {i} has unbalanced fences:\n{m}");
            assert!(!m.contains('|'), "message {i} still has a raw table:\n{m}");
        }
        assert!(
            sent[0].starts_with("Intro\n\n```\n#    name"),
            "{}",
            sent[0]
        );
        assert!(sent.last().unwrap().ends_with("```\n\nOutro"));
        let all = sent.concat();
        for i in 0..120 {
            assert!(all.contains(&format!("台積電 {i} ")), "row {i} missing");
        }
    }

    #[tokio::test]
    async fn new_conversation_creates_thread_in_channel() {
        let api = FakeApi::default();
        let target = OutboundTarget::NewConversation {
            channel_kind: KIND.into(),
            channel_key: "c1".into(),
            title: "Daily summary".into(),
        };
        let out = deliver(&api, target, text(10)).await.unwrap();
        assert_eq!(out.channel_key, "c1");
        assert_eq!(out.conversation_key, "t1");
        let calls = api.calls.lock().unwrap().clone();
        assert_eq!(calls, vec!["thread c1 Daily summary", "send t1 9"]);
    }

    #[tokio::test]
    async fn rejects_foreign_channel_kind() {
        let api = FakeApi::default();
        let conv = ConversationRef {
            channel_kind: "line".into(),
            channel_key: "c1".into(),
            conversation_key: "t1".into(),
        };
        assert!(
            deliver(&api, OutboundTarget::Conversation(conv), text(10))
                .await
                .is_err()
        );
        assert!(api.calls.lock().unwrap().is_empty());
    }

    /// Direct-message side of Discord: users who closed their DMs fail on
    /// send (50007), users the bot cannot reach at all fail on open.
    #[derive(Default)]
    struct DmApi {
        closed: Vec<&'static str>,
        unreachable: Vec<&'static str>,
        calls: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DiscordApi for DmApi {
        async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
            Ok(ChannelPlacement::Main)
        }
        async fn create_thread_from_message(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<String, ChannelError> {
            unreachable!("no threads for direct messages")
        }
        async fn create_thread(&self, channel_id: &str, _: &str) -> Result<String, ChannelError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("thread {channel_id}"));
            Ok("t1".into())
        }
        async fn send_message(&self, channel_id: &str, _: &str) -> Result<(), ChannelError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("send {channel_id}"));
            match channel_id.strip_prefix("dm-") {
                Some(user) if self.closed.contains(&user) => Err(ChannelError::Other(format!(
                    "discord send message failed: {CANNOT_MESSAGE_USER_TEXT}"
                ))),
                _ => Ok(()),
            }
        }
        async fn reply(&self, _: &str, _: &str, _: &str) -> Result<(), ChannelError> {
            unreachable!()
        }
        async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
            Ok(())
        }
        async fn open_dm(&self, user_id: &str) -> Result<String, ChannelError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("open_dm {user_id}"));
            if self.unreachable.contains(&user_id) {
                return Err(ChannelError::Other(format!(
                    "discord open direct message failed: {CANNOT_MESSAGE_USER_TEXT}"
                )));
            }
            Ok(format!("dm-{user_id}"))
        }
    }

    fn dm(user: &str) -> OutboundTarget {
        OutboundTarget::DirectMessage {
            channel_kind: KIND.into(),
            user_id: user.into(),
        }
    }

    #[tokio::test]
    async fn direct_message_opens_dm_then_sends() {
        let api = DmApi::default();
        let out = deliver(&api, dm("42"), text(10)).await.unwrap();
        assert_eq!(out.channel_key, "42");
        assert_eq!(out.conversation_key, "dm-42");
        assert_eq!(
            api.calls.lock().unwrap().clone(),
            vec!["open_dm 42", "send dm-42"]
        );
    }

    #[tokio::test]
    async fn direct_message_to_user_with_closed_dms_fails_without_fallback() {
        let api = DmApi {
            closed: vec!["42"],
            ..DmApi::default()
        };
        let err = deliver(&api, dm("42"), text(10)).await.unwrap_err();
        assert!(err.to_string().contains("50007"), "{err}");
        let calls = api.calls.lock().unwrap().clone();
        assert_eq!(calls, vec!["open_dm 42", "send dm-42"]);
        assert!(!calls.iter().any(|c| c.starts_with("thread")));
    }

    #[tokio::test]
    async fn direct_message_to_user_without_shared_server_fails_without_fallback() {
        let api = DmApi {
            unreachable: vec!["42"],
            ..DmApi::default()
        };
        let err = deliver(&api, dm("42"), text(10)).await.unwrap_err();
        assert!(err.to_string().contains("50007"), "{err}");
        assert_eq!(api.calls.lock().unwrap().clone(), vec!["open_dm 42"]);
    }

    #[tokio::test]
    async fn direct_message_of_foreign_kind_is_rejected() {
        let api = DmApi::default();
        let target = OutboundTarget::DirectMessage {
            channel_kind: "line".into(),
            user_id: "42".into(),
        };
        assert!(deliver(&api, target, text(10)).await.is_err());
        assert!(api.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn default_open_dm_is_unsupported() {
        let api = FakeApi::default();
        assert!(deliver(&api, dm("42"), text(10)).await.is_err());
        assert!(api.calls.lock().unwrap().is_empty());
    }

    fn source() -> MessageRef {
        MessageRef {
            channel_kind: KIND.into(),
            channel_key: "c1".into(),
            message_id: "m1".into(),
        }
    }

    fn thread() -> ConversationRef {
        ConversationRef {
            channel_kind: KIND.into(),
            channel_key: "c1".into(),
            conversation_key: "t1".into(),
        }
    }

    fn adapter(api: &Arc<FakeApi>) -> TenantDiscordChannel {
        TenantDiscordChannel::new(api.clone())
    }

    #[tokio::test]
    async fn status_working_then_done_swaps_reactions() {
        let api = Arc::new(FakeApi::default());
        let ch = adapter(&api);
        ch.set_status(&source(), RunStatus::Working).await.unwrap();
        ch.set_status(&source(), RunStatus::Done).await.unwrap();
        assert_eq!(
            api.calls.lock().unwrap().clone(),
            vec!["react c1 m1 👀", "unreact c1 m1 👀", "react c1 m1 ✅"]
        );
    }

    #[tokio::test]
    async fn status_working_then_failed_swaps_reactions() {
        let api = Arc::new(FakeApi::default());
        let ch = adapter(&api);
        ch.set_status(&source(), RunStatus::Working).await.unwrap();
        ch.set_status(&source(), RunStatus::Failed).await.unwrap();
        assert_eq!(
            api.calls.lock().unwrap().clone(),
            vec!["react c1 m1 👀", "unreact c1 m1 👀", "react c1 m1 ❌"]
        );
    }

    #[tokio::test]
    async fn status_errors_are_returned_after_trying_every_step() {
        let api = Arc::new(FakeApi::default());
        api.failing.lock().unwrap().push("unreact".into());
        let ch = adapter(&api);
        let err = ch.set_status(&source(), RunStatus::Done).await.unwrap_err();
        assert!(err.to_string().contains("unreact"), "{err}");
        // The final reaction is still attempted.
        assert_eq!(
            api.calls.lock().unwrap().clone(),
            vec!["unreact c1 m1 👀", "react c1 m1 ✅"]
        );

        let api = Arc::new(FakeApi::default());
        api.failing.lock().unwrap().push("react".into());
        let ch = adapter(&api);
        assert!(ch.set_status(&source(), RunStatus::Working).await.is_err());
        let err = ch
            .set_status(&source(), RunStatus::Failed)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("react c1 m1 ❌"), "{err}");
    }

    #[tokio::test]
    async fn status_of_foreign_kind_is_rejected() {
        let api = Arc::new(FakeApi::default());
        let mut msg = source();
        msg.channel_kind = "line".into();
        assert!(
            adapter(&api)
                .set_status(&msg, RunStatus::Working)
                .await
                .is_err()
        );
        assert!(api.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn progress_message_is_posted_edited_and_deleted_in_the_thread() {
        let api = Arc::new(FakeApi::default());
        let ch = adapter(&api);
        let id = ch.post_progress(&thread(), "working").await.unwrap();
        assert_eq!(id.as_deref(), Some("p1"));
        ch.edit_progress(&thread(), "p1", "still working")
            .await
            .unwrap();
        ch.delete_progress(&thread(), "p1").await.unwrap();
        assert_eq!(
            api.calls.lock().unwrap().clone(),
            vec![
                "send_id t1 working",
                "edit t1 p1 still working",
                "delete t1 p1"
            ]
        );
    }

    #[tokio::test]
    async fn progress_errors_are_returned() {
        let api = Arc::new(FakeApi::default());
        api.failing
            .lock()
            .unwrap()
            .extend(["send_id".into(), "edit".into(), "delete".into()]);
        let ch = adapter(&api);
        assert!(ch.post_progress(&thread(), "x").await.is_err());
        assert!(ch.edit_progress(&thread(), "p1", "x").await.is_err());
        assert!(ch.delete_progress(&thread(), "p1").await.is_err());
    }

    #[tokio::test]
    async fn long_progress_text_is_truncated_to_one_message() {
        let api = Arc::new(FakeApi::default());
        let ch = adapter(&api);
        let long = "字".repeat(DISCORD_MESSAGE_LIMIT + 10);
        ch.post_progress(&thread(), &long).await.unwrap();
        ch.edit_progress(&thread(), "p1", &long).await.unwrap();
        let calls = api.calls.lock().unwrap().clone();
        let sent = calls[0].strip_prefix("send_id t1 ").unwrap();
        let edited = calls[1].strip_prefix("edit t1 p1 ").unwrap();
        for text in [sent, edited] {
            assert_eq!(text.chars().count(), DISCORD_MESSAGE_LIMIT);
            assert!(text.chars().all(|c| c == '字'));
        }
    }

    /// An owner's direct-message conversation (both keys are the DM channel
    /// id): replies (split, tables converted), typing, progress and status
    /// reactions all target the DM channel, and no thread is created.
    #[tokio::test]
    async fn direct_message_conversation_targets_the_dm_channel() {
        let api = Arc::new(FakeApi::default());
        let ch = adapter(&api);
        let dm = crate::router::direct_conversation("800");
        let source = MessageRef {
            channel_kind: KIND.into(),
            channel_key: "800".into(),
            message_id: "m1".into(),
        };
        ch.set_status(&source, RunStatus::Working).await.unwrap();
        ch.indicate_working(&dm).await.unwrap();
        let id = ch.post_progress(&dm, "working").await.unwrap().unwrap();
        ch.edit_progress(&dm, &id, "still").await.unwrap();
        ch.delete_progress(&dm, &id).await.unwrap();
        let reply = OutboundMessage {
            text: format!(
                "| a | b |\n|---|---|\n| 1 | 2 |\n\n{}",
                "word ".repeat(DISCORD_MESSAGE_LIMIT / 4)
            ),
        };
        let out = ch
            .send(OutboundTarget::Conversation(dm.clone()), reply)
            .await
            .unwrap();
        assert_eq!(out, dm);
        ch.set_status(&source, RunStatus::Done).await.unwrap();

        let calls = api.calls.lock().unwrap().clone();
        assert_eq!(calls[0], "react 800 m1 👀");
        assert_eq!(calls[1], "typing 800");
        assert_eq!(calls[2], "send_id 800 working");
        assert_eq!(calls[3], format!("edit 800 {id} still"));
        assert_eq!(calls[4], format!("delete 800 {id}"));
        let sends: Vec<_> = calls
            .iter()
            .filter(|c| c.starts_with("send 800 "))
            .collect();
        assert!(sends.len() >= 2, "split into several messages: {calls:?}");
        assert_eq!(
            &calls[calls.len() - 2..],
            ["unreact 800 m1 👀", "react 800 m1 ✅"]
        );
        assert!(!calls.iter().any(|c| c.starts_with("thread")), "{calls:?}");
        let sent = api.sent.lock().unwrap().clone();
        assert!(sent[0].starts_with("```\na  b"), "{}", sent[0]);
        assert!(sent.iter().all(|m| !m.contains('|')));
    }

    #[test]
    fn truncation_keeps_short_text_and_char_boundaries() {
        assert_eq!(truncate_message("hi"), "hi");
        let exact = "é".repeat(DISCORD_MESSAGE_LIMIT);
        assert_eq!(truncate_message(&exact), exact);
        let over = format!("{exact}é");
        assert_eq!(truncate_message(&over), exact);
    }

    #[test]
    fn ids_must_be_snowflakes() {
        assert_eq!(parse_id("123").unwrap(), 123);
        for bad in ["", "0", "-1", "abc", "1 2"] {
            assert!(parse_id(bad).is_err(), "{bad}");
        }
    }
}
