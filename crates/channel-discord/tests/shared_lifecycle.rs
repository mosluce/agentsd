//! shared-discord-bot 2.8: tenant lifecycle with the shared bot over a real
//! store (StoreBotRegistry, StoreSharedClaims, StoreResolver), a fake
//! connector and a mock Discord API for token registration.
//!
//! tenant-management scenarios: 停權 shared 模式的租戶, 刪除 shared 模式的租戶,
//! 登記平台共用 bot 的 token, 從共用改為自己的 bot, 從自己的 bot 改為共用;
//! discord-shared-bot: bot 被踢出 guild (claim and security event).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_discord::api::ChannelPlacement;
use agents_channel_discord::{
    BotApplications, BotConnection, BotConnector, BotRegistrar, BotSession, BotSupervisor,
    CloseReason, CurrentApplication, DiscordApi, EventSink, GatewayEvent, RegisterError, RestError,
    SharedBot, SharedSession, StoreBotRegistry, StoreResolver, StoreSharedClaims, SupervisorEvent,
    SupervisorOptions, TenantResolver,
};
use agents_core::channel::ChannelError;
use agents_core::{AgentId, TenantId};
use agents_store::{
    AgentDefinition, BotMode, ClaimOutcome, MasterKey, SecretString, SecurityEventFilter,
    SecurityEventKind, Store,
};
use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use serde_json::{Value, json};

const CONSOLE_APP: &str = "app-console";
/// The platform shared bot's token, as a tenant might paste it.
const SHARED_TOKEN: &str = "U0hBUkVEU0hBUkVEU0hBUkVE.Gshare.abcdefghijklmnopqrstuvwxyz0123456789SH";
/// A tenant's own bot.
const OWN_TOKEN: &str = "T1dOT1dOT1dOT1dOT1dOT1dO.Gowned.abcdefghijklmnopqrstuvwxyz0123456789OW";

fn key() -> MasterKey {
    MasterKey::from_bytes(&[5u8; 32]).unwrap()
}

// ----- mock Discord (registration) -----------------------------------------

fn token_of(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bot "))
        .unwrap_or_default()
        .to_owned()
}

