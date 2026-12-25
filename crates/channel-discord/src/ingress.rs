//! The ingress side of the inbound queue (inbound-ingress-split D6, D7):
//! gateway events normalized into [`DiscordMessageV1`] /
//! [`DiscordInteractionV1`] and saved, without any tenant data or business
//! decision.
//!
//! Everything here is independent of serenity: the gateway glue (the private
//! `bot` module) extracts plain fields from serenity's types and hands them
//! to these functions, with channel lookups behind [`ChannelLookup`] and the
//! queue behind [`InboundSink`], so each rule is unit-tested with fakes.
//!
//! Message content and interaction tokens are never logged.

use std::collections::BTreeMap;
use std::sync::Arc;

use agents_core::channel::ChannelError;
use agents_store::{NewInboundEvent, Store};
use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::Notify;

use crate::inbound::{
    AttachmentV1, DiscordInteractionV1, DiscordMessageV1, InteractionDataV1, PlacementV1,
};
use crate::router::{clean_text, mentions_bot};

/// Where saved events go.
#[async_trait]
pub trait InboundSink: Send + Sync {
    /// Saves `event`; `Ok(true)` when it is new, `Ok(false)` when it was
    /// already saved (still a success). The error is a short description
    /// without the payload.
    async fn save(&self, event: NewInboundEvent) -> Result<bool, String>;
}

/// [`InboundSink`] over the store's `inbound_events`. After each successful
/// save it wakes the embedded worker's consumer, if any.
#[derive(Clone)]
pub struct InboundQueue {
    store: Store,
    wake: Option<Arc<Notify>>,
}

impl InboundQueue {
    /// `wake` is notified after each save (embedded mode); `None` when the
    /// worker runs in another process and polls.
    pub fn new(store: Store, wake: Option<Arc<Notify>>) -> Self {
        Self { store, wake }
    }
}

#[async_trait]
impl InboundSink for InboundQueue {
    async fn save(&self, event: NewInboundEvent) -> Result<bool, String> {
        let new = self
            .store
            .inbound_events()
            .insert_new(&event, Utc::now())
            .await
            .map_err(|e| e.to_string())?;
        if let Some(wake) = &self.wake {
            wake.notify_one();
        }
        Ok(new)
    }
}

/// What the ingress knows about a guild channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelInfo {
    pub is_thread: bool,
    /// The parent channel of a thread.
    pub parent_id: Option<String>,
    /// The user who created a thread.
    pub owner_id: Option<String>,
}

/// Channel lookups of one gateway connection: its cache first, then REST.
#[async_trait]
pub trait ChannelLookup: Send + Sync {
    /// The channel (or thread) of `guild_id` from the gateway cache.
    fn cached(&self, guild_id: &str, channel_id: &str) -> Option<ChannelInfo>;
    /// `GET /channels/{id}`; `Ok(None)` when it is not a guild channel.
    async fn fetch(&self, channel_id: &str) -> Result<Option<ChannelInfo>, ChannelError>;
}

/// The channel from the cache, else from REST; `None` when neither can
/// tell (logged).
async fn lookup_channel(
    lookup: &dyn ChannelLookup,
    guild_id: &str,
    channel_id: &str,
) -> Option<ChannelInfo> {
    if let Some(info) = lookup.cached(guild_id, channel_id) {
        return Some(info);
    }
    match lookup.fetch(channel_id).await {
        Ok(info) => info,
        Err(e) => {
            tracing::warn!(guild_id = %guild_id, channel_id = %channel_id, error = %e, "cannot look up a channel");
            None
        }
    }
}

/// Where a message was posted (design D6). Direct messages are
/// [`PlacementV1::Main`] without a lookup.
pub async fn placement(
    lookup: &dyn ChannelLookup,
    guild_id: Option<&str>,
    channel_id: &str,
    bot_user_id: &str,
) -> PlacementV1 {
    let Some(guild) = guild_id else {
        return PlacementV1::Main;
    };
    match lookup_channel(lookup, guild, channel_id).await {
        Some(ChannelInfo {
            is_thread: true,
            parent_id: Some(parent_id),
            owner_id,
        }) => PlacementV1::Thread {
            parent_id,
            created_by_bot: owner_id.as_deref() == Some(bot_user_id),
        },
        Some(_) => PlacementV1::Main,
        None => PlacementV1::Unknown,
    }
}

