//! inbound-ingress-split 4.1-4.4, blind acceptance (public API only):
//! message normalization into `DiscordMessageV1`, queue rows, deferred
//! interaction acknowledgement, and `discord_connections` rows written by
//! the supervisor.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_discord::api::ChannelPlacement;
use agents_channel_discord::inbound::{
    AttachmentV1, DISCORD_PAYLOAD_V, DiscordInteractionV1, DiscordMessageV1, InteractionDataV1,
    KIND_COMMAND, KIND_COMPONENT, KIND_MESSAGE, PlacementV1, chat_key, snowflake_ms,
};
use agents_channel_discord::ingress::{
    AckKind, ChannelInfo, ChannelLookup, CommandOption, CommandOptionValue, InteractionOutcome,
    InteractionResponder, RawMessage, ack_kind, command_data, normalize_message, placement,
    save_and_ack, save_message, thread_parent,
};
use agents_channel_discord::{
    BackendError, BotConnection, BotConnector, BotRecord, BotRegistry, BotSession, BotSupervisor,
    CONNECTION_HEARTBEAT, ConnectionReport, ConnectionStates, DiscordApi, EventSink, GatewayEvent,
    InboundQueue, InboundSink, SharedSession, StoreConnectionStates, SupervisorEvent,
    SupervisorOptions,
};
use agents_core::channel::ChannelError;
use agents_core::{TenantId, TenantStatus};
use agents_store::{
    BotStatus, ConnectionGuild, ConnectionStatus, InboundSource, NewInboundEvent, SecretString,
    Store, own_connection,
};
use async_trait::async_trait;
use tokio::sync::Notify;

const BOT: &str = "900000000000000001";
const BOT_ROLE: &str = "700000000000000001";
const OTHER_ROLE: &str = "700000000000000002";
const GUILD: &str = "100000000000000001";
const CHANNEL: &str = "200000000000000001";
const THREAD: &str = "200000000000000002";
/// A real-looking snowflake: 175928847299117063 is Discord's doc example
/// (2016-04-30 11:18:25.796 UTC).
const MSG_ID: &str = "175928847299117063";
const MSG_MS: i64 = 1_462_015_105_796;

// ----- fakes ---------------------------------------------------------------

#[derive(Default)]
struct Lookup {
    cache: HashMap<String, ChannelInfo>,
    rest: HashMap<String, ChannelInfo>,
    rest_fails: bool,
    fetches: AtomicUsize,
}

