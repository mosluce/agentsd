//! Blind acceptance tests (security / isolation) for shared-discord-bot
//! tasks 2.6–2.8: the supervisor's shared-bot connection, `api(tenant)`
//! by mode, the outbound guard and tenant lifecycle, over a real in-memory
//! store, a fake connector and a mock Discord REST API for registration.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_discord::api::ChannelPlacement;
use agents_channel_discord::{
    BotApplications, BotConnection, BotConnectionState, BotConnector, BotRegistrar, BotSession,
    BotSupervisor, CloseReason, CurrentApplication, DiscordApi, EventSink, GatewayEvent,
    ProposalCard, RegisterError, RestError, SharedBot, SharedSession, StoreBotRegistry,
    StoreResolver, StoreSharedClaims, SupervisorEvent, SupervisorOptions, TenantResolver,
};
use agents_core::TenantId;
use agents_core::channel::ChannelError;
use agents_store::{
    BotMode, ClaimOutcome, MasterKey, SecretString, SecurityEventFilter, SecurityEventKind, Store,
};
use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

const CONSOLE_APP: &str = "app-console";
const SHARED_TOKEN: &str = "U0hBUkVEU0hBUkVEU0hBUkVE.Gshare.abcdefghijklmnopqrstuvwxyz0123456789SH";
const OWN_TOKEN: &str = "T1dOT1dOT1dOT1dOT1dOT1dO.Gowned.abcdefghijklmnopqrstuvwxyz0123456789OW";
const RETRY: Duration = Duration::from_millis(20);
const INTENT: u64 = 1 << 19;

fn key() -> MasterKey {
    MasterKey::from_bytes(&[9u8; 32]).unwrap()
}

// ----- mock Discord REST (registration) ------------------------------------

fn bearer(h: &HeaderMap) -> String {
    h.get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bot "))
        .unwrap_or_default()
        .to_owned()
}

async fn users_me(h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    match bearer(&h).as_str() {
        SHARED_TOKEN => Ok(Json(
            json!({"id": "shared-bot", "username": "plat", "bot": true}),
        )),
        OWN_TOKEN => Ok(Json(
            json!({"id": "own-bot", "username": "mine", "bot": true}),
        )),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

async fn apps_me(h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    match bearer(&h).as_str() {
        SHARED_TOKEN => Ok(Json(json!({"id": CONSOLE_APP, "flags": INTENT}))),
        OWN_TOKEN => Ok(Json(json!({"id": "app-own", "flags": INTENT}))),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

async fn mock_discord() -> String {
    let app = Router::new()
        .route("/users/@me", get(users_me))
        .route("/applications/@me", get(apps_me));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

// ----- fakes ----------------------------------------------------------------

struct Apps(Mutex<Result<CurrentApplication, RestError>>);

impl Apps {
    fn ok(id: &str, flags: u64) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Ok(CurrentApplication {
            id: id.into(),
            flags,
        }))))
    }
    fn err(e: RestError) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Err(e))))
    }
}

#[async_trait]
impl BotApplications for Apps {
    async fn current_application(&self, _: &SecretString) -> Result<CurrentApplication, RestError> {
        self.0.lock().unwrap().clone()
    }
}

type Log = Arc<Mutex<Vec<String>>>;

/// `c-<guild>` channels are in `<guild>` (threads `c-<guild>-t`), `dm-*` are
/// direct messages. Every effectful call is logged as `"<bot> <op> <chan>"`.
struct Api {
    bot: &'static str,
    log: Log,
}

impl Api {
    fn push(&self, op: &str, c: &str) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{} {op} {c}", self.bot));
    }
}

#[async_trait]
impl DiscordApi for Api {
    async fn placement(&self, c: &str) -> Result<ChannelPlacement, ChannelError> {
        self.push("placement", c);
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        c: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        self.push("thread", c);
        Ok(format!("{c}-t"))
    }
    async fn create_thread(&self, c: &str, _: &str) -> Result<String, ChannelError> {
        self.push("thread", c);
        Ok(format!("{c}-t"))
    }
    async fn send_message(&self, c: &str, _: &str) -> Result<(), ChannelError> {
        self.push("send", c);
        Ok(())
    }
    async fn reply(&self, c: &str, _: &str, _: &str) -> Result<(), ChannelError> {
        self.push("reply", c);
        Ok(())
    }
    async fn broadcast_typing(&self, c: &str) -> Result<(), ChannelError> {
        self.push("typing", c);
        Ok(())
    }
    async fn open_dm(&self, user: &str) -> Result<String, ChannelError> {
        Ok(format!("dm-{user}"))
    }
    async fn send_card(&self, c: &str, _: &ProposalCard) -> Result<String, ChannelError> {
        self.push("card", c);
        Ok("m1".into())
    }
    async fn edit_card(&self, c: &str, _: &str, _: &ProposalCard) -> Result<(), ChannelError> {
        self.push("edit_card", c);
        Ok(())
    }
    async fn create_reaction(&self, c: &str, _: &str, _: &str) -> Result<(), ChannelError> {
        self.push("react", c);
        Ok(())
    }
    async fn delete_own_reaction(&self, c: &str, _: &str, _: &str) -> Result<(), ChannelError> {
        self.push("unreact", c);
        Ok(())
    }
    async fn send_message_id(&self, c: &str, _: &str) -> Result<String, ChannelError> {
        self.push("send_id", c);
        Ok("m2".into())
    }
    async fn edit_message(&self, c: &str, _: &str, _: &str) -> Result<(), ChannelError> {
        self.push("edit", c);
        Ok(())
    }
    async fn delete_message(&self, c: &str, _: &str) -> Result<(), ChannelError> {
        self.push("delete", c);
        Ok(())
    }
    async fn channel_guild(&self, c: &str) -> Result<Option<String>, ChannelError> {
        if c.starts_with("dm-") {
            return Ok(None);
        }
        match c.strip_prefix("c-") {
            Some(rest) => Ok(Some(rest.trim_end_matches("-t").to_owned())),
            None => Err(ChannelError::Other("unknown channel".into())),
        }
    }
}