/// The parent channel when `channel_id` is a thread of `guild_id`; `None`
/// for a regular channel, a direct message or when it cannot be told.
pub async fn thread_parent(
    lookup: &dyn ChannelLookup,
    guild_id: Option<&str>,
    channel_id: &str,
) -> Option<String> {
    let info = lookup_channel(lookup, guild_id?, channel_id).await?;
    if info.is_thread { info.parent_id } else { None }
}

/// The fields of a MESSAGE_CREATE the ingress keeps.
pub struct RawMessage {
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub message_id: String,
    pub author_id: String,
    /// Server nickname, else global display name, else user name.
    pub author_display_name: String,
    pub author_is_bot: bool,
    /// Never log it.
    pub content: String,
    pub mentioned_users: Vec<String>,
    pub mentioned_roles: Vec<String>,
    pub attachments: Vec<AttachmentV1>,
}

/// Normalizes a message received by the bot `bot_user_id` (whose managed
/// roles in the guild are `bot_role_ids`); `None` for the bot's own
/// messages, which are not saved.
pub async fn normalize_message(
    raw: RawMessage,
    bot_user_id: &str,
    bot_role_ids: &[String],
    lookup: &dyn ChannelLookup,
) -> Option<DiscordMessageV1> {
    if raw.author_id == bot_user_id {
        return None;
    }
    let placement = placement(
        lookup,
        raw.guild_id.as_deref(),
        &raw.channel_id,
        bot_user_id,
    )
    .await;
    Some(DiscordMessageV1 {
        mentions_bot: mentions_bot(
            raw.mentioned_users.iter().map(String::as_str),
            raw.mentioned_roles.iter().map(String::as_str),
            bot_user_id,
            bot_role_ids,
        ),
        text: clean_text(&raw.content, bot_user_id, bot_role_ids),
        guild_id: raw.guild_id,
        channel_id: raw.channel_id,
        message_id: raw.message_id,
        author_id: raw.author_id,
        author_display_name: raw.author_display_name,
        author_is_bot: raw.author_is_bot,
        bot_user_id: bot_user_id.to_owned(),
        attachments: raw.attachments,
        placement,
    })
}

/// Saves a normalized message received on `connection`; `true` on success.
pub async fn save_message(
    sink: &dyn InboundSink,
    msg: &DiscordMessageV1,
    connection: &str,
) -> bool {
    match sink.save(msg.to_inbound(connection)).await {
        Ok(new) => {
            tracing::debug!(
                connection = %connection,
                message_id = %msg.message_id,
                new,
                "saved a Discord message"
            );
            true
        }
        Err(e) => {
            tracing::error!(
                connection = %connection,
                message_id = %msg.message_id,
                error = %e,
                "cannot save a Discord message"
            );
            false
        }
    }
}

/// One option of a slash command invocation, as far as the payload cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOption {
    pub name: String,
    pub value: CommandOptionValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOptionValue {
    /// A leaf value rendered as a string (ids as decimal snowflakes).
    Value(String),
    /// A subcommand or subcommand group and its own options.
    Sub(Vec<CommandOption>),
}

/// The payload data of a slash command: the full command path (`agent
/// bind`, `schedule list`, `new`) and the leaf options.
pub fn command_data(name: &str, options: &[CommandOption]) -> InteractionDataV1 {
    let mut path = name.to_owned();
    let mut values = BTreeMap::new();
    let mut level = options;
    loop {
        let mut next = None;
        for option in level {
            match &option.value {
                CommandOptionValue::Value(v) => {
                    values.insert(option.name.clone(), v.clone());
                }
                CommandOptionValue::Sub(children) => {
                    if next.is_none() {
                        path.push(' ');
                        path.push_str(&option.name);
                        next = Some(children.as_slice());
                    }
                }
            }
        }
        match next {
            Some(children) => level = children,
            None => break,
        }
    }
    InteractionDataV1::Command {
        name: path,
        options: values,
    }
}