#[async_trait]
impl ChannelLookup for Lookup {
    fn cached(&self, _guild_id: &str, channel_id: &str) -> Option<ChannelInfo> {
        self.cache.get(channel_id).cloned()
    }
    async fn fetch(&self, channel_id: &str) -> Result<Option<ChannelInfo>, ChannelError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        if self.rest_fails {
            return Err(ChannelError::Other("unreachable".into()));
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

fn thread(owner: &str) -> ChannelInfo {
    ChannelInfo {
        is_thread: true,
        parent_id: Some(CHANNEL.into()),
        owner_id: Some(owner.into()),
    }
}

fn cached(entries: &[(&str, ChannelInfo)]) -> Lookup {
    Lookup {
        cache: entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
        ..Lookup::default()
    }
}

fn raw(content: &str) -> RawMessage {
    RawMessage {
        guild_id: Some(GUILD.into()),
        channel_id: CHANNEL.into(),
        message_id: MSG_ID.into(),
        author_id: "300000000000000001".into(),
        author_display_name: "Alice".into(),
        author_is_bot: false,
        content: content.into(),
        mentioned_users: Vec::new(),
        mentioned_roles: Vec::new(),
        attachments: Vec::new(),
    }
}

fn roles() -> Vec<String> {
    vec![BOT_ROLE.to_owned()]
}

#[derive(Default)]
struct Sink {
    fail: bool,
    saved: Mutex<Vec<NewInboundEvent>>,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl InboundSink for Sink {
    async fn save(&self, event: NewInboundEvent) -> Result<bool, String> {
        self.log.lock().unwrap().push("save".into());
        if self.fail {
            return Err("db down".into());
        }
        let mut saved = self.saved.lock().unwrap();
        let new = !saved.iter().any(|e| e.id == event.id);
        if new {
            saved.push(event);
        }
        Ok(new)
    }
}

#[derive(Default)]
struct Responder {
    fail: bool,
    acks: Mutex<Vec<AckKind>>,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl InteractionResponder for Responder {
    async fn ack(&self, kind: AckKind) -> Result<(), String> {
        self.log.lock().unwrap().push("ack".into());
        self.acks.lock().unwrap().push(kind);
        if self.fail {
            Err("http 500".into())
        } else {
            Ok(())
        }
    }
}

// ----- 4.1 message normalization ------------------------------------------------

#[tokio::test]
async fn mention_by_user_id_is_a_mention_and_is_stripped_from_text() {
    let lookup = cached(&[(CHANNEL, main_channel())]);
    let mut m = raw(&format!("<@{BOT}> hello there"));
    m.mentioned_users = vec![BOT.into()];
    let msg = normalize_message(m, BOT, &roles(), &lookup)
        .await
        .expect("saved");
    assert!(msg.mentions_bot);
    assert_eq!(msg.text.trim(), "hello there");
    assert!(!msg.text.contains(BOT));
    assert_eq!(msg.bot_user_id, BOT);
    assert_eq!(msg.guild_id.as_deref(), Some(GUILD));
    assert_eq!(msg.channel_id, CHANNEL);
    assert_eq!(msg.message_id, MSG_ID);
    assert_eq!(msg.author_display_name, "Alice");
    assert!(!msg.author_is_bot);
    assert_eq!(msg.placement, PlacementV1::Main);
}

#[tokio::test]
async fn nickname_style_mention_is_stripped_too() {
    let lookup = cached(&[(CHANNEL, main_channel())]);
    let mut m = raw(&format!("<@!{BOT}> hi"));
    m.mentioned_users = vec![BOT.into()];
    let msg = normalize_message(m, BOT, &roles(), &lookup).await.unwrap();
    assert!(msg.mentions_bot);
    assert_eq!(msg.text.trim(), "hi");
}

#[tokio::test]
async fn mention_of_the_managed_role_is_a_mention() {
    let lookup = cached(&[(CHANNEL, main_channel())]);
    let mut m = raw(&format!("<@&{BOT_ROLE}> what is up"));
    m.mentioned_roles = vec![BOT_ROLE.into()];
    let msg = normalize_message(m, BOT, &roles(), &lookup).await.unwrap();
    assert!(msg.mentions_bot);
    assert!(msg.text.contains("what is up"));
}

#[tokio::test]
async fn other_role_or_user_is_not_a_mention_but_still_saved() {
    let lookup = cached(&[(CHANNEL, main_channel())]);
    let mut m = raw(&format!("<@&{OTHER_ROLE}> <@300000000000000009> ping"));
    m.mentioned_roles = vec![OTHER_ROLE.into()];
    m.mentioned_users = vec!["300000000000000009".into()];
    let msg = normalize_message(m, BOT, &roles(), &lookup)
        .await
        .expect("non-mention messages are still normalized (no business filter)");
    assert!(!msg.mentions_bot);
}

#[tokio::test]
async fn plain_message_without_mention_is_kept() {
    let lookup = cached(&[(CHANNEL, main_channel())]);
    let msg = normalize_message(raw("just chatting"), BOT, &roles(), &lookup)
        .await
        .unwrap();
    assert!(!msg.mentions_bot);
    assert_eq!(msg.text, "just chatting");
}

#[tokio::test]
async fn own_messages_are_skipped_other_bots_are_kept() {
    let lookup = cached(&[(CHANNEL, main_channel())]);
    let mut own = raw("my own reply");
    own.author_id = BOT.into();
    own.author_is_bot = true;
    assert!(
        normalize_message(own, BOT, &roles(), &lookup)
            .await
            .is_none()
    );

    let mut other = raw("another bot");
    other.author_id = "900000000000000099".into();
    other.author_is_bot = true;
    let msg = normalize_message(other, BOT, &roles(), &lookup)
        .await
        .expect("other bots' messages are saved");
    assert!(msg.author_is_bot);
}

#[tokio::test]
async fn attachments_are_kept_as_url_name_and_size() {
    let lookup = cached(&[(CHANNEL, main_channel())]);
    let mut m = raw("see file");
    m.attachments = vec![AttachmentV1 {
        filename: "a.png".into(),
        url: "https://cdn.discordapp.com/x/a.png".into(),
        size: 1234,
    }];
    let msg = normalize_message(m.clone_like(), BOT, &roles(), &lookup)
        .await
        .unwrap();
    assert_eq!(msg.attachments.len(), 1);
    assert_eq!(msg.attachments[0].filename, "a.png");
    assert_eq!(msg.attachments[0].size, 1234);
}

/// `RawMessage` is not required to be `Clone`; rebuild it.
trait CloneLike {
    fn clone_like(&self) -> RawMessage;
}
impl CloneLike for RawMessage {
    fn clone_like(&self) -> RawMessage {
        RawMessage {
            guild_id: self.guild_id.clone(),
            channel_id: self.channel_id.clone(),
            message_id: self.message_id.clone(),
            author_id: self.author_id.clone(),
            author_display_name: self.author_display_name.clone(),
            author_is_bot: self.author_is_bot,
            content: self.content.clone(),
            mentioned_users: self.mentioned_users.clone(),
            mentioned_roles: self.mentioned_roles.clone(),
            attachments: self.attachments.clone(),
        }
    }
}

#[tokio::test]
async fn dm_has_no_guild_main_placement_without_lookup_and_dm_chat_key() {
    let lookup = Lookup {
        rest_fails: true,
        ..Lookup::default()
    };
    let mut m = raw("hello in dm");
    m.guild_id = None;
    m.channel_id = "400000000000000001".into();
    let msg = normalize_message(m, BOT, &roles(), &lookup).await.unwrap();
    assert_eq!(msg.guild_id, None);
    assert_eq!(msg.placement, PlacementV1::Main);
    assert_eq!(
        lookup.fetches.load(Ordering::SeqCst),
        0,
        "no lookup for DMs"
    );
    let row = msg.to_inbound("shared");
    assert_eq!(row.chat_key, "discord:dm:400000000000000001");
    assert_eq!(chat_key(None, "400000000000000001"), row.chat_key);
}

#[tokio::test]
async fn thread_created_by_the_bot_from_the_cache() {
    let lookup = cached(&[(THREAD, thread(BOT))]);
    let mut m = raw("follow-up");
    m.channel_id = THREAD.into();
    let msg = normalize_message(m, BOT, &roles(), &lookup).await.unwrap();
    assert_eq!(
        msg.placement,
        PlacementV1::Thread {
            parent_id: CHANNEL.into(),
            created_by_bot: true,
        }
    );
    assert_eq!(
        lookup.fetches.load(Ordering::SeqCst),
        0,
        "cache hit, no REST"
    );
    // Ordering unit is the thread itself.
    assert_eq!(
        msg.to_inbound("shared").chat_key,
        format!("discord:ch:{THREAD}")
    );
}

#[tokio::test]
async fn thread_created_by_someone_else() {
    let lookup = cached(&[(THREAD, thread("300000000000000001"))]);
    let p = placement(&lookup, Some(GUILD), THREAD, BOT).await;
    assert_eq!(
        p,
        PlacementV1::Thread {
            parent_id: CHANNEL.into(),
            created_by_bot: false,
        }
    );
}

#[tokio::test]
async fn cache_miss_falls_back_to_rest() {
    let mut lookup = Lookup::default();
    lookup.rest.insert(THREAD.into(), thread(BOT));
    let p = placement(&lookup, Some(GUILD), THREAD, BOT).await;
    assert_eq!(
        p,
        PlacementV1::Thread {
            parent_id: CHANNEL.into(),
            created_by_bot: true,
        }
    );
    assert_eq!(lookup.fetches.load(Ordering::SeqCst), 1);

    let mut lookup = Lookup::default();
    lookup.rest.insert(CHANNEL.into(), main_channel());
    assert_eq!(
        placement(&lookup, Some(GUILD), CHANNEL, BOT).await,
        PlacementV1::Main
    );
}

#[tokio::test]
async fn unknown_placement_when_cache_and_rest_fail() {
    let lookup = Lookup {
        rest_fails: true,
        ..Lookup::default()
    };
    let msg = normalize_message(raw("x"), BOT, &roles(), &lookup)
        .await
        .expect("still saved");
    assert_eq!(msg.placement, PlacementV1::Unknown);
}

#[tokio::test]
async fn thread_parent_for_interactions() {
    let lookup = cached(&[(THREAD, thread(BOT)), (CHANNEL, main_channel())]);
    assert_eq!(
        thread_parent(&lookup, Some(GUILD), THREAD).await.as_deref(),
        Some(CHANNEL)
    );
    assert_eq!(thread_parent(&lookup, Some(GUILD), CHANNEL).await, None);
    assert_eq!(thread_parent(&lookup, None, THREAD).await, None);
    let failing = Lookup {
        rest_fails: true,
        ..Lookup::default()
    };
    assert_eq!(thread_parent(&failing, Some(GUILD), THREAD).await, None);
}

// ----- queue rows -------------------------------------------------------------

fn sample_message() -> DiscordMessageV1 {
    DiscordMessageV1 {
        guild_id: Some(GUILD.into()),
        channel_id: CHANNEL.into(),
        message_id: MSG_ID.into(),
        author_id: "300000000000000001".into(),
        author_display_name: "Alice".into(),
        author_is_bot: false,
        bot_user_id: BOT.into(),
        mentions_bot: true,
        text: "secret text".into(),
        attachments: vec![AttachmentV1 {
            filename: "f.txt".into(),
            url: "https://cdn/f.txt".into(),
            size: 3,
        }],
        placement: PlacementV1::Thread {
            parent_id: CHANNEL.into(),
            created_by_bot: true,
        },
    }
}

#[test]
fn message_row_ids_kind_chat_key_and_time() {
    let msg = sample_message();
    let row = msg.to_inbound("own:t1");
    assert_eq!(row.id, format!("discord:msg:{MSG_ID}"));
    assert_eq!(row.source, InboundSource::Discord);
    assert_eq!(row.kind, KIND_MESSAGE);
    assert_eq!(row.connection, "own:t1");
    assert_eq!(row.chat_key, format!("discord:ch:{CHANNEL}"));
    assert_eq!(row.event_ts_ms, MSG_MS);
    assert_eq!(snowflake_ms(MSG_ID), MSG_MS);
    assert_eq!(snowflake_ms("not-a-snowflake"), 0);
    assert_eq!(row.payload_v, DISCORD_PAYLOAD_V);
    let back: DiscordMessageV1 = serde_json::from_str(&row.payload).unwrap();
    assert_eq!(back, msg);
}

#[test]
fn payload_round_trip_for_every_placement_and_debug_redacts() {
    for p in [
        PlacementV1::Main,
        PlacementV1::Unknown,
        PlacementV1::Thread {
            parent_id: "1".into(),
            created_by_bot: false,
        },
    ] {
        let mut m = sample_message();
        m.placement = p;
        m.guild_id = None;
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<DiscordMessageV1>(&json).unwrap(), m);
    }
    let dbg = format!("{:?}", sample_message());
    assert!(!dbg.contains("secret text"));

    let ix = interaction(command_data("new", &[]));
    let json = serde_json::to_string(&ix).unwrap();
    assert_eq!(
        serde_json::from_str::<DiscordInteractionV1>(&json).unwrap(),
        ix
    );
    assert!(!format!("{ix:?}").contains("tok-secret"));
}

fn interaction(data: InteractionDataV1) -> DiscordInteractionV1 {
    DiscordInteractionV1 {
        interaction_id: MSG_ID.into(),
        token: "tok-secret".into(),
        application_id: "app".into(),
        guild_id: Some(GUILD.into()),
        channel_id: THREAD.into(),
        thread_parent_id: Some(CHANNEL.into()),
        user_id: "300000000000000001".into(),
        user_display_name: "Alice".into(),
        role_ids: vec![OTHER_ROLE.into()],
        data,
    }
}

fn button() -> InteractionDataV1 {
    InteractionDataV1::Component {
        message_id: "500000000000000001".into(),
        custom_id: "proposal:approve:1".into(),
    }
}

#[test]
fn interaction_row_ids_and_kinds() {
    let cmd = interaction(command_data("new", &[])).to_inbound("shared");
    assert_eq!(cmd.id, format!("discord:ix:{MSG_ID}"));
    assert_eq!(cmd.kind, KIND_COMMAND);
    assert_eq!(cmd.chat_key, format!("discord:ch:{THREAD}"));
    assert_eq!(cmd.event_ts_ms, MSG_MS);
    let btn = interaction(button()).to_inbound("shared");
    assert_eq!(btn.kind, KIND_COMPONENT);
    let mut dm = interaction(button());
    dm.guild_id = None;
    dm.channel_id = "4".into();
    assert_eq!(dm.to_inbound("shared").chat_key, "discord:dm:4");
}

#[test]
fn command_data_flattens_subcommands_into_the_name() {
    let opts = vec![CommandOption {
        name: "bind".into(),
        value: CommandOptionValue::Sub(vec![CommandOption {
            name: "agent".into(),
            value: CommandOptionValue::Value("helper".into()),
        }]),
    }];
    assert_eq!(
        command_data("agent", &opts),
        InteractionDataV1::Command {
            name: "agent bind".into(),
            options: BTreeMap::from([("agent".to_owned(), "helper".to_owned())]),
        }
    );
    let list = vec![CommandOption {
        name: "list".into(),
        value: CommandOptionValue::Sub(Vec::new()),
    }];
    assert_eq!(
        command_data("schedule", &list),
        InteractionDataV1::Command {
            name: "schedule list".into(),
            options: BTreeMap::new(),
        }
    );
    assert_eq!(
        command_data("new", &[]),
        InteractionDataV1::Command {
            name: "new".into(),
            options: BTreeMap::new(),
        }
    );
}

#[tokio::test]
async fn save_message_reports_success_and_failure() {
    let sink = Sink::default();
    let msg = sample_message();
    assert!(save_message(&sink, &msg, "shared").await);
    // Gateway redelivery: a duplicate is still a success, saved once.
    assert!(save_message(&sink, &msg, "shared").await);
    assert_eq!(sink.saved.lock().unwrap().len(), 1);
    let failing = Sink {
        fail: true,
        ..Sink::default()
    };
    assert!(!save_message(&failing, &msg, "shared").await);
}

#[tokio::test]
async fn inbound_queue_saves_once_and_wakes_the_consumer() {
    let store = Store::open_in_memory().await.unwrap();
    let wake = Arc::new(Notify::new());
    let queue = InboundQueue::new(store.clone(), Some(wake.clone()));
    let msg = sample_message();
    let waiter = {
        let wake = wake.clone();
        tokio::spawn(async move { wake.notified().await })
    };
    tokio::task::yield_now().await;
    assert_eq!(queue.save(msg.to_inbound("shared")).await, Ok(true));
    tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("consumer woken")
        .unwrap();
    assert_eq!(queue.save(msg.to_inbound("shared")).await, Ok(false));

    let claimed = store
        .inbound_events()
        .claim_next("w1", chrono::Duration::seconds(60), chrono::Utc::now())
        .await
        .unwrap()
        .expect("claimable");
    assert_eq!(claimed.id, format!("discord:msg:{MSG_ID}"));
    assert_eq!(claimed.kind, KIND_MESSAGE);
    assert_eq!(claimed.connection, "shared");
    let back: DiscordMessageV1 = serde_json::from_str(&claimed.payload).unwrap();
    assert_eq!(back, msg);

    // No notify configured: still saves.
    let queue = InboundQueue::new(store.clone(), None);
    let mut other = sample_message();
    other.message_id = "175928847299117064".into();
    assert_eq!(queue.save(other.to_inbound("shared")).await, Ok(true));
}

// ----- 4.2 interactions ---------------------------------------------------------

#[test]
fn ack_decision() {
    let cmd = command_data("schedule", &[]);
    assert_eq!(
        ack_kind(&cmd, true),
        Some(AckKind::DeferredEphemeralMessage)
    );
    assert_eq!(ack_kind(&button(), true), Some(AckKind::DeferredUpdate));
    assert_eq!(ack_kind(&cmd, false), None);
    assert_eq!(ack_kind(&button(), false), None);
}

#[tokio::test]
async fn interaction_is_saved_before_it_is_acknowledged() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Sink {
        log: log.clone(),
        ..Sink::default()
    };
    let responder = Responder {
        log: log.clone(),
        ..Responder::default()
    };
    let ix = interaction(command_data("new", &[]));
    assert_eq!(
        save_and_ack(&sink, &responder, &ix, "shared").await,
        InteractionOutcome::Acked(AckKind::DeferredEphemeralMessage)
    );
    assert_eq!(*log.lock().unwrap(), vec!["save", "ack"]);
    let saved = sink.saved.lock().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].kind, KIND_COMMAND);
    assert_eq!(saved[0].connection, "shared");
}