async fn users_me(headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    match token_of(&headers).as_str() {
        SHARED_TOKEN => Ok(Json(
            json!({"id": "shared-bot", "username": "platform", "bot": true}),
        )),
        OWN_TOKEN => Ok(Json(
            json!({"id": "own-bot", "username": "mine", "bot": true}),
        )),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

async fn applications_me(headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    match token_of(&headers).as_str() {
        SHARED_TOKEN => Ok(Json(json!({"id": CONSOLE_APP, "flags": 1u64 << 19}))),
        OWN_TOKEN => Ok(Json(json!({"id": "app-own", "flags": 1u64 << 19}))),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

async fn mock_discord() -> String {
    let app = Router::new()
        .route("/users/@me", get(users_me))
        .route("/applications/@me", get(applications_me));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

// ----- fake connector -------------------------------------------------------

struct Apps;

#[async_trait]
impl BotApplications for Apps {
    async fn current_application(&self, _: &SecretString) -> Result<CurrentApplication, RestError> {
        Ok(CurrentApplication {
            id: CONSOLE_APP.into(),
            flags: 1 << 19,
        })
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
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        Ok("t".into())
    }
    async fn create_thread(&self, _: &str, _: &str) -> Result<String, ChannelError> {
        Ok("t".into())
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
}

#[derive(Default)]
struct Conn {
    closed: AtomicBool,
    updates: Mutex<Vec<(Vec<String>, Vec<String>)>>,
    left: Mutex<Vec<String>>,
}

struct Handle(Arc<Conn>);

impl BotConnection for Handle {
    fn shutdown(&self) {
        self.0.closed.store(true, Ordering::SeqCst);
    }
    fn update_commands(&self, register: Vec<String>, clear: Vec<String>) {
        self.0.updates.lock().unwrap().push((register, clear));
    }
    fn api(&self) -> Option<Arc<dyn DiscordApi>> {
        Some(Arc::new(NoApi))
    }
    fn leave_guild(&self, guild_id: String) {
        self.0.left.lock().unwrap().push(guild_id);
    }
}

/// An own connection: tenant, allowed guilds, connection.
type OwnOpened = (TenantId, Vec<String>, Arc<Conn>);

#[derive(Default)]
struct Connector {
    own: Mutex<Vec<OwnOpened>>,
    shared: Mutex<Vec<(EventSink, Arc<Conn>)>>,
}

impl Connector {
    fn shared(&self) -> (EventSink, Arc<Conn>) {
        self.shared.lock().unwrap().last().cloned().expect("shared")
    }
    fn own_of(&self, t: TenantId) -> Vec<(Vec<String>, Arc<Conn>)> {
        self.own
            .lock()
            .unwrap()
            .iter()
            .filter(|(o, _, _)| *o == t)
            .map(|(_, g, c)| (g.clone(), c.clone()))
            .collect()
    }
}

impl BotConnector for Connector {
    fn connect(&self, s: BotSession) -> Box<dyn BotConnection> {
        let conn = Arc::new(Conn::default());
        self.own
            .lock()
            .unwrap()
            .push((s.tenant, s.allowed_guilds, conn.clone()));
        Box::new(Handle(conn))
    }
    fn connect_shared(&self, s: SharedSession) -> Option<Box<dyn BotConnection>> {
        let conn = Arc::new(Conn::default());
        self.shared.lock().unwrap().push((s.events, conn.clone()));
        Some(Box::new(Handle(conn)))
    }
}

// ----- world ----------------------------------------------------------------

struct World {
    store: Store,
    sup: BotSupervisor,
    connector: Arc<Connector>,
    resolver: StoreResolver,
    registrar: BotRegistrar,
    a: TenantId,
    b: TenantId,
}

async fn world() -> World {
    let store = Store::open_in_memory().await.unwrap();
    let a = store
        .operator()
        .create_tenant("A", "owner-a")
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .create_tenant("B", "owner-b")
        .await
        .unwrap()
        .id;
    let connector = Arc::new(Connector::default());
    let resolver = StoreResolver::new(store.operator());
    let (sup, _task) = BotSupervisor::spawn_with_shared(
        Arc::new(StoreBotRegistry::new(store.clone(), key())),
        connector.clone(),
        SupervisorOptions {
            retry_base: Duration::from_millis(20),
            retry_max: Duration::from_millis(80),
        },
        Some(SharedBot {
            token: SecretString::new(SHARED_TOKEN),
            application_id: CONSOLE_APP.into(),
            applications: Arc::new(Apps),
            claims: Arc::new(StoreSharedClaims::new(store.clone())),
            resolver: Arc::new(resolver.clone()),
        }),
    );
    sup.flush().await;
    let registrar = BotRegistrar::new(store.clone(), key())
        .with_api_base(mock_discord().await)
        .with_shared_application(Some(CONSOLE_APP.into()));
    World {
        store,
        sup,
        connector,
        resolver,
        registrar,
        a,
        b,
    }
}

impl World {
    async fn claim(&self, t: TenantId, guild: &str) {
        let outcome = self
            .store
            .tenant(t)
            .claim_guild(guild, "Guild", "installer", 90, 20)
            .await
            .unwrap();
        assert_eq!(outcome, ClaimOutcome::Claimed);
        self.sup.notify(SupervisorEvent::SharedGuildsChanged(t));
        self.sup.flush().await;
    }

    async fn claims(&self, t: TenantId) -> Vec<String> {
        self.store
            .tenant(t)
            .guild_claims()
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.guild_id)
            .collect()
    }

    /// Binds channel `channel` to a new agent of `t`.
    async fn bind(&self, t: TenantId, channel: &str) {
        let ts = self.store.tenant(t);
        let key = ts
            .create_agent(AgentDefinition {
                slug: AgentId::new("assistant").unwrap(),
                name: "Assistant".into(),
                model: "m".into(),
                effort: Default::default(),
                network: Default::default(),
                instructions: String::new(),
                connectors: vec![],
                resources: None,
                disabled: false,
            })
            .await
            .unwrap()
            .key;
        ts.bind_channel("discord", channel, key, "admin")
            .await
            .unwrap();
    }

    async fn bound(&self, t: TenantId, channel: &str) -> bool {
        self.store
            .tenant(t)
            .channel_binding("discord", channel)
            .await
            .unwrap()
            .is_some()
    }
}

// ----- scenarios ------------------------------------------------------------

/// 停權 shared 模式的租戶.
#[tokio::test]
async fn suspending_a_shared_tenant_ignores_its_guild_but_keeps_the_claim() {
    let w = world().await;
    w.claim(w.a, "100").await;
    w.claim(w.b, "200").await;
    let (_, shared) = w.connector.shared();

    w.store.operator().suspend(w.a).await.unwrap();
    w.sup.notify(SupervisorEvent::Suspended(w.a));
    w.sup.flush().await;

    assert_eq!(w.resolver.guild_tenant("100").await, None, "G ignored");
    assert_eq!(w.claims(w.a).await, vec!["100"], "claim kept");
    assert!(shared.left.lock().unwrap().is_empty());
    assert_eq!(
        w.resolver.guild_tenant("200").await,
        Some(w.b),
        "B unaffected"
    );
    // The owner's direct messages are not served either.
    assert_eq!(
        w.resolver.dm_tenant("owner-a").await,
        agents_channel_discord::DmResolution::None
    );
    assert!(w.sup.api(w.b).is_some());

    // Resuming serves G again without a new install.
    w.store.operator().resume(w.a).await.unwrap();
    w.sup.notify(SupervisorEvent::Resumed(w.a));
    w.sup.flush().await;
    assert_eq!(w.resolver.guild_tenant("100").await, Some(w.a));
}

/// 刪除 shared 模式的租戶.
#[tokio::test]
async fn deleting_a_shared_tenant_makes_the_shared_bot_leave_its_guilds() {
    let w = world().await;
    w.claim(w.a, "100").await;
    w.claim(w.a, "101").await;
    w.claim(w.b, "200").await;
    let (_, shared) = w.connector.shared();

    w.store.tenant(w.a).delete_tenant().await.unwrap();
    w.sup.notify(SupervisorEvent::Deleted(w.a));
    w.sup.flush().await;

    assert_eq!(
        *shared.left.lock().unwrap(),
        vec!["100".to_owned(), "101".to_owned()]
    );
    // G can be claimed by another tenant.
    w.claim(w.b, "100").await;
    assert_eq!(w.resolver.guild_tenant("100").await, Some(w.b));
    // Handling the (polled) event again changes nothing.
    w.sup.notify(SupervisorEvent::Deleted(w.a));
    w.sup.flush().await;
    assert_eq!(shared.left.lock().unwrap().len(), 2);
}

/// 登記平台共用 bot 的 token.
#[tokio::test]
async fn the_shared_bot_token_cannot_be_registered_by_a_tenant() {
    let w = world().await;
    w.claim(w.a, "100").await;
    let err = w.registrar.register(w.a, SHARED_TOKEN).await.unwrap_err();
    assert_eq!(
        err,
        RegisterError::AlreadyRegistered,
        "same error as a taken bot"
    );
    assert!(
        w.store.tenant(w.a).bot().await.unwrap().is_none(),
        "not stored"
    );
    assert_eq!(
        w.store.tenant(w.a).bot_mode().await.unwrap(),
        BotMode::Shared
    );
    assert_eq!(w.claims(w.a).await, vec!["100"], "nothing changed");
}

/// 從共用改為自己的 bot.
#[tokio::test]
async fn switching_from_the_shared_bot_to_an_own_bot() {
    let w = world().await;
    w.claim(w.a, "100").await;
    w.bind(w.a, "c-1").await;
    let (_, shared) = w.connector.shared();

    let bot = w.registrar.register(w.a, OWN_TOKEN).await.unwrap();
    assert_eq!(bot.released_guilds, vec!["100"]);
    w.sup.notify(SupervisorEvent::BotChanged(w.a));
    w.sup.flush().await;

    // G is in A's allowed servers, the claim is gone and the shared bot
    // left G (and dropped its commands there).
    assert_eq!(w.store.tenant(w.a).guilds().await.unwrap(), vec!["100"]);
    assert!(w.claims(w.a).await.is_empty());
    assert_eq!(*shared.left.lock().unwrap(), vec!["100".to_owned()]);
    assert_eq!(
        shared.updates.lock().unwrap().last().cloned(),
        Some((vec![], vec!["100".to_owned()]))
    );
    assert_eq!(w.resolver.guild_tenant("100").await, None);
    // A's own bot connects with G allowed; C's binding is kept.
    let own = w.connector.own_of(w.a);
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].0, vec!["100".to_owned()]);
    assert!(w.bound(w.a, "c-1").await);
    assert!(!w.sup.uses_shared_bot(w.a));
}

/// 從自己的 bot 改為共用.
#[tokio::test]
async fn switching_from_an_own_bot_to_the_shared_bot() {
    let w = world().await;
    w.registrar.register(w.a, OWN_TOKEN).await.unwrap();
    w.store.tenant(w.a).allow_guild("100").await.unwrap();
    w.bind(w.a, "c-1").await;
    w.sup.notify(SupervisorEvent::BotChanged(w.a));
    w.sup.flush().await;
    let (_, own) = w.connector.own_of(w.a).pop().unwrap();
    let (_, shared) = w.connector.shared();

    assert!(w.store.tenant(w.a).remove_bot().await.unwrap());
    w.sup.notify(SupervisorEvent::BotChanged(w.a));
    w.sup.flush().await;
    assert!(own.closed.load(Ordering::SeqCst), "own bot offline");
    assert_eq!(
        w.store.tenant(w.a).bot_mode().await.unwrap(),
        BotMode::Shared
    );
    // Allowed servers do not become claims by themselves.
    assert!(w.claims(w.a).await.is_empty());
    assert_eq!(w.resolver.guild_tenant("100").await, None);
    assert!(w.sup.uses_shared_bot(w.a));

    // One-click install of G: claimed, commands registered, binding active.
    let before = shared.updates.lock().unwrap().len();
    w.claim(w.a, "100").await;
    assert_eq!(
        shared.updates.lock().unwrap()[before..].to_vec(),
        vec![(vec!["100".to_owned()], vec![])]
    );
    assert_eq!(w.resolver.guild_tenant("100").await, Some(w.a));
    assert!(w.bound(w.a, "c-1").await);
}

/// bot 被踢出 guild: the claim goes, with a `guild_removed` event without
/// an actor.
#[tokio::test]
async fn removal_from_a_claimed_guild_releases_it_and_records_a_security_event() {
    let w = world().await;
    w.claim(w.a, "100").await;
    let (events, shared) = w.connector.shared();
    events.send(GatewayEvent::GuildDelete {
        guild_id: "100".into(),
    });
    // Removal from a guild nobody claimed records nothing.
    events.send(GatewayEvent::GuildDelete {
        guild_id: "999".into(),
    });
    w.sup.flush().await;
    assert!(w.claims(w.a).await.is_empty());
    assert!(shared.left.lock().unwrap().is_empty());
    let logged = w
        .store
        .security_events()
        .query(&SecurityEventFilter {
            kind: Some(SecurityEventKind::GuildRemoved),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].tenant, Some(w.a));
    assert_eq!(logged[0].subject.as_deref(), Some("100"));
    assert_eq!(logged[0].actor_user_id, None);
    // The bot is no longer there: the kick leaves no departure behind, so
    // later resyncs and reconnects never try to leave it.
    assert!(
        w.store
            .operator()
            .pending_departures()
            .await
            .unwrap()
            .is_empty()
    );
    w.sup.notify(SupervisorEvent::SharedGuildsChanged(w.a));
    w.sup.flush().await;
    assert!(shared.left.lock().unwrap().is_empty());
}

/// Design D5: a claim made and released while the shared bot is offline is
/// left once it is back, and the departure is then cleared.
#[tokio::test]
async fn departures_recorded_while_offline_are_left_on_reconnect_once() {
    let w = world().await;
    let (events, _) = w.connector.shared();
    events.send(GatewayEvent::Closed(CloseReason::Other("net".into())));
    w.sup.flush().await;
    w.claim(w.a, "100").await;
    assert!(w.store.tenant(w.a).release_guild("100").await.unwrap());
    w.sup.notify(SupervisorEvent::SharedGuildsChanged(w.a));
    w.sup.flush().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    w.sup.flush().await;
    let (_, shared) = w.connector.shared();
    assert_eq!(*shared.left.lock().unwrap(), ["100"]);
    assert!(
        w.store
            .operator()
            .pending_departures()
            .await
            .unwrap()
            .is_empty()
    );
    // A later resync does not leave it again.
    w.sup.notify(SupervisorEvent::SharedGuildsChanged(w.a));
    w.sup.flush().await;
    assert_eq!(*shared.left.lock().unwrap(), ["100"]);
}
