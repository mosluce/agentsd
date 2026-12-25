//! Blind acceptance tests (security / isolation) for shared-discord-bot
//! tasks 2.6, 2.7 and 2.9 on the agentsd side: the workspace-name prefix of
//! a `shared` tenant's scheduled direct messages (markdown-escaped), no
//! prefix for `own` tenants, the shared bot token never logged at start-up,
//! and the operator CLI (`shared-guilds`, `shared-leave`).

use std::collections::HashMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};

use agents_channel_discord::{
    BackendError, BotApplications, BotConnection, BotConnector, BotRecord, BotRegistry, BotSession,
    BotSupervisor, ChannelPlacement, CloseReason, CurrentApplication, DiscordApi, DiscordRest,
    GatewayEvent, RestError, SharedBot, SharedSession, StoreResolver, StoreSharedClaims,
    SupervisorOptions,
};
use agents_core::channel::{
    ChannelError, ConversationRef, OutboundMessage, OutboundTarget, TenantChannels,
};
use agents_core::{TenantId, TenantStatus};
use agents_store::{BotStatus, SecretString, Store};
use agentsd::admin::{shared_guilds, shared_leave};
use agentsd::platform::BotChannels;
use async_trait::async_trait;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde_json::{Value, json};

const APP: &str = "app-console";
const SHARED_TOKEN: &str = "c2hhcmVk.Gx.shared-SECRET-token-value-1234567890";
const OWN_TOKEN: &str = "b3du.Gx.own-SECRET-token-value-0987654321";
const GUILD: &str = "5000";

// ----- fakes -------------------------------------------------------------

type Log = Arc<Mutex<Vec<(String, String, String)>>>;

/// Records `(bot, channel, text)`. `7xxx` channels are in [`GUILD`],
/// `dm-*` are DMs, anything else is in guild 6000.
struct Discord {
    bot: &'static str,
    log: Log,
}

#[async_trait]
impl DiscordApi for Discord {
    async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        c: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        Ok(format!("{c}1"))
    }
    async fn create_thread(&self, c: &str, _: &str) -> Result<String, ChannelError> {
        Ok(format!("{c}1"))
    }
    async fn send_message(&self, c: &str, text: &str) -> Result<(), ChannelError> {
        self.log
            .lock()
            .unwrap()
            .push((self.bot.into(), c.into(), text.into()));
        Ok(())
    }
    async fn reply(&self, c: &str, _: &str, text: &str) -> Result<(), ChannelError> {
        self.send_message(c, text).await
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn open_dm(&self, user: &str) -> Result<String, ChannelError> {
        Ok(format!("dm-{user}"))
    }
    async fn channel_guild(&self, c: &str) -> Result<Option<String>, ChannelError> {
        Ok(if c.starts_with("dm-") {
            None
        } else if c.starts_with('7') {
            Some(GUILD.into())
        } else {
            Some("6000".into())
        })
    }
}

struct Handle(Arc<dyn DiscordApi>);

impl BotConnection for Handle {
    fn shutdown(&self) {}
    fn update_commands(&self, _: Vec<String>, _: Vec<String>) {}
    fn api(&self) -> Option<Arc<dyn DiscordApi>> {
        Some(self.0.clone())
    }
}

struct Connector {
    log: Log,
    shared: Mutex<Vec<agents_channel_discord::EventSink>>,
}

impl BotConnector for Connector {
    fn connect(&self, _: BotSession) -> Box<dyn BotConnection> {
        Box::new(Handle(Arc::new(Discord {
            bot: "own",
            log: self.log.clone(),
        })))
    }
    fn connect_shared(&self, s: SharedSession) -> Option<Box<dyn BotConnection>> {
        self.shared.lock().unwrap().push(s.events);
        Some(Box::new(Handle(Arc::new(Discord {
            bot: "shared",
            log: self.log.clone(),
        }))))
    }
}

struct Registry(HashMap<TenantId, ()>);

#[async_trait]
impl BotRegistry for Registry {
    async fn tenants_with_bot(&self) -> Result<Vec<TenantId>, BackendError> {
        Ok(self.0.keys().copied().collect())
    }
    async fn load(&self, t: TenantId) -> Result<Option<BotRecord>, BackendError> {
        Ok(self.0.get(&t).map(|()| BotRecord {
            tenant_status: TenantStatus::Active,
            bot_status: BotStatus::Active,
            token: SecretString::new(OWN_TOKEN),
        }))
    }
    async fn allowed_guilds(&self, _: TenantId) -> Result<Vec<String>, BackendError> {
        Ok(Vec::new())
    }
    async fn set_status(&self, _: TenantId, _: BotStatus) -> Result<(), BackendError> {
        Ok(())
    }
}