#[derive(Default)]
struct Conn {
    closed: AtomicBool,
    updates: Mutex<Vec<(Vec<String>, Vec<String>)>>,
    left: Mutex<Vec<String>>,
    invalidated: Mutex<Vec<TenantId>>,
}

impl Conn {
    fn updates(&self) -> Vec<(Vec<String>, Vec<String>)> {
        self.updates.lock().unwrap().clone()
    }
    fn left(&self) -> Vec<String> {
        self.left.lock().unwrap().clone()
    }
}

struct Handle {
    conn: Arc<Conn>,
    api: Arc<dyn DiscordApi>,
}

impl BotConnection for Handle {
    fn shutdown(&self) {
        self.conn.closed.store(true, Ordering::SeqCst);
    }
    fn update_commands(&self, r: Vec<String>, c: Vec<String>) {
        self.conn.updates.lock().unwrap().push((r, c));
    }
    fn api(&self) -> Option<Arc<dyn DiscordApi>> {
        Some(self.api.clone())
    }
    fn leave_guild(&self, g: String) {
        self.conn.left.lock().unwrap().push(g);
    }
    fn invalidate_tenant(&self, t: TenantId) {
        self.conn.invalidated.lock().unwrap().push(t);
    }
}

struct OwnOpened {
    tenant: TenantId,
    guilds: Vec<String>,
    events: EventSink,
    conn: Arc<Conn>,
    debug: String,
}

struct SharedOpened {
    guilds: Vec<String>,
    events: EventSink,
    conn: Arc<Conn>,
    debug: String,
}

#[derive(Default)]
struct Connector {
    own: Mutex<Vec<OwnOpened>>,
    shared: Mutex<Vec<SharedOpened>>,
    log: Log,
}

impl BotConnector for Connector {
    fn connect(&self, s: BotSession) -> Box<dyn BotConnection> {
        let conn = Arc::new(Conn::default());
        let debug = format!("{s:?}");
        self.own.lock().unwrap().push(OwnOpened {
            tenant: s.tenant,
            guilds: s.allowed_guilds,
            events: s.events,
            conn: conn.clone(),
            debug,
        });
        Box::new(Handle {
            conn,
            api: Arc::new(Api {
                bot: "own",
                log: self.log.clone(),
            }),
        })
    }
    fn connect_shared(&self, s: SharedSession) -> Option<Box<dyn BotConnection>> {
        let conn = Arc::new(Conn::default());
        let debug = format!("{s:?}");
        self.shared.lock().unwrap().push(SharedOpened {
            guilds: s.claimed_guilds,
            events: s.events,
            conn: conn.clone(),
            debug,
        });
        Some(Box::new(Handle {
            conn,
            api: Arc::new(Api {
                bot: "shared",
                log: self.log.clone(),
            }),
        }))
    }
}

impl Connector {
    fn shared_n(&self) -> usize {
        self.shared.lock().unwrap().len()
    }
    fn shared_last(&self) -> (Vec<String>, EventSink, Arc<Conn>) {
        let l = self.shared.lock().unwrap();
        let o = l.last().expect("shared connection");
        (o.guilds.clone(), o.events.clone(), o.conn.clone())
    }
    fn own_last(&self, t: TenantId) -> Option<(Vec<String>, EventSink, Arc<Conn>)> {
        self.own
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|o| o.tenant == t)
            .map(|o| (o.guilds.clone(), o.events.clone(), o.conn.clone()))
    }
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
    fn clear_log(&self) {
        self.log.lock().unwrap().clear();
    }
}

// ----- world ----------------------------------------------------------------