#[tokio::test]
async fn button_is_deferred_as_update() {
    let sink = Sink::default();
    let responder = Responder::default();
    let ix = interaction(button());
    assert_eq!(
        save_and_ack(&sink, &responder, &ix, "own:t").await,
        InteractionOutcome::Acked(AckKind::DeferredUpdate)
    );
    assert_eq!(
        *responder.acks.lock().unwrap(),
        vec![AckKind::DeferredUpdate]
    );
}

#[tokio::test]
async fn unsaved_interaction_is_not_acknowledged() {
    let sink = Sink {
        fail: true,
        ..Sink::default()
    };
    let responder = Responder::default();
    let ix = interaction(button());
    assert_eq!(
        save_and_ack(&sink, &responder, &ix, "shared").await,
        InteractionOutcome::NotSaved
    );
    assert!(responder.acks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn duplicate_interaction_is_still_acknowledged() {
    let sink = Sink::default();
    let responder = Responder::default();
    let ix = interaction(command_data("new", &[]));
    save_and_ack(&sink, &responder, &ix, "shared").await;
    assert_eq!(
        save_and_ack(&sink, &responder, &ix, "shared").await,
        InteractionOutcome::Acked(AckKind::DeferredEphemeralMessage)
    );
    assert_eq!(sink.saved.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn failed_ack_after_save_is_reported() {
    let sink = Sink::default();
    let responder = Responder {
        fail: true,
        ..Responder::default()
    };
    let ix = interaction(button());
    assert_eq!(
        save_and_ack(&sink, &responder, &ix, "shared").await,
        InteractionOutcome::AckFailed(AckKind::DeferredUpdate)
    );
    assert_eq!(sink.saved.lock().unwrap().len(), 1, "still saved");
}

// ----- 4.4 discord_connections ------------------------------------------------

#[tokio::test]
async fn store_connection_states_upsert_heartbeat_remove() {
    let store = Store::open_in_memory().await.unwrap();
    let states = StoreConnectionStates::new(store.clone());
    let key = own_connection(TenantId::random());
    states
        .upsert(
            &key,
            ConnectionStatus::Connected,
            &[ConnectionGuild {
                id: GUILD.into(),
                name: "G".into(),
            }],
        )
        .await
        .unwrap();
    let row = store
        .discord_connections()
        .get(&key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, ConnectionStatus::Connected);
    assert_eq!(row.guilds.len(), 1);
    assert_eq!(states.connections().await.unwrap(), vec![key.clone()]);

    // `updated_at` has second precision: age the row, then heartbeat.
    let old = chrono::Utc::now() - chrono::Duration::minutes(5);
    store
        .discord_connections()
        .upsert(&key, row.status, &row.guilds, old)
        .await
        .unwrap();
    states.heartbeat(std::slice::from_ref(&key)).await.unwrap();
    let after = store
        .discord_connections()
        .get(&key)
        .await
        .unwrap()
        .unwrap();
    assert!(after.updated_at > old + chrono::Duration::minutes(4));
    assert_eq!(after.status, ConnectionStatus::Connected);

    states.remove(&key).await.unwrap();
    assert!(
        store
            .discord_connections()
            .get(&key)
            .await
            .unwrap()
            .is_none()
    );
    assert!(CONNECTION_HEARTBEAT <= Duration::from_secs(60));
}

#[derive(Default)]
struct Registry {
    bots: Mutex<HashMap<TenantId, String>>,
}

#[async_trait]
impl BotRegistry for Registry {
    async fn tenants_with_bot(&self) -> Result<Vec<TenantId>, BackendError> {
        Ok(self.bots.lock().unwrap().keys().copied().collect())
    }
    async fn load(&self, tenant: TenantId) -> Result<Option<BotRecord>, BackendError> {
        Ok(self.bots.lock().unwrap().get(&tenant).map(|t| BotRecord {
            tenant_status: TenantStatus::Active,
            bot_status: BotStatus::Active,
            token: SecretString::new(t.clone()),
        }))
    }
    async fn allowed_guilds(&self, _: TenantId) -> Result<Vec<String>, BackendError> {
        Ok(Vec::new())
    }
    async fn set_status(&self, _: TenantId, _: BotStatus) -> Result<(), BackendError> {
        Ok(())
    }
}

struct NoApi;

#[async_trait]
impl DiscordApi for NoApi {
    async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        c: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        Ok(c.into())
    }
    async fn create_thread(&self, c: &str, _: &str) -> Result<String, ChannelError> {
        Ok(c.into())
    }
    async fn send_message(&self, _: &str, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn reply(&self, _: &str, _: &str, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn channel_guild(&self, _: &str) -> Result<Option<String>, ChannelError> {
        Ok(None)
    }
}

struct Handle;

impl BotConnection for Handle {
    fn shutdown(&self) {}
    fn update_commands(&self, _: Vec<String>, _: Vec<String>) {}
    fn api(&self) -> Option<Arc<dyn DiscordApi>> {
        Some(Arc::new(NoApi))
    }
    fn leave_guild(&self, _: String) {}
    fn invalidate_tenant(&self, _: TenantId) {}
}

#[derive(Default)]
struct Connector {
    own: Mutex<Vec<(TenantId, EventSink)>>,
}

impl Connector {
    fn events(&self, t: TenantId) -> EventSink {
        self.own
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(o, _)| *o == t)
            .map(|(_, e)| e.clone())
            .expect("connection opened")
    }
}

impl BotConnector for Connector {
    fn connect(&self, session: BotSession) -> Box<dyn BotConnection> {
        self.own
            .lock()
            .unwrap()
            .push((session.tenant, session.events));
        Box::new(Handle)
    }
    fn connect_shared(&self, _: SharedSession) -> Option<Box<dyn BotConnection>> {
        None
    }
}

async fn row(store: &Store, t: TenantId) -> Option<agents_store::DiscordConnection> {
    store
        .discord_connections()
        .get(&own_connection(t))
        .await
        .unwrap()
}

#[tokio::test]
async fn own_bot_rows_appear_update_and_disappear() {
    let store = Store::open_in_memory().await.unwrap();
    // A row left behind by a previous ingress for a bot that no longer exists.
    let stale = own_connection(TenantId::random());
    store
        .discord_connections()
        .upsert(&stale, ConnectionStatus::Connected, &[], chrono::Utc::now())
        .await
        .unwrap();

    let t = TenantId::random();
    let registry = Arc::new(Registry::default());
    registry.bots.lock().unwrap().insert(t, "tok".into());
    let connector = Arc::new(Connector::default());
    let (sup, _task) = BotSupervisor::spawn_reporting(
        registry.clone(),
        connector.clone(),
        SupervisorOptions {
            retry_base: Duration::from_millis(20),
            retry_max: Duration::from_millis(80),
        },
        None,
        Some(ConnectionReport::new(Arc::new(StoreConnectionStates::new(
            store.clone(),
        )))),
    );
    sup.flush().await;
    assert_eq!(
        row(&store, t).await.expect("row appears").status,
        ConnectionStatus::Connecting
    );
    assert!(
        store
            .discord_connections()
            .get(&stale)
            .await
            .unwrap()
            .is_none(),
        "stale rows are removed"
    );

    let events = connector.events(t);
    events.send(GatewayEvent::Ready {
        bot_user_id: BOT.into(),
    });
    events.send(GatewayEvent::GuildCreate {
        guild_id: GUILD.into(),
        name: "Guild".into(),
    });
    sup.flush().await;
    let r = row(&store, t).await.unwrap();
    assert_eq!(r.status, ConnectionStatus::Connected);
    assert_eq!(
        r.guilds,
        vec![ConnectionGuild {
            id: GUILD.into(),
            name: "Guild".into(),
        }]
    );

    events.send(GatewayEvent::GuildDelete {
        guild_id: GUILD.into(),
    });
    sup.flush().await;
    assert!(row(&store, t).await.unwrap().guilds.is_empty());

    // Bot removed: the row disappears.
    registry.bots.lock().unwrap().remove(&t);
    sup.notify(SupervisorEvent::BotChanged(t));
    sup.flush().await;
    assert!(row(&store, t).await.is_none());
}

#[tokio::test]
async fn deleted_tenant_row_disappears() {
    let store = Store::open_in_memory().await.unwrap();
    let t = TenantId::random();
    let registry = Arc::new(Registry::default());
    registry.bots.lock().unwrap().insert(t, "tok".into());
    let connector = Arc::new(Connector::default());
    let (sup, _task) = BotSupervisor::spawn_reporting(
        registry.clone(),
        connector.clone(),
        SupervisorOptions {
            retry_base: Duration::from_millis(20),
            retry_max: Duration::from_millis(80),
        },
        None,
        Some(ConnectionReport::new(Arc::new(StoreConnectionStates::new(
            store.clone(),
        )))),
    );
    sup.flush().await;
    assert!(row(&store, t).await.is_some());
    registry.bots.lock().unwrap().remove(&t);
    sup.notify(SupervisorEvent::Deleted(t));
    sup.flush().await;
    assert!(row(&store, t).await.is_none());
}

#[tokio::test]
async fn reporting_supervisor_heartbeats_rows() {
    let store = Store::open_in_memory().await.unwrap();
    let t = TenantId::random();
    let registry = Arc::new(Registry::default());
    registry.bots.lock().unwrap().insert(t, "tok".into());
    let connector = Arc::new(Connector::default());
    let (sup, _task) = BotSupervisor::spawn_reporting(
        registry,
        connector,
        SupervisorOptions {
            retry_base: Duration::from_millis(20),
            retry_max: Duration::from_millis(80),
        },
        None,
        Some(ConnectionReport {
            states: Arc::new(StoreConnectionStates::new(store.clone())),
            heartbeat: Duration::from_millis(30),
        }),
    );
    sup.flush().await;
    let first = row(&store, t).await.unwrap();
    // `updated_at` has second precision: age the row, then let the
    // heartbeat refresh it.
    let old = chrono::Utc::now() - chrono::Duration::minutes(5);
    store
        .discord_connections()
        .upsert(&own_connection(t), first.status, &first.guilds, old)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let later = row(&store, t).await.unwrap().updated_at;
    assert!(
        later > old + chrono::Duration::minutes(4),
        "heartbeat refreshes updated_at"
    );
}

#[tokio::test]
async fn non_reporting_supervisor_writes_no_rows() {
    let store = Store::open_in_memory().await.unwrap();
    let t = TenantId::random();
    let registry = Arc::new(Registry::default());
    registry.bots.lock().unwrap().insert(t, "tok".into());
    let (sup, _task) = BotSupervisor::spawn(
        registry,
        Arc::new(Connector::default()),
        SupervisorOptions {
            retry_base: Duration::from_millis(20),
            retry_max: Duration::from_millis(80),
        },
    );
    sup.flush().await;
    assert!(store.discord_connections().list().await.unwrap().is_empty());
}