struct Apps(Result<CurrentApplication, RestError>);

#[async_trait]
impl BotApplications for Apps {
    async fn current_application(&self, _: &SecretString) -> Result<CurrentApplication, RestError> {
        self.0.clone()
    }
}

fn ok_app(id: &str, flags: u64) -> Apps {
    Apps(Ok(CurrentApplication {
        id: id.into(),
        flags,
    }))
}

struct World {
    store: Store,
    channels: Arc<BotChannels>,
    log: Log,
    connector: Arc<Connector>,
    shared: TenantId,
    own: TenantId,
}

async fn world(shared_name: &str, apps: Apps) -> World {
    let store = Store::open_in_memory().await.unwrap();
    let shared = store
        .operator()
        .create_tenant(shared_name, "owner-a")
        .await
        .unwrap()
        .id;
    let own = store
        .operator()
        .create_tenant("Own *Co*", "owner-b")
        .await
        .unwrap()
        .id;
    store
        .tenant(shared)
        .claim_guild(GUILD, "Guild", "1", 90, 20)
        .await
        .unwrap();
    let log: Log = Arc::default();
    let connector = Arc::new(Connector {
        log: log.clone(),
        shared: Mutex::new(Vec::new()),
    });
    let (sup, _task) = BotSupervisor::spawn_with_shared(
        Arc::new(Registry(HashMap::from([(own, ())]))),
        connector.clone(),
        SupervisorOptions::default(),
        Some(SharedBot {
            token: SecretString::new(SHARED_TOKEN),
            application_id: APP.into(),
            applications: Arc::new(apps),
            claims: Arc::new(StoreSharedClaims::new(store.clone())),
            resolver: Arc::new(StoreResolver::new(store.operator())),
        }),
    );
    sup.flush().await;
    let channels = Arc::new(BotChannels::new(store.clone()));
    channels.attach(sup);
    World {
        store,
        channels,
        log,
        connector,
        shared,
        own,
    }
}

impl World {
    fn sent(&self) -> Vec<(String, String, String)> {
        self.log.lock().unwrap().clone()
    }
    async fn dm(&self, t: TenantId, user: &str, text: &str) -> Result<(), ChannelError> {
        self.channels
            .channel(t, agents_channel_discord::KIND)
            .expect("channel")
            .send(
                OutboundTarget::DirectMessage {
                    channel_kind: agents_channel_discord::KIND.into(),
                    user_id: user.into(),
                },
                OutboundMessage { text: text.into() },
            )
            .await
            .map(|_| ())
    }
    async fn post(&self, t: TenantId, channel: &str, text: &str) -> Result<(), ChannelError> {
        self.channels
            .channel(t, agents_channel_discord::KIND)
            .expect("channel")
            .send(
                OutboundTarget::Conversation(ConversationRef {
                    channel_kind: agents_channel_discord::KIND.into(),
                    channel_key: channel.into(),
                    conversation_key: channel.into(),
                }),
                OutboundMessage { text: text.into() },
            )
            .await
            .map(|_| ())
    }
}

// ----- scheduled DM prefix (discord-channel 以私訊送達排程結果) -----------------

#[tokio::test]
async fn adv_shared_dm_has_escaped_workspace_prefix_and_own_dm_has_none() {
    let w = world("my_team *beta*", ok_app(APP, 1 << 19)).await;
    w.dm(w.shared, "42", "Result").await.unwrap();
    w.dm(w.own, "43", "Result").await.unwrap();
    assert_eq!(
        w.sent(),
        vec![
            (
                "shared".to_owned(),
                "dm-42".to_owned(),
                "**my\\_team \\*beta\\***\nResult".to_owned()
            ),
            ("own".to_owned(), "dm-43".to_owned(), "Result".to_owned()),
        ]
    );
}

#[tokio::test]
async fn adv_shared_channel_post_has_no_prefix() {
    let w = world("Acme", ok_app(APP, 1 << 19)).await;
    w.post(w.shared, "7100", "hello").await.unwrap();
    assert_eq!(
        w.sent(),
        vec![("shared".to_owned(), "7100".to_owned(), "hello".to_owned())]
    );
    // and outside its claimed guild it is refused
    assert!(w.post(w.shared, "8100", "leak").await.is_err());
    assert_eq!(w.sent().len(), 1);
}