struct World {
    store: Store,
    sup: BotSupervisor,
    connector: Arc<Connector>,
    resolver: StoreResolver,
    registrar: BotRegistrar,
    shared_bot_debug: String,
    /// `shared` mode tenants.
    a: TenantId,
    b: TenantId,
    /// `own` mode tenant (registered before start).
    o: TenantId,
}

async fn world_with(apps: Arc<Apps>, setup: &[(&str, char)]) -> World {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let a = op.create_tenant("A", "owner-a").await.unwrap().id;
    let b = op.create_tenant("B", "owner-b").await.unwrap().id;
    let o = op.create_tenant("O", "owner-o").await.unwrap().id;
    let base = mock_discord().await;
    let registrar = BotRegistrar::new(store.clone(), key())
        .with_api_base(base)
        .with_shared_application(Some(CONSOLE_APP.into()));
    registrar.register(o, OWN_TOKEN).await.unwrap();
    for (g, who) in setup {
        let t = if *who == 'a' { a } else { b };
        assert_eq!(
            store
                .tenant(t)
                .claim_guild(g, "G", "installer", 90, 20)
                .await
                .unwrap(),
            ClaimOutcome::Claimed
        );
    }
    let connector = Arc::new(Connector::default());
    let resolver = StoreResolver::new(store.operator());
    let bot = SharedBot {
        token: SecretString::new(SHARED_TOKEN),
        application_id: CONSOLE_APP.into(),
        applications: apps,
        claims: Arc::new(StoreSharedClaims::new(store.clone())),
        resolver: Arc::new(resolver.clone()),
    };
    let shared_bot_debug = format!("{bot:?}");
    let (sup, _task) = BotSupervisor::spawn_with_shared(
        Arc::new(StoreBotRegistry::new(store.clone(), key())),
        connector.clone(),
        SupervisorOptions {
            retry_base: RETRY,
            retry_max: RETRY * 4,
        },
        Some(bot),
    );
    sup.flush().await;
    World {
        store,
        sup,
        connector,
        resolver,
        registrar,
        shared_bot_debug,
        a,
        b,
        o,
    }
}

async fn world(setup: &[(&str, char)]) -> World {
    world_with(Apps::ok(CONSOLE_APP, INTENT), setup).await
}

impl World {
    async fn claim(&self, t: TenantId, g: &str) {
        assert_eq!(
            self.store
                .tenant(t)
                .claim_guild(g, "G", "installer", 90, 20)
                .await
                .unwrap(),
            ClaimOutcome::Claimed
        );
        self.sup.notify(SupervisorEvent::SharedGuildsChanged(t));
        self.sup.flush().await;
    }
    async fn release(&self, t: TenantId, g: &str) {
        assert!(self.store.tenant(t).release_guild(g).await.unwrap());
        self.sup.notify(SupervisorEvent::SharedGuildsChanged(t));
        self.sup.flush().await;
    }
    async fn claims_of(&self, t: TenantId) -> Vec<String> {
        self.store
            .tenant(t)
            .guild_claims()
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.guild_id)
            .collect()
    }
}

fn no_token(s: &str) {
    assert!(!s.contains(SHARED_TOKEN), "shared token leaked: {s}");
    assert!(!s.contains(OWN_TOKEN), "own token leaked: {s}");
}

// ----- start-up (D8) ---------------------------------------------------------

#[tokio::test]
async fn adv_startup_other_application_keeps_shared_off_and_own_on() {
    let w = world_with(Apps::ok("app-someone-else", INTENT), &[("ga", 'a')]).await;
    assert_eq!(w.connector.shared_n(), 0, "shared bot must not connect");
    let st = w.sup.shared_status().expect("configured");
    assert_eq!(st.state, BotConnectionState::Invalid);
    assert!(!w.sup.shared_available());
    assert!(!w.sup.uses_shared_bot(w.a));
    assert!(w.sup.api(w.a).is_none(), "no shared api when disabled");
    // own tenant connects as usual and keeps its own api.
    assert!(w.connector.own_last(w.o).is_some(), "own bot connected");
    assert!(w.sup.api(w.o).is_some());
    // never the token in debug views
    no_token(&w.shared_bot_debug);
    no_token(&format!("{st:?}"));
    no_token(&format!("{:?}", w.sup.status(w.o)));
    for o in w.connector.own.lock().unwrap().iter() {
        no_token(&o.debug);
    }
}

#[tokio::test]
async fn adv_startup_missing_intent_or_rejected_token_keep_shared_off() {
    let w = world_with(Apps::ok(CONSOLE_APP, 0), &[("ga", 'a')]).await;
    assert_eq!(w.connector.shared_n(), 0);
    assert_eq!(
        w.sup.shared_status().unwrap().state,
        BotConnectionState::IntentMissing
    );
    assert!(!w.sup.shared_available());
    assert!(w.sup.api(w.a).is_none());
    assert!(w.connector.own_last(w.o).is_some());

    let w = world_with(Apps::err(RestError::Unauthorized), &[("ga", 'a')]).await;
    assert_eq!(w.connector.shared_n(), 0);
    assert_eq!(
        w.sup.shared_status().unwrap().state,
        BotConnectionState::Invalid
    );
    assert!(!w.sup.shared_available());
    assert!(w.connector.own_last(w.o).is_some());
    // stays off: no retry
    tokio::time::sleep(RETRY * 6).await;
    w.sup.flush().await;
    assert_eq!(w.connector.shared_n(), 0);
}