/// How an interaction is acknowledged after it was saved (design D7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckKind {
    /// Slash command: `DEFERRED_CHANNEL_MESSAGE_WITH_SOURCE`, ephemeral.
    DeferredEphemeralMessage,
    /// Button press: `DEFERRED_UPDATE_MESSAGE` (the card stays as is).
    DeferredUpdate,
}

/// The acknowledgement for an interaction, only once it is saved: an
/// unsaved interaction is not acknowledged, so Discord shows it failed.
pub fn ack_kind(data: &InteractionDataV1, saved: bool) -> Option<AckKind> {
    if !saved {
        return None;
    }
    Some(match data {
        InteractionDataV1::Command { .. } => AckKind::DeferredEphemeralMessage,
        InteractionDataV1::Component { .. } => AckKind::DeferredUpdate,
    })
}

/// Sends the initial interaction response.
#[async_trait]
pub trait InteractionResponder: Send + Sync {
    async fn ack(&self, kind: AckKind) -> Result<(), String>;
}

/// What became of an interaction at the ingress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionOutcome {
    /// Saved and acknowledged.
    Acked(AckKind),
    /// Saving failed: not acknowledged.
    NotSaved,
    /// Saved, but the acknowledgement failed (logged); the worker still
    /// handles it, its answer through the webhook may fail.
    AckFailed(AckKind),
}