#[tokio::test]
async fn adv_workspace_name_cannot_inject_lines_or_markup_into_the_prefix() {
    let w = world(
        "Evil\n**[x](https://e.example)**~~||`",
        ok_app(APP, 1 << 19),
    )
    .await;
    w.dm(w.shared, "42", "body").await.unwrap();
    let text = w.sent()[0].2.clone();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "name must stay on one line: {text:?}");
    assert_eq!(lines[1], "body");
    let name = lines[0];
    assert!(name.starts_with("**") && name.ends_with("**"), "{name}");
    let inner = &name[2..name.len() - 2];
    // every markdown special character is escaped
    let mut prev = ' ';
    for c in inner.chars() {
        if matches!(c, '*' | '_' | '~' | '`' | '|' | '[' | ']') {
            assert_eq!(prev, '\\', "unescaped {c} in {name}");
        }
        prev = if prev == '\\' && c == '\\' { ' ' } else { c };
    }
}

#[tokio::test]
async fn adv_long_shared_dm_with_prefix_stays_within_discord_limit() {
    let w = world("Acme", ok_app(APP, 1 << 19)).await;
    let body = "x".repeat(1998);
    w.dm(w.shared, "42", &body).await.unwrap();
    let sent = w.sent();
    assert!(!sent.is_empty());
    for (_, _, t) in &sent {
        assert!(t.chars().count() <= 2000, "chunk of {}", t.chars().count());
    }
    let all: String = sent.iter().map(|(_, _, t)| t.as_str()).collect();
    assert_eq!(all.matches('x').count(), 1998, "nothing lost");
    assert!(sent[0].2.starts_with("**Acme**\n"));
}

#[tokio::test]
async fn adv_deleted_shared_workspace_dm_is_not_sent() {
    let w = world("Gone", ok_app(APP, 1 << 19)).await;
    let ch = w
        .channels
        .channel(w.shared, agents_channel_discord::KIND)
        .unwrap();
    w.store.tenant(w.shared).delete_tenant().await.unwrap();
    let r = ch
        .send(
            OutboundTarget::DirectMessage {
                channel_kind: agents_channel_discord::KIND.into(),
                user_id: "42".into(),
            },
            OutboundMessage { text: "x".into() },
        )
        .await;
    assert!(r.is_err());
    assert!(w.sent().is_empty());
}

#[tokio::test]
async fn adv_no_shared_channel_when_shared_bot_disabled() {
    let w = world("Acme", ok_app("app-other", 1 << 19)).await;
    assert!(
        w.channels
            .channel(w.shared, agents_channel_discord::KIND)
            .is_none()
    );
    assert!(
        w.channels
            .channel(w.own, agents_channel_discord::KIND)
            .is_some()
    );
}