#[tokio::test]
async fn adv_shared_session_debug_has_no_token() {
    let w = world(&[]).await;
    let l = w.connector.shared.lock().unwrap();
    assert_eq!(l.len(), 1);
    no_token(&l[0].debug);
}

// ----- commands -------------------------------------------------------------

#[tokio::test]
async fn adv_commands_follow_claims_exactly_and_unclaimed_guild_never_gets_any() {
    let w = world(&[("g2", 'b'), ("g1", 'a')]).await;
    let (guilds, events, conn) = w.connector.shared_last();
    assert_eq!(guilds, vec!["g1".to_owned(), "g2".to_owned()]);
    events.send(GatewayEvent::Ready {
        bot_user_id: "9".into(),
    });
    events.send(GatewayEvent::GuildCreate {
        guild_id: "g9".into(),
        name: "Stray".into(),
    });
    w.sup.flush().await;
    assert!(conn.updates().is_empty(), "unclaimed guild gets nothing");
    assert!(conn.left().is_empty(), "unclaimed guild is not left");

    w.claim(w.a, "g3").await;
    assert_eq!(conn.updates(), vec![(vec!["g3".to_owned()], vec![])]);

    w.release(w.a, "g1").await;
    assert_eq!(
        conn.updates().last().cloned(),
        Some((vec![], vec!["g1".to_owned()]))
    );
    assert_eq!(conn.left(), vec!["g1".to_owned()]);

    for (reg, _) in conn.updates() {
        assert!(!reg.contains(&"g9".to_owned()));
    }
    // leave_if_unclaimed must not touch a claimed guild.
    w.sup.leave_if_unclaimed("g2");
    w.sup.flush().await;
    assert_eq!(conn.left(), vec!["g1".to_owned()]);
}

#[tokio::test]
async fn adv_guild_moving_from_one_tenant_to_another_is_not_left() {
    let w = world(&[("g1", 'a')]).await;
    let (_, _, conn) = w.connector.shared_last();
    // A releases and B claims before the supervisor hears about it.
    assert!(w.store.tenant(w.a).release_guild("g1").await.unwrap());
    assert_eq!(
        w.store
            .tenant(w.b)
            .claim_guild("g1", "G", "x", 90, 20)
            .await
            .unwrap(),
        ClaimOutcome::Claimed
    );
    w.sup.notify(SupervisorEvent::SharedGuildsChanged(w.b));
    w.sup.flush().await;
    assert!(conn.left().is_empty(), "still claimed: must not leave");
    assert!(
        conn.updates()
            .iter()
            .all(|(_, clear)| !clear.contains(&"g1".to_owned())),
        "commands of a still claimed guild must not be cleared"
    );
    // (The old holder's per-tenant state is not invalidated, but routing
    // resolves every event fresh, so only the new holder is asserted.)
    let inv = conn.invalidated.lock().unwrap().clone();
    assert!(inv.contains(&w.b));
    assert_eq!(w.resolver.guild_tenant("g1").await, Some(w.b));
}

#[tokio::test]
async fn adv_release_while_offline_is_left_after_reconnect() {
    let w = world(&[("g1", 'a'), ("g2", 'a')]).await;
    let (_, events, first) = w.connector.shared_last();
    events.send(GatewayEvent::Closed(CloseReason::Other("net".into())));
    w.sup.flush().await;
    w.release(w.a, "g1").await;
    tokio::time::sleep(RETRY * 5).await;
    w.sup.flush().await;
    assert_eq!(w.connector.shared_n(), 2, "reconnected");
    let (guilds, _, second) = w.connector.shared_last();
    assert_eq!(guilds, vec!["g2".to_owned()]);
    assert!(first.left().is_empty());
    assert_eq!(second.left(), vec!["g1".to_owned()]);
}

#[tokio::test]
async fn adv_delete_while_offline_leaves_guilds_after_reconnect() {
    let w = world(&[("g1", 'a'), ("g2", 'b')]).await;
    let (_, events, _) = w.connector.shared_last();
    events.send(GatewayEvent::Closed(CloseReason::Other("net".into())));
    w.sup.flush().await;
    w.store.tenant(w.a).delete_tenant().await.unwrap();
    w.sup.notify(SupervisorEvent::Deleted(w.a));
    w.sup.flush().await;
    tokio::time::sleep(RETRY * 5).await;
    w.sup.flush().await;
    let (guilds, _, second) = w.connector.shared_last();
    assert_eq!(guilds, vec!["g2".to_owned()]);
    assert_eq!(second.left(), vec!["g1".to_owned()]);
}