/// Saves `ix` received on `connection`, then acknowledges it.
pub async fn save_and_ack(
    sink: &dyn InboundSink,
    responder: &dyn InteractionResponder,
    ix: &DiscordInteractionV1,
    connection: &str,
) -> InteractionOutcome {
    let saved = match sink.save(ix.to_inbound(connection)).await {
        Ok(_) => true,
        Err(e) => {
            tracing::error!(
                connection = %connection,
                interaction_id = %ix.interaction_id,
                error = %e,
                "cannot save a Discord interaction; not acknowledging it"
            );
            false
        }
    };
    let Some(kind) = ack_kind(&ix.data, saved) else {
        return InteractionOutcome::NotSaved;
    };
    match responder.ack(kind).await {
        Ok(()) => InteractionOutcome::Acked(kind),
        Err(e) => {
            tracing::warn!(
                connection = %connection,
                interaction_id = %ix.interaction_id,
                error = %e,
                "cannot acknowledge a Discord interaction"
            );
            InteractionOutcome::AckFailed(kind)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use agents_store::InboundSource;

    use super::*;
    use crate::inbound::KIND_MESSAGE;

    const BOT: &str = "900";
    const GUILD: &str = "100";

    /// Fake cache plus fake REST.
    #[derive(Default)]
    struct FakeLookup {
        cache: HashMap<String, ChannelInfo>,
        rest: HashMap<String, ChannelInfo>,
        rest_fails: bool,
        fetches: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ChannelLookup for FakeLookup {
        fn cached(&self, guild_id: &str, channel_id: &str) -> Option<ChannelInfo> {
            assert_eq!(guild_id, GUILD);
            self.cache.get(channel_id).cloned()
        }
        async fn fetch(&self, channel_id: &str) -> Result<Option<ChannelInfo>, ChannelError> {
            self.fetches.lock().unwrap().push(channel_id.to_owned());
            if self.rest_fails {
                return Err(ChannelError::Other("http 500".into()));
            }
            Ok(self.rest.get(channel_id).cloned())
        }
    }

    fn main_channel() -> ChannelInfo {
        ChannelInfo {
            is_thread: false,
            parent_id: None,
            owner_id: None,
        }
    }

    fn thread(parent: &str, owner: &str) -> ChannelInfo {
        ChannelInfo {
            is_thread: true,
            parent_id: Some(parent.into()),
            owner_id: Some(owner.into()),
        }
    }

    fn raw(guild: Option<&str>, channel: &str, content: &str) -> RawMessage {
        RawMessage {
            guild_id: guild.map(str::to_owned),
            channel_id: channel.into(),
            message_id: "5000".into(),
            author_id: "42".into(),
            author_display_name: "Alice".into(),
            author_is_bot: false,
            content: content.into(),
            mentioned_users: Vec::new(),
            mentioned_roles: Vec::new(),
            attachments: Vec::new(),
        }
    }

    #[tokio::test]
    async fn main_channel_mention_from_the_cache() {
        let lookup = FakeLookup {
            cache: HashMap::from([("1".to_owned(), main_channel())]),
            ..Default::default()
        };
        let mut m = raw(Some(GUILD), "1", "<@900> hello");
        m.mentioned_users = vec![BOT.into()];
        let msg = normalize_message(m, BOT, &[], &lookup).await.unwrap();
        assert_eq!(msg.placement, PlacementV1::Main);
        assert!(msg.mentions_bot);
        assert_eq!(msg.text, "hello");
        assert_eq!(msg.bot_user_id, BOT);
        assert_eq!(msg.author_display_name, "Alice");
        assert!(lookup.fetches.lock().unwrap().is_empty(), "no REST call");
    }

    #[tokio::test]
    async fn thread_created_by_the_bot_and_by_someone_else() {
        let lookup = FakeLookup {
            cache: HashMap::from([
                ("t-bot".to_owned(), thread("1", BOT)),
                ("t-user".to_owned(), thread("2", "42")),
            ]),
            ..Default::default()
        };
        let msg = normalize_message(raw(Some(GUILD), "t-bot", "more"), BOT, &[], &lookup)
            .await
            .unwrap();
        assert_eq!(
            msg.placement,
            PlacementV1::Thread {
                parent_id: "1".into(),
                created_by_bot: true
            }
        );
        assert!(!msg.mentions_bot);
        let msg = normalize_message(raw(Some(GUILD), "t-user", "x"), BOT, &[], &lookup)
            .await
            .unwrap();
        assert_eq!(
            msg.placement,
            PlacementV1::Thread {
                parent_id: "2".into(),
                created_by_bot: false
            }
        );
    }

    #[tokio::test]
    async fn direct_message_needs_no_lookup() {
        let lookup = FakeLookup::default();
        let msg = normalize_message(raw(None, "dm", "hi"), BOT, &[], &lookup)
            .await
            .unwrap();
        assert_eq!(msg.placement, PlacementV1::Main);
        assert_eq!(msg.guild_id, None);
        assert!(lookup.fetches.lock().unwrap().is_empty());
        assert_eq!(msg.to_inbound("shared").chat_key, "discord:dm:dm");
    }

    #[tokio::test]
    async fn managed_role_mention_counts_and_is_removed() {
        let lookup = FakeLookup {
            cache: HashMap::from([("1".to_owned(), main_channel())]),
            ..Default::default()
        };
        let roles = vec!["77".to_owned()];
        let mut m = raw(Some(GUILD), "1", "<@&77> status?");
        m.mentioned_roles = vec!["77".into()];
        let msg = normalize_message(m, BOT, &roles, &lookup).await.unwrap();
        assert!(msg.mentions_bot);
        assert_eq!(msg.text, "status?");

        // Another role does not address the bot.
        let mut m = raw(Some(GUILD), "1", "<@&78> status?");
        m.mentioned_roles = vec!["78".into()];
        let msg = normalize_message(m, BOT, &roles, &lookup).await.unwrap();
        assert!(!msg.mentions_bot);
    }

    #[tokio::test]
    async fn cache_miss_falls_back_to_rest() {
        let lookup = FakeLookup {
            rest: HashMap::from([("t".to_owned(), thread("1", BOT))]),
            ..Default::default()
        };
        let msg = normalize_message(raw(Some(GUILD), "t", "x"), BOT, &[], &lookup)
            .await
            .unwrap();
        assert_eq!(
            msg.placement,
            PlacementV1::Thread {
                parent_id: "1".into(),
                created_by_bot: true
            }
        );
        assert_eq!(*lookup.fetches.lock().unwrap(), ["t"]);
    }

    #[tokio::test]
    async fn unknown_when_cache_and_rest_cannot_tell() {
        let failing = FakeLookup {
            rest_fails: true,
            ..Default::default()
        };
        let msg = normalize_message(raw(Some(GUILD), "c", "x"), BOT, &[], &failing)
            .await
            .unwrap();
        assert_eq!(msg.placement, PlacementV1::Unknown);
        // REST says it is not a guild channel.
        let missing = FakeLookup::default();
        let msg = normalize_message(raw(Some(GUILD), "c", "x"), BOT, &[], &missing)
            .await
            .unwrap();
        assert_eq!(msg.placement, PlacementV1::Unknown);
    }

    #[tokio::test]
    async fn own_messages_are_skipped_other_bots_are_kept() {
        let lookup = FakeLookup::default();
        let mut own = raw(None, "dm", "reply");
        own.author_id = BOT.into();
        own.author_is_bot = true;
        assert!(normalize_message(own, BOT, &[], &lookup).await.is_none());

        let mut other = raw(None, "dm", "beep");
        other.author_id = "901".into();
        other.author_is_bot = true;
        let msg = normalize_message(other, BOT, &[], &lookup).await.unwrap();
        assert!(msg.author_is_bot);
    }

    #[tokio::test]
    async fn thread_parent_of_interactions() {
        let lookup = FakeLookup {
            cache: HashMap::from([
                ("t".to_owned(), thread("1", "42")),
                ("1".to_owned(), main_channel()),
            ]),
            ..Default::default()
        };
        assert_eq!(
            thread_parent(&lookup, Some(GUILD), "t").await.as_deref(),
            Some("1")
        );
        assert_eq!(thread_parent(&lookup, Some(GUILD), "1").await, None);
        assert_eq!(thread_parent(&lookup, None, "dm").await, None);
    }

    fn leaf(name: &str, value: &str) -> CommandOption {
        CommandOption {
            name: name.into(),
            value: CommandOptionValue::Value(value.into()),
        }
    }

    fn sub(name: &str, options: Vec<CommandOption>) -> CommandOption {
        CommandOption {
            name: name.into(),
            value: CommandOptionValue::Sub(options),
        }
    }

    #[test]
    fn command_paths_and_leaf_options() {
        assert_eq!(
            command_data("new", &[]),
            InteractionDataV1::Command {
                name: "new".into(),
                options: BTreeMap::new()
            }
        );
        assert_eq!(
            command_data("agent", &[sub("bind", vec![leaf("agent", "helper")])]),
            InteractionDataV1::Command {
                name: "agent bind".into(),
                options: BTreeMap::from([("agent".to_owned(), "helper".to_owned())])
            }
        );
        assert_eq!(
            command_data("schedule", &[sub("list", vec![])]),
            InteractionDataV1::Command {
                name: "schedule list".into(),
                options: BTreeMap::new()
            }
        );
        // A subcommand group: the whole path.
        assert_eq!(
            command_data(
                "a",
                &[sub(
                    "b",
                    vec![sub("c", vec![leaf("x", "1"), leaf("y", "2")])]
                )]
            ),
            InteractionDataV1::Command {
                name: "a b c".into(),
                options: BTreeMap::from([
                    ("x".to_owned(), "1".to_owned()),
                    ("y".to_owned(), "2".to_owned())
                ])
            }
        );
    }

    #[test]
    fn ack_only_after_saving_and_of_the_right_kind() {
        let command = command_data("schedule", &[sub("list", vec![])]);
        let component = InteractionDataV1::Component {
            message_id: "1".into(),
            custom_id: "c".into(),
        };
        assert_eq!(
            ack_kind(&command, true),
            Some(AckKind::DeferredEphemeralMessage)
        );
        assert_eq!(ack_kind(&component, true), Some(AckKind::DeferredUpdate));
        assert_eq!(ack_kind(&command, false), None);
        assert_eq!(ack_kind(&component, false), None);
    }

    /// Records saves; fails them when `fail` is set.
    #[derive(Default)]
    struct FakeSink {
        fail: bool,
        saved: Mutex<Vec<NewInboundEvent>>,
    }

    #[async_trait]
    impl InboundSink for FakeSink {
        async fn save(&self, event: NewInboundEvent) -> Result<bool, String> {
            if self.fail {
                return Err("database is locked".into());
            }
            self.saved.lock().unwrap().push(event);
            Ok(true)
        }
    }

    #[derive(Default)]
    struct FakeResponder {
        fail: bool,
        acks: Mutex<Vec<AckKind>>,
    }

    #[async_trait]
    impl InteractionResponder for FakeResponder {
        async fn ack(&self, kind: AckKind) -> Result<(), String> {
            self.acks.lock().unwrap().push(kind);
            if self.fail {
                return Err("unknown interaction".into());
            }
            Ok(())
        }
    }

    fn interaction(data: InteractionDataV1) -> DiscordInteractionV1 {
        DiscordInteractionV1 {
            interaction_id: "1300000000000000000".into(),
            token: "tok".into(),
            application_id: "8".into(),
            guild_id: Some(GUILD.into()),
            channel_id: "1".into(),
            thread_parent_id: None,
            user_id: "42".into(),
            user_display_name: "Alice".into(),
            role_ids: vec!["7".into()],
            data,
        }
    }

    #[tokio::test]
    async fn saved_interactions_are_acked_with_their_kind() {
        let sink = FakeSink::default();
        let responder = FakeResponder::default();
        let ix = interaction(command_data("schedule", &[sub("list", vec![])]));
        assert_eq!(
            save_and_ack(&sink, &responder, &ix, "own:t").await,
            InteractionOutcome::Acked(AckKind::DeferredEphemeralMessage)
        );
        let button = interaction(InteractionDataV1::Component {
            message_id: "2".into(),
            custom_id: "c".into(),
        });
        assert_eq!(
            save_and_ack(&sink, &responder, &button, "own:t").await,
            InteractionOutcome::Acked(AckKind::DeferredUpdate)
        );
        assert_eq!(
            *responder.acks.lock().unwrap(),
            [AckKind::DeferredEphemeralMessage, AckKind::DeferredUpdate]
        );
        let saved = sink.saved.lock().unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].kind, "command");
        assert_eq!(saved[1].kind, "component");
        assert_eq!(saved[0].connection, "own:t");
    }

    #[tokio::test]
    async fn unsaved_interactions_are_not_acked() {
        let sink = FakeSink {
            fail: true,
            ..Default::default()
        };
        let responder = FakeResponder::default();
        let ix = interaction(command_data("new", &[]));
        assert_eq!(
            save_and_ack(&sink, &responder, &ix, "shared").await,
            InteractionOutcome::NotSaved
        );
        assert!(responder.acks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_ack_is_reported() {
        let sink = FakeSink::default();
        let responder = FakeResponder {
            fail: true,
            ..Default::default()
        };
        let ix = interaction(command_data("new", &[]));
        assert_eq!(
            save_and_ack(&sink, &responder, &ix, "shared").await,
            InteractionOutcome::AckFailed(AckKind::DeferredEphemeralMessage)
        );
        assert_eq!(sink.saved.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn queue_saves_dedups_and_wakes() {
        let store = Store::open_in_memory().await.unwrap();
        let wake = Arc::new(Notify::new());
        let queue = InboundQueue::new(store.clone(), Some(wake.clone()));
        let lookup = FakeLookup::default();
        let msg = normalize_message(raw(None, "dm", "hi"), BOT, &[], &lookup)
            .await
            .unwrap();
        assert!(save_message(&queue, &msg, "shared").await);
        // The permit is stored for the consumer.
        tokio::time::timeout(std::time::Duration::from_secs(1), wake.notified())
            .await
            .expect("woken");
        // A redelivery is a success, but not a new row.
        assert_eq!(queue.save(msg.to_inbound("shared")).await, Ok(false));

        let claimed = store
            .inbound_events()
            .claim_next("w", chrono::Duration::seconds(60), Utc::now())
            .await
            .unwrap()
            .expect("one pending event");
        assert_eq!(claimed.source, InboundSource::Discord);
        assert_eq!(claimed.kind, KIND_MESSAGE);
        let payload: DiscordMessageV1 = serde_json::from_str(&claimed.payload).unwrap();
        assert_eq!(payload, msg);
    }
}