// ----- the token is never logged at start-up ---------------------------------

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
    type Writer = Buf;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn adv_startup_logs_never_contain_the_token() {
    let buf = Buf::default();
    let sub = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(buf.clone())
        .with_ansi(false)
        .finish();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(sub);

    for apps in [
        ok_app("app-other", 1 << 19),
        ok_app(APP, 0),
        Apps(Err(RestError::Unauthorized)),
        Apps(Err(RestError::Unavailable)),
        ok_app(APP, 1 << 19),
    ] {
        let w = world("Acme", apps).await;
        // also a gateway rejection of a running shared bot
        if let Some(ev) = w.connector.shared.lock().unwrap().last().cloned() {
            ev.send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
        }
        let _ = w.dm(w.own, "1", "x").await;
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    let mut b = buf.clone();
    b.flush().unwrap();
    let out = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
    assert!(
        out.contains("shared Discord bot is disabled"),
        "logs were captured: {out}"
    );
    assert!(!out.contains(SHARED_TOKEN), "token leaked: {out}");
    assert!(!out.contains("SECRET"), "token fragment leaked: {out}");
}

// ----- operator CLI (2.9) -------------------------------------------------------

#[derive(Default)]
struct Mock {
    guilds: Mutex<Vec<(String, String)>>,
    left: Mutex<Vec<String>>,
}

async fn list(State(m): State<Arc<Mock>>) -> Json<Value> {
    Json(Value::Array(
        m.guilds
            .lock()
            .unwrap()
            .iter()
            .map(|(i, n)| json!({"id": i, "name": n}))
            .collect(),
    ))
}

async fn leave(State(m): State<Arc<Mock>>, UrlPath(id): UrlPath<String>) -> StatusCode {
    m.left.lock().unwrap().push(id.clone());
    let mut g = m.guilds.lock().unwrap();
    if g.iter().any(|(i, _)| *i == id) {
        g.retain(|(i, _)| *i != id);
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

async fn mock(guilds: &[(&str, &str)]) -> (Arc<Mock>, DiscordRest) {
    let m = Arc::new(Mock::default());
    *m.guilds.lock().unwrap() = guilds
        .iter()
        .map(|(a, b)| ((*a).into(), (*b).into()))
        .collect();
    let app = Router::new()
        .route("/users/@me/guilds", get(list))
        .route("/users/@me/guilds/{id}", delete(leave))
        .with_state(m.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (
        m,
        DiscordRest::new().with_api_base(format!("http://{addr}")),
    )
}

async fn setup(dir: &Path) -> (std::path::PathBuf, Store) {
    let config = dir.join("agents.toml");
    std::fs::write(&config, "data_dir = \"data\"\n").unwrap();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let store = Store::open(dir.join("data").join("agents.db"))
        .await
        .unwrap();
    (config, store)
}

#[tokio::test]
async fn adv_shared_leave_refuses_claimed_guilds_even_of_suspended_tenants_or_padded_ids() {
    let dir = tempfile::tempdir().unwrap();
    let (config, store) = setup(dir.path()).await;
    let a = store.operator().create_tenant("A", "u").await.unwrap().id;
    let s = store.operator().create_tenant("S", "v").await.unwrap().id;
    store
        .tenant(a)
        .claim_guild("111", "A's", "u", 90, 20)
        .await
        .unwrap();
    store
        .tenant(s)
        .claim_guild("222", "S's", "v", 90, 20)
        .await
        .unwrap();
    store.operator().suspend(s).await.unwrap();
    let (m, rest) = mock(&[("111", "A's"), ("222", "S's"), ("333", "Stray")]).await;

    for g in ["111", " 111 ", "222"] {
        let err = shared_leave(&config, SHARED_TOKEN, &rest, g)
            .await
            .expect_err("claimed guild must be refused");
        let e = err.to_string();
        assert!(!e.contains(SHARED_TOKEN), "{e}");
    }
    assert!(
        m.left.lock().unwrap().is_empty(),
        "no DELETE was sent for a claimed guild"
    );
    // still claimed
    assert_eq!(
        store.operator().guild_claim_tenant("111").await.unwrap(),
        Some(a)
    );
    // unclaimed one is left
    shared_leave(&config, SHARED_TOKEN, &rest, "333")
        .await
        .unwrap();
    assert_eq!(*m.left.lock().unwrap(), vec!["333".to_owned()]);
}

#[tokio::test]
async fn adv_shared_guilds_lists_only_unclaimed_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let (config, store) = setup(dir.path()).await;
    let a = store.operator().create_tenant("A", "u").await.unwrap().id;
    let s = store.operator().create_tenant("S", "v").await.unwrap().id;
    store
        .tenant(a)
        .claim_guild("111", "Claimed", "u", 90, 20)
        .await
        .unwrap();
    store
        .tenant(s)
        .claim_guild("222", "Suspended's", "v", 90, 20)
        .await
        .unwrap();
    store.operator().suspend(s).await.unwrap();
    let (_m, rest) = mock(&[("111", "Claimed"), ("222", "Suspended's"), ("333", "Stray")]).await;
    let out = shared_guilds(&config, SHARED_TOKEN, &rest, false)
        .await
        .unwrap();
    let ids: Vec<&str> = out
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert_eq!(ids, vec!["333"], "{out}");
    assert!(!out.contains(&a.to_string()) && !out.contains(&s.to_string()));
    let all = shared_guilds(&config, SHARED_TOKEN, &rest, true)
        .await
        .unwrap();
    assert!(all.contains(&a.to_string()) && all.contains(&s.to_string()));
    assert!(!all.contains(SHARED_TOKEN));
}

#[test]
fn adv_cli_binary_shared_leave_refuses_claimed_guild_without_contacting_discord() {
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let config = rt.block_on(async {
        let (config, store) = setup(dir.path()).await;
        let a = store.operator().create_tenant("A", "u").await.unwrap().id;
        store
            .tenant(a)
            .claim_guild("111", "A's", "u", 90, 20)
            .await
            .unwrap();
        config
    });
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_agentsd"))
        .arg("--config")
        .arg(&config)
        .args(["admin", "shared-leave", "111"])
        .env("DISCORD_BOT_TOKEN", SHARED_TOKEN)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(all.contains("claimed"), "{all}");
    assert!(!all.contains(SHARED_TOKEN), "{all}");
}