/// Design D5: "刪除前先取得清單". A claim the supervisor has not yet heard
/// about (the SharedGuildsChanged of a just-finished install still queued
/// behind the deletion) must still be left.
#[tokio::test]
async fn adv_delete_leaves_a_guild_claimed_but_not_yet_synced() {
    let w = world(&[("g1", 'a')]).await;
    let (_, _, conn) = w.connector.shared_last();
    assert_eq!(
        w.store
            .tenant(w.a)
            .claim_guild("g7", "G", "x", 90, 20)
            .await
            .unwrap(),
        ClaimOutcome::Claimed
    );
    // no SharedGuildsChanged yet
    w.store.tenant(w.a).delete_tenant().await.unwrap();
    w.sup.notify(SupervisorEvent::Deleted(w.a));
    w.sup.notify(SupervisorEvent::SharedGuildsChanged(w.a));
    w.sup.flush().await;
    let mut left = conn.left();
    left.sort();
    assert_eq!(left, vec!["g1".to_owned(), "g7".to_owned()]);
}

/// Same as above but realistic: the install (claim) completes while the
/// shared bot is reconnecting, and the tenant is deleted before it is back.
#[tokio::test]
async fn adv_delete_while_offline_leaves_a_guild_claimed_while_offline() {
    let w = world(&[("g1", 'a')]).await;
    let (_, events, _) = w.connector.shared_last();
    events.send(GatewayEvent::Closed(CloseReason::Other("net".into())));
    w.sup.flush().await;
    w.claim(w.a, "g7").await; // notified while offline
    w.store.tenant(w.a).delete_tenant().await.unwrap();
    w.sup.notify(SupervisorEvent::Deleted(w.a));
    w.sup.flush().await;
    tokio::time::sleep(RETRY * 5).await;
    w.sup.flush().await;
    assert_eq!(w.connector.shared_n(), 2);
    let (_, _, second) = w.connector.shared_last();
    let mut left = second.left();
    left.sort();
    assert_eq!(left, vec!["g1".to_owned(), "g7".to_owned()]);
}

// ----- GUILD_DELETE -----------------------------------------------------------

#[tokio::test]
async fn adv_kicked_releases_claim_records_event_and_guild_is_reclaimable() {
    let w = world(&[("g1", 'a'), ("g2", 'b')]).await;
    let (_, events, conn) = w.connector.shared_last();
    events.send(GatewayEvent::Ready {
        bot_user_id: "9".into(),
    });
    events.send(GatewayEvent::GuildCreate {
        guild_id: "g1".into(),
        name: "One".into(),
    });
    events.send(GatewayEvent::GuildDelete {
        guild_id: "g1".into(),
    });
    w.sup.flush().await;
    assert!(w.claims_of(w.a).await.is_empty());
    assert_eq!(w.claims_of(w.b).await, vec!["g2"], "other tenant untouched");
    assert_eq!(w.resolver.guild_tenant("g1").await, None);
    assert!(w.sup.shared_guilds().iter().all(|g| g.id != "g1"));
    assert!(conn.left().is_empty(), "already gone, not left again");
    let ev = w
        .store
        .security_events()
        .query(&SecurityEventFilter {
            kind: Some(SecurityEventKind::GuildRemoved),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].tenant, Some(w.a));
    assert_eq!(ev[0].subject.as_deref(), Some("g1"));
    assert_eq!(ev[0].actor_user_id, None, "no actor");
    // B can now claim it, and gets commands there.
    w.claim(w.b, "g1").await;
    assert_eq!(w.resolver.guild_tenant("g1").await, Some(w.b));
    assert_eq!(
        conn.updates().last().cloned(),
        Some((vec!["g1".to_owned()], vec![]))
    );
}

/// A GUILD_DELETE arriving on a connection that has since been replaced
/// (late event) must not release a claim.
#[tokio::test]
async fn adv_guild_delete_from_a_stale_connection_keeps_the_claim() {
    let w = world(&[("g1", 'a')]).await;
    let (_, old, _) = w.connector.shared_last();
    old.send(GatewayEvent::Closed(CloseReason::Other("net".into())));
    w.sup.flush().await;
    tokio::time::sleep(RETRY * 5).await;
    w.sup.flush().await;
    assert_eq!(w.connector.shared_n(), 2);
    old.send(GatewayEvent::GuildDelete {
        guild_id: "g1".into(),
    });
    w.sup.flush().await;
    assert_eq!(w.claims_of(w.a).await, vec!["g1"]);
}

// ----- api(tenant) ------------------------------------------------------------

#[tokio::test]
async fn adv_api_by_mode_and_no_fallback_for_offline_own_bot() {
    let w = world(&[("ga", 'a')]).await;
    assert!(w.sup.uses_shared_bot(w.a));
    assert!(!w.sup.uses_shared_bot(w.o));
    w.sup
        .api(w.o)
        .unwrap()
        .send_message("c-x", "hi")
        .await
        .unwrap();
    w.sup
        .api(w.a)
        .unwrap()
        .send_message("c-ga", "hi")
        .await
        .unwrap();
    assert_eq!(
        w.connector.log(),
        vec!["own send c-x".to_owned(), "shared send c-ga".to_owned()]
    );
    // own bot rejected by Discord -> offline -> None, never the shared bot
    let (_, events, _) = w.connector.own_last(w.o).unwrap();
    events.send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
    w.sup.flush().await;
    assert!(w.sup.api(w.o).is_none());
    assert!(!w.sup.uses_shared_bot(w.o));
    // own tenant suspended: also None
    w.store.operator().suspend(w.o).await.unwrap();
    w.sup.notify(SupervisorEvent::Suspended(w.o));
    w.sup.flush().await;
    assert!(w.sup.api(w.o).is_none());
    // shared bot goes off (Discord rejects it) -> shared tenants get None
    let (_, sev, _) = w.connector.shared_last();
    sev.send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
    w.sup.flush().await;
    assert!(w.sup.api(w.a).is_none());
    assert!(!w.sup.shared_available());
}

// ----- outbound guard ---------------------------------------------------------

fn card() -> ProposalCard {
    ProposalCard {
        title: "t".into(),
        description: "d".into(),
        color: 0,
        fields: vec![],
        footer: String::new(),
        buttons: vec![],
    }
}

async fn all_ops_refused(api: &Arc<dyn DiscordApi>, c: &str) {
    assert!(api.send_message(c, "x").await.is_err(), "send {c}");
    assert!(api.reply(c, "m", "x").await.is_err(), "reply {c}");
    assert!(api.broadcast_typing(c).await.is_err(), "typing {c}");
    assert!(api.placement(c).await.is_err(), "placement {c}");
    assert!(api.create_thread(c, "n").await.is_err(), "thread {c}");
    assert!(
        api.create_thread_from_message(c, "m", "n").await.is_err(),
        "thread from msg {c}"
    );
    assert!(api.send_card(c, &card()).await.is_err(), "card {c}");
    assert!(
        api.edit_card(c, "m", &card()).await.is_err(),
        "edit_card {c}"
    );
    assert!(api.create_reaction(c, "m", "x").await.is_err(), "react {c}");
    assert!(
        api.delete_own_reaction(c, "m", "x").await.is_err(),
        "unreact {c}"
    );
    assert!(api.send_message_id(c, "x").await.is_err(), "send_id {c}");
    assert!(api.edit_message(c, "m", "x").await.is_err(), "edit {c}");
    assert!(api.delete_message(c, "m").await.is_err(), "delete {c}");
}

#[tokio::test]
async fn adv_outbound_guard_confines_shared_tenants() {
    let w = world(&[("ga", 'a'), ("gb", 'b')]).await;
    let api_a = w.sup.api(w.a).unwrap();
    let api_b = w.sup.api(w.b).unwrap();
    // A's leftover binding in B's guild, or an unclaimed guild: every op refused.
    all_ops_refused(&api_a, "c-gb").await;
    all_ops_refused(&api_a, "c-gx").await;
    // also a guild held by the own-mode tenant's allowed list
    w.store.tenant(w.o).allow_guild("go").await.unwrap();
    all_ops_refused(&api_a, "c-go").await;
    assert!(w.connector.log().is_empty(), "nothing reached Discord");
    // DM allowed; own guild allowed; B to its own guild allowed.
    let dm = api_a.open_dm("42").await.unwrap();
    api_a.send_message(&dm, "dm").await.unwrap();
    api_a.send_message("c-ga", "ok").await.unwrap();
    api_b.send_message("c-gb", "ok").await.unwrap();
    assert_eq!(
        w.connector.log(),
        vec![
            "shared send dm-42".to_owned(),
            "shared send c-ga".to_owned(),
            "shared send c-gb".to_owned(),
        ]
    );
}

#[tokio::test]
async fn adv_outbound_guard_rechecks_after_release_reclaim_and_suspension() {
    let w = world(&[("ga", 'a')]).await;
    let api_a = w.sup.api(w.a).unwrap();
    let thread = api_a.create_thread("c-ga", "t").await.unwrap();
    api_a.send_message(&thread, "in thread").await.unwrap();
    w.connector.clear_log();

    // A suspended: its own guild is out of reach too.
    w.store.operator().suspend(w.a).await.unwrap();
    w.sup.notify(SupervisorEvent::Suspended(w.a));
    w.sup.flush().await;
    assert!(api_a.send_message("c-ga", "x").await.is_err());
    if let Some(api) = w.sup.api(w.a) {
        assert!(api.send_message(&thread, "x").await.is_err());
    }
    w.store.operator().resume(w.a).await.unwrap();
    w.sup.notify(SupervisorEvent::Resumed(w.a));
    w.sup.flush().await;
    assert!(w.connector.log().is_empty());

    // A releases ga, B claims it: A's cached thread / channel are refused
    // (old-binding scenario), B can post there.
    w.release(w.a, "ga").await;
    w.claim(w.b, "ga").await;
    let api_a2 = w.sup.api(w.a).unwrap();
    for api in [&api_a, &api_a2] {
        assert!(api.send_message(&thread, "leak").await.is_err());
        assert!(api.send_message("c-ga", "leak").await.is_err());
    }
    w.sup
        .api(w.b)
        .unwrap()
        .send_message(&thread, "ok")
        .await
        .unwrap();
    assert_eq!(w.connector.log(), vec![format!("shared send {thread}")]);
}

#[tokio::test]
async fn adv_unknown_channel_lookup_failure_sends_nothing() {
    let w = world(&[("ga", 'a')]).await;
    let api = w.sup.api(w.a).unwrap();
    assert!(api.send_message("weird-123", "x").await.is_err());
    assert!(w.connector.log().is_empty());
}

// ----- lifecycle (2.8) -----------------------------------------------------------

#[tokio::test]
async fn adv_suspend_shared_tenant_keeps_claims_and_resume_restores() {
    let w = world(&[("ga", 'a'), ("gb", 'b')]).await;
    let (_, _, conn) = w.connector.shared_last();
    w.store.operator().suspend(w.a).await.unwrap();
    w.sup.notify(SupervisorEvent::Suspended(w.a));
    w.sup.flush().await;
    assert_eq!(w.resolver.guild_tenant("ga").await, None, "events ignored");
    assert_eq!(w.resolver.guild_tenant("gb").await, Some(w.b));
    assert_eq!(w.claims_of(w.a).await, vec!["ga"]);
    assert!(conn.left().is_empty());
    assert!(conn.updates().is_empty(), "commands not touched");
    assert!(conn.invalidated.lock().unwrap().contains(&w.a));
    // Suspended tenant cannot be claimed against either: guild still taken.
    assert_eq!(
        w.store
            .tenant(w.b)
            .claim_guild("ga", "G", "x", 90, 20)
            .await
            .unwrap(),
        ClaimOutcome::TakenByOther
    );
    w.store.operator().resume(w.a).await.unwrap();
    w.sup.notify(SupervisorEvent::Resumed(w.a));
    w.sup.flush().await;
    assert_eq!(w.resolver.guild_tenant("ga").await, Some(w.a));
    assert_eq!(w.connector.shared_n(), 1, "no reconnect");
}

#[tokio::test]
async fn adv_delete_shared_tenant_leaves_and_frees_guilds() {
    let w = world(&[("ga", 'a'), ("ga2", 'a'), ("gb", 'b')]).await;
    let (_, _, conn) = w.connector.shared_last();
    w.store.tenant(w.a).delete_tenant().await.unwrap();
    w.sup.notify(SupervisorEvent::Deleted(w.a));
    w.sup.flush().await;
    let mut left = conn.left();
    left.sort();
    assert_eq!(left, vec!["ga".to_owned(), "ga2".to_owned()]);
    assert!(!left.contains(&"gb".to_owned()));
    let cleared: Vec<String> = conn.updates().into_iter().flat_map(|(_, c)| c).collect();
    assert!(cleared.contains(&"ga".to_owned()) && cleared.contains(&"ga2".to_owned()));
    w.claim(w.b, "ga").await;
    assert_eq!(w.resolver.guild_tenant("ga").await, Some(w.b));
}

#[tokio::test]
async fn adv_registering_the_shared_bot_token_is_refused_like_a_taken_bot() {
    let w = world(&[("ga", 'a')]).await;
    let (_, _, conn) = w.connector.shared_last();
    let shared_err = w.registrar.register(w.a, SHARED_TOKEN).await.unwrap_err();
    // a genuinely taken bot: O already has OWN_TOKEN
    let taken_err = w.registrar.register(w.b, OWN_TOKEN).await.unwrap_err();
    assert_eq!(shared_err, taken_err, "indistinguishable errors");
    assert_eq!(shared_err, RegisterError::AlreadyRegistered);
    assert_eq!(shared_err.to_string(), taken_err.to_string());
    assert!(w.store.tenant(w.a).bot().await.unwrap().is_none());
    assert_eq!(
        w.store.tenant(w.a).bot_mode().await.unwrap(),
        BotMode::Shared
    );
    assert_eq!(w.claims_of(w.a).await, vec!["ga"]);
    assert!(w.store.tenant(w.a).guilds().await.unwrap().is_empty());
    // Even an own-mode tenant replacing its bot with the shared token.
    let e = w.registrar.register(w.o, SHARED_TOKEN).await.unwrap_err();
    assert_eq!(e, RegisterError::AlreadyRegistered);
    w.sup.flush().await;
    assert!(conn.left().is_empty());
    assert!(w.sup.uses_shared_bot(w.a));
}

#[tokio::test]
async fn adv_shared_to_own_moves_claims_and_shared_bot_leaves() {
    let w = world(&[("ga", 'a'), ("ga2", 'a'), ("gb", 'b')]).await;
    let (_, _, conn) = w.connector.shared_last();
    // O frees its bot so A can register that one.
    assert!(w.store.tenant(w.o).remove_bot().await.unwrap());
    w.sup.notify(SupervisorEvent::BotChanged(w.o));
    w.sup.flush().await;

    let reg = w.registrar.register(w.a, OWN_TOKEN).await.unwrap();
    let mut rel = reg.released_guilds.clone();
    rel.sort();
    assert_eq!(rel, vec!["ga".to_owned(), "ga2".to_owned()]);
    // immediately (before the supervisor reacts) the resolver ignores ga
    assert_eq!(w.resolver.guild_tenant("ga").await, None);
    w.sup.notify(SupervisorEvent::BotChanged(w.a));
    w.sup.flush().await;
    let mut allowed = w.store.tenant(w.a).guilds().await.unwrap();
    allowed.sort();
    assert_eq!(allowed, vec!["ga".to_owned(), "ga2".to_owned()]);
    assert!(w.claims_of(w.a).await.is_empty());
    let mut left = conn.left();
    left.sort();
    assert_eq!(left, vec!["ga".to_owned(), "ga2".to_owned()]);
    assert_eq!(w.claims_of(w.b).await, vec!["gb"]);
    let (g, _, _) = w.connector.own_last(w.a).expect("A's own bot connects");
    let mut g = g;
    g.sort();
    assert_eq!(g, vec!["ga".to_owned(), "ga2".to_owned()]);
    assert!(!w.sup.uses_shared_bot(w.a));
    // A's api is its own bot now.
    w.connector.clear_log();
    w.sup
        .api(w.a)
        .unwrap()
        .send_message("c-ga", "x")
        .await
        .unwrap();
    assert_eq!(w.connector.log(), vec!["own send c-ga".to_owned()]);
}

#[tokio::test]
async fn adv_own_to_shared_creates_no_claims() {
    let w = world(&[]).await;
    w.store.tenant(w.o).allow_guild("go").await.unwrap();
    let (_, _, conn) = w.connector.shared_last();
    let (_, _, own) = w.connector.own_last(w.o).unwrap();
    assert!(w.store.tenant(w.o).remove_bot().await.unwrap());
    w.sup.notify(SupervisorEvent::BotChanged(w.o));
    w.sup.flush().await;
    assert!(own.closed.load(Ordering::SeqCst));
    assert_eq!(
        w.store.tenant(w.o).bot_mode().await.unwrap(),
        BotMode::Shared
    );
    assert!(w.claims_of(w.o).await.is_empty());
    assert_eq!(w.resolver.guild_tenant("go").await, None);
    assert!(conn.updates().is_empty(), "no commands for allowed guilds");
    // and the shared api cannot reach the formerly allowed guild
    let api = w.sup.api(w.o).expect("shared api");
    assert!(api.send_message("c-go", "x").await.is_err());
}

// ----- capacity (store side) -----------------------------------------------------

#[tokio::test]
async fn adv_capacity_counts_all_claims_and_frees_on_release() {
    let w = world(&[]).await;
    let ts = |t| w.store.tenant(t);
    assert_eq!(
        ts(w.a).claim_guild("1", "G", "x", 2, 20).await.unwrap(),
        ClaimOutcome::Claimed
    );
    assert_eq!(
        ts(w.a).claim_guild("2", "G", "x", 2, 20).await.unwrap(),
        ClaimOutcome::Claimed
    );
    // suspended tenant's claims still count
    w.store.operator().suspend(w.a).await.unwrap();
    assert_eq!(
        ts(w.b).claim_guild("3", "G", "x", 2, 20).await.unwrap(),
        ClaimOutcome::Capacity
    );
    assert!(ts(w.b).guild_claims().await.unwrap().is_empty());
    // re-installing a held guild at capacity is not a capacity error
    assert_eq!(
        ts(w.a).claim_guild("1", "G", "x", 2, 20).await.unwrap(),
        ClaimOutcome::AlreadyOwned
    );
    assert_eq!(
        ts(w.b).claim_guild("1", "G", "x", 2, 20).await.unwrap(),
        ClaimOutcome::TakenByOther
    );
    w.store.operator().resume(w.a).await.unwrap();
    assert!(ts(w.a).release_guild("2").await.unwrap());
    assert_eq!(
        ts(w.b).claim_guild("3", "G", "x", 2, 20).await.unwrap(),
        ClaimOutcome::Claimed
    );
    // per-tenant limit
    assert_eq!(
        ts(w.b).claim_guild("4", "G", "x", 90, 1).await.unwrap(),
        ClaimOutcome::TenantLimit
    );
    assert_eq!(w.store.operator().claim_count().await.unwrap(), 2);
}
