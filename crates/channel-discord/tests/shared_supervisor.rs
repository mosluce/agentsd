//! shared-discord-bot 2.6 / 2.7: the supervisor's shared-bot connection
//! with fake connector, application check and claims — the start-up check
//! (a token of another application keeps the shared bot off while `own`
//! bots connect), command sync on claim / release, leaving released
//! guilds, GUILD_DELETE releasing the claim, back-off on disconnect, and
//! `api(tenant)` by mode.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_discord::api::ChannelPlacement;
use agents_channel_discord::{
    BackendError, BotApplications, BotConnection, BotConnectionState, BotConnector, BotRecord,
    BotRegistry, BotSession, BotSupervisor, CloseReason, ConnectionReport, CurrentApplication,
    DiscordApi, EventSink, GatewayEvent, RestError, SharedBot, SharedClaims, SharedSession,
    StaticResolver, StoreConnectionStates, SupervisorEvent, SupervisorOptions,
};
use agents_core::channel::ChannelError;
use agents_core::{TenantId, TenantStatus};
use agents_store::{BotStatus, ConnectionStatus, SHARED_CONNECTION, SecretString, Store};
use async_trait::async_trait;

const CONSOLE_APP: &str = "app-console";
const SHARED_TOKEN: &str = "shared-token";
const RETRY: Duration = Duration::from_millis(20);
/// Message Content Intent (limited).
const INTENT: u64 = 1 << 19;

// ----- fakes -------------------------------------------------------------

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

/// Answers `GET /applications/@me` with a programmable result.
struct Apps {
    answer: Mutex<Result<CurrentApplication, RestError>>,
    calls: Mutex<Vec<String>>,
}

impl Apps {
    fn new(answer: Result<CurrentApplication, RestError>) -> Arc<Self> {
        Arc::new(Self {
            answer: Mutex::new(answer),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn ok(id: &str, flags: u64) -> Arc<Self> {
        Self::new(Ok(CurrentApplication {
            id: id.into(),
            flags,
        }))
    }
}

#[async_trait]
impl BotApplications for Apps {
    async fn current_application(
        &self,
        token: &SecretString,
    ) -> Result<CurrentApplication, RestError> {
        self.calls.lock().unwrap().push(token.expose().to_owned());
        self.answer.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct Claims {
    claims: Mutex<Vec<(String, TenantId)>>,
    removed: Mutex<Vec<String>>,
    /// Departures as the store records them (not on `guild_removed`).
    departures: Mutex<Vec<String>>,
}

impl Claims {
    fn set(&self, claims: &[(&str, TenantId)]) {
        let mut held = self.claims.lock().unwrap();
        // Like the store's trigger: every dropped claim is a departure.
        let mut departures = self.departures.lock().unwrap();
        for (g, _) in held.iter() {
            if !claims.iter().any(|(c, _)| c == g) && !departures.contains(g) {
                departures.push(g.clone());
            }
        }
        *held = claims.iter().map(|(g, t)| ((*g).into(), *t)).collect();
    }
}

#[async_trait]
impl SharedClaims for Claims {
    async fn claims(&self) -> Result<Vec<(String, TenantId)>, BackendError> {
        Ok(self.claims.lock().unwrap().clone())
    }
    async fn guild_removed(&self, guild_id: &str) -> Result<Option<TenantId>, BackendError> {
        self.removed.lock().unwrap().push(guild_id.into());
        let mut claims = self.claims.lock().unwrap();
        let held = claims.iter().find(|(g, _)| g == guild_id).map(|(_, t)| *t);
        claims.retain(|(g, _)| g != guild_id);
        Ok(held)
    }
    async fn claimed_by(&self, guild_id: &str) -> Result<Option<TenantId>, BackendError> {
        Ok(self
            .claims
            .lock()
            .unwrap()
            .iter()
            .find(|(g, _)| g == guild_id)
            .map(|(_, t)| *t))
    }
    async fn pending_departures(&self) -> Result<Vec<String>, BackendError> {
        let claims = self.claims.lock().unwrap();
        let mut departures = self.departures.lock().unwrap();
        departures.retain(|d| !claims.iter().any(|(g, _)| g == d));
        Ok(departures.clone())
    }
    async fn clear_departures(&self, guild_ids: &[String]) -> Result<(), BackendError> {
        self.departures
            .lock()
            .unwrap()
            .retain(|d| !guild_ids.contains(d));
        Ok(())
    }
}

/// Channels `c-<guild>` are in `<guild>`; records sends as `(api, channel)`.
struct Api {
    name: &'static str,
    sent: Arc<Mutex<Vec<(String, String)>>>,
}

#[async_trait]
impl DiscordApi for Api {
    async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        c: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        Ok(format!("{c}-t"))
    }
    async fn create_thread(&self, c: &str, _: &str) -> Result<String, ChannelError> {
        Ok(format!("{c}-t"))
    }
    async fn send_message(&self, c: &str, _: &str) -> Result<(), ChannelError> {
        self.sent.lock().unwrap().push((self.name.into(), c.into()));
        Ok(())
    }
    async fn reply(&self, _: &str, _: &str, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn channel_guild(&self, c: &str) -> Result<Option<String>, ChannelError> {
        Ok(c.strip_prefix("c-").map(str::to_owned))
    }
}

#[derive(Default)]
struct Conn {
    closed: AtomicBool,
    updates: Mutex<Vec<(Vec<String>, Vec<String>)>>,
    left: Mutex<Vec<String>>,
    invalidated: Mutex<Vec<TenantId>>,
}

struct Handle {
    conn: Arc<Conn>,
    api: Arc<dyn DiscordApi>,
}

impl BotConnection for Handle {
    fn shutdown(&self) {
        self.conn.closed.store(true, Ordering::SeqCst);
    }
    fn update_commands(&self, register: Vec<String>, clear: Vec<String>) {
        self.conn.updates.lock().unwrap().push((register, clear));
    }
    fn api(&self) -> Option<Arc<dyn DiscordApi>> {
        Some(self.api.clone())
    }
    fn leave_guild(&self, guild_id: String) {
        self.conn.left.lock().unwrap().push(guild_id);
    }
    fn invalidate_tenant(&self, tenant: TenantId) {
        self.conn.invalidated.lock().unwrap().push(tenant);
    }
}

struct SharedOpened {
    token: String,
    guilds: Vec<String>,
    events: EventSink,
    conn: Arc<Conn>,
}

#[derive(Default)]
struct Connector {
    own: Mutex<Vec<(TenantId, EventSink, Arc<Conn>)>>,
    shared: Mutex<Vec<SharedOpened>>,
    sent: Arc<Mutex<Vec<(String, String)>>>,
}

impl Connector {
    fn shared_count(&self) -> usize {
        self.shared.lock().unwrap().len()
    }

    fn shared_latest(&self) -> (Vec<String>, EventSink, Arc<Conn>) {
        let list = self.shared.lock().unwrap();
        let o = list.last().expect("a shared connection");
        (o.guilds.clone(), o.events.clone(), o.conn.clone())
    }

    fn own_count(&self, t: TenantId) -> usize {
        self.own
            .lock()
            .unwrap()
            .iter()
            .filter(|(o, _, _)| *o == t)
            .count()
    }

    fn sent(&self) -> Vec<(String, String)> {
        self.sent.lock().unwrap().clone()
    }
}

impl BotConnector for Connector {
    fn connect(&self, session: BotSession) -> Box<dyn BotConnection> {
        let conn = Arc::new(Conn::default());
        self.own
            .lock()
            .unwrap()
            .push((session.tenant, session.events, conn.clone()));
        Box::new(Handle {
            conn,
            api: Arc::new(Api {
                name: "own",
                sent: self.sent.clone(),
            }),
        })
    }

    fn connect_shared(&self, session: SharedSession) -> Option<Box<dyn BotConnection>> {
        let conn = Arc::new(Conn::default());
        self.shared.lock().unwrap().push(SharedOpened {
            token: session.token.expose().to_owned(),
            guilds: session.claimed_guilds,
            events: session.events,
            conn: conn.clone(),
        });
        Some(Box::new(Handle {
            conn,
            api: Arc::new(Api {
                name: "shared",
                sent: self.sent.clone(),
            }),
        }))
    }
}

struct World {
    sup: BotSupervisor,
    registry: Arc<Registry>,
    connector: Arc<Connector>,
    claims: Arc<Claims>,
    resolver: Arc<StaticResolver>,
}

fn start(apps: Arc<Apps>, setup: impl FnOnce(&Registry, &Claims, &StaticResolver)) -> World {
    let registry = Arc::new(Registry::default());
    let connector = Arc::new(Connector::default());
    let claims = Arc::new(Claims::default());
    let resolver = Arc::new(StaticResolver::new());
    setup(&registry, &claims, &resolver);
    let (sup, _task) = BotSupervisor::spawn_with_shared(
        registry.clone(),
        connector.clone(),
        SupervisorOptions {
            retry_base: RETRY,
            retry_max: RETRY * 4,
        },
        Some(SharedBot {
            token: SecretString::new(SHARED_TOKEN),
            application_id: CONSOLE_APP.into(),
            applications: apps,
            claims: claims.clone(),
            resolver: resolver.clone(),
        }),
    );
    World {
        sup,
        registry,
        connector,
        claims,
        resolver,
    }
}

fn ready() -> GatewayEvent {
    GatewayEvent::Ready {
        bot_user_id: "9".into(),
    }
}

fn shared_state(w: &World) -> BotConnectionState {
    w.sup.shared_status().expect("shared bot configured").state
}

// ----- start-up check (D8) -------------------------------------------------

/// Scenario "token 屬於其他 application".
#[tokio::test]
async fn token_of_another_application_keeps_the_shared_bot_off_but_own_bots_connect() {
    let own = TenantId::random();
    let w = start(Apps::ok("app-other", INTENT), |r, _, _| {
        r.bots.lock().unwrap().insert(own, "own-token".into());
    });
    w.sup.flush().await;
    assert_eq!(w.connector.shared_count(), 0, "shared bot not started");
    assert_eq!(shared_state(&w), BotConnectionState::Invalid);
    assert!(!w.sup.shared_available());
    assert_eq!(w.connector.own_count(own), 1, "own bot connects as usual");
    // No shared api for anyone.
    assert!(w.sup.api(TenantId::random()).is_none());
    assert!(w.sup.api(own).is_some());
}

#[tokio::test]
async fn rejected_token_or_missing_intent_keep_the_shared_bot_off() {
    let w = start(Apps::new(Err(RestError::Unauthorized)), |_, _, _| {});
    w.sup.flush().await;
    assert_eq!(w.connector.shared_count(), 0);
    assert_eq!(shared_state(&w), BotConnectionState::Invalid);

    let w = start(Apps::ok(CONSOLE_APP, 1 << 23), |_, _, _| {});
    w.sup.flush().await;
    assert_eq!(w.connector.shared_count(), 0);
    assert_eq!(shared_state(&w), BotConnectionState::IntentMissing);
}

#[tokio::test]
async fn unreachable_discord_at_start_is_retried() {
    let apps = Apps::new(Err(RestError::Unavailable));
    let w = start(apps.clone(), |_, _, _| {});
    w.sup.flush().await;
    assert_eq!(w.connector.shared_count(), 0);
    assert_eq!(shared_state(&w), BotConnectionState::Connecting);
    *apps.answer.lock().unwrap() = Ok(CurrentApplication {
        id: CONSOLE_APP.into(),
        flags: INTENT,
    });
    tokio::time::sleep(RETRY * 4).await;
    w.sup.flush().await;
    assert_eq!(w.connector.shared_count(), 1, "connected after the retry");
    assert!(apps.calls.lock().unwrap().len() >= 2);
    assert!(
        apps.calls.lock().unwrap().iter().all(|t| t == SHARED_TOKEN),
        "the check uses the shared token"
    );
}

#[tokio::test]
async fn no_shared_bot_configured_means_no_status_and_no_shared_api() {
    let (sup, _task) = BotSupervisor::spawn(
        Arc::new(Registry::default()),
        Arc::new(Connector::default()),
        SupervisorOptions::default(),
    );
    sup.flush().await;
    assert!(sup.shared_status().is_none());
    assert!(sup.shared_guilds().is_empty());
    assert!(sup.api(TenantId::random()).is_none());
}

// ----- connection, presence, back-off ---------------------------------------

#[tokio::test]
async fn shared_bot_connects_with_the_claimed_guilds_and_tracks_presence() {
    let a = TenantId::random();
    let w = start(Apps::ok(CONSOLE_APP, INTENT), |_, c, _| {
        c.set(&[("g2", a), ("g1", a)]);
    });
    w.sup.flush().await;
    {
        let opened = w.connector.shared.lock().unwrap();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].token, SHARED_TOKEN);
        assert_eq!(opened[0].guilds, vec!["g1".to_owned(), "g2".to_owned()]);
    }
    assert_eq!(shared_state(&w), BotConnectionState::Connecting);
    assert!(w.sup.shared_available());

    let (_, events, _) = w.connector.shared_latest();
    events.send(ready());
    for (id, name) in [("g1", "One"), ("g9", "Unclaimed")] {
        events.send(GatewayEvent::GuildCreate {
            guild_id: id.into(),
            name: name.into(),
        });
    }
    w.sup.flush().await;
    let status = w.sup.shared_status().unwrap();
    assert_eq!(status.state, BotConnectionState::Connected);
    assert!(status.connected_at.is_some());
    let ids: Vec<String> = w.sup.shared_guilds().into_iter().map(|g| g.id).collect();
    assert_eq!(
        ids,
        vec!["g1", "g9"],
        "unclaimed guilds are listed, not left"
    );
    assert!(
        w.connector
            .shared_latest()
            .2
            .left
            .lock()
            .unwrap()
            .is_empty()
    );
}

/// Scenario "共用 bot 斷線": back-off retry, own connections untouched.
#[tokio::test]
async fn disconnect_is_retried_with_back_off_and_own_bots_are_untouched() {
    let own = TenantId::random();
    let w = start(Apps::ok(CONSOLE_APP, INTENT), |r, _, _| {
        r.bots.lock().unwrap().insert(own, "own-token".into());
    });
    w.sup.flush().await;
    let (_, events, first) = w.connector.shared_latest();
    events.send(ready());
    events.send(GatewayEvent::Closed(CloseReason::Other("network".into())));
    w.sup.flush().await;
    assert!(first.closed.load(Ordering::SeqCst));
    assert_eq!(shared_state(&w), BotConnectionState::Connecting);
    tokio::time::sleep(RETRY * 4).await;
    w.sup.flush().await;
    assert_eq!(w.connector.shared_count(), 2, "reconnected after back-off");
    // Late events of the old connection are ignored.
    events.send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
    w.sup.flush().await;
    assert_eq!(shared_state(&w), BotConnectionState::Connecting);
    assert_eq!(w.connector.own_count(own), 1);
    let own_conn = w.connector.own.lock().unwrap()[0].2.clone();
    assert!(!own_conn.closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn gateway_rejection_turns_the_shared_bot_off_without_retry() {
    let w = start(Apps::ok(CONSOLE_APP, INTENT), |_, _, _| {});
    w.sup.flush().await;
    let (_, events, _) = w.connector.shared_latest();
    events.send(GatewayEvent::Closed(CloseReason::DisallowedIntents));
    w.sup.flush().await;
    assert_eq!(shared_state(&w), BotConnectionState::IntentMissing);
    tokio::time::sleep(RETRY * 6).await;
    w.sup.flush().await;
    assert_eq!(w.connector.shared_count(), 1);
    assert!(!w.sup.shared_available());
    assert!(w.sup.api(TenantId::random()).is_none());
}

// ----- claims ---------------------------------------------------------------

/// Scenarios "認領後出現指令" / "釋放 guild": commands follow the claims at
/// once, a released guild is left, no reconnect.
#[tokio::test]
async fn claim_and_release_update_commands_and_release_leaves_the_guild() {
    let (a, b) = (TenantId::random(), TenantId::random());
    let w = start(Apps::ok(CONSOLE_APP, INTENT), |_, c, _| {
        c.set(&[("g1", a)]);
    });
    w.sup.flush().await;
    let (_, events, conn) = w.connector.shared_latest();
    events.send(ready());

    w.claims.set(&[("g1", a), ("g2", b)]);
    w.sup.notify(SupervisorEvent::SharedGuildsChanged(b));
    w.sup.flush().await;
    assert_eq!(
        conn.updates.lock().unwrap().clone(),
        vec![(vec!["g2".to_owned()], vec![])],
        "only the new guild is registered"
    );
    assert!(conn.invalidated.lock().unwrap().contains(&b));

    w.claims.set(&[("g2", b)]);
    w.sup.notify(SupervisorEvent::SharedGuildsChanged(a));
    w.sup.flush().await;
    assert_eq!(
        conn.updates.lock().unwrap().last().cloned(),
        Some((vec![], vec!["g1".to_owned()]))
    );
    assert_eq!(*conn.left.lock().unwrap(), vec!["g1".to_owned()]);

    // Nothing changed: no command traffic.
    let n = conn.updates.lock().unwrap().len();
    w.sup.notify(SupervisorEvent::SharedGuildsChanged(b));
    w.sup.flush().await;
    assert_eq!(conn.updates.lock().unwrap().len(), n);
    assert!(!conn.closed.load(Ordering::SeqCst), "no reconnect needed");
    assert_eq!(w.connector.shared_count(), 1);
}

/// Scenario "bot 被踢出 guild".
#[tokio::test]
async fn removal_from_a_guild_deletes_its_claim() {
    let a = TenantId::random();
    let w = start(Apps::ok(CONSOLE_APP, INTENT), |_, c, _| {
        c.set(&[("g1", a), ("g2", a)]);
    });
    w.sup.flush().await;
    let (_, events, conn) = w.connector.shared_latest();
    events.send(ready());
    events.send(GatewayEvent::GuildCreate {
        guild_id: "g1".into(),
        name: "One".into(),
    });
    events.send(GatewayEvent::GuildDelete {
        guild_id: "g1".into(),
    });
    w.sup.flush().await;
    assert_eq!(*w.claims.removed.lock().unwrap(), vec!["g1".to_owned()]);
    assert_eq!(w.claims.claimed_by("g1").await.unwrap(), None);
    assert!(w.sup.shared_guilds().is_empty());
    // Already gone: not left again, and a later sync does not touch it.
    w.sup.notify(SupervisorEvent::SharedGuildsChanged(a));
    w.sup.flush().await;
    assert!(conn.left.lock().unwrap().is_empty());
    assert!(conn.updates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn suspension_keeps_claims_and_deletion_leaves_the_tenants_guilds() {
    let (a, b) = (TenantId::random(), TenantId::random());
    let w = start(Apps::ok(CONSOLE_APP, INTENT), |_, c, _| {
        c.set(&[("ga", a), ("gb", b)]);
    });
    w.sup.flush().await;
    let (_, _, conn) = w.connector.shared_latest();

    w.sup.notify(SupervisorEvent::Suspended(a));
    w.sup.flush().await;
    assert_eq!(*conn.invalidated.lock().unwrap(), vec![a]);
    assert!(conn.left.lock().unwrap().is_empty(), "claims kept");
    assert!(conn.updates.lock().unwrap().is_empty());

    // The store cascade removed a's claims before the event arrives.
    w.claims.set(&[("gb", b)]);
    w.sup.notify(SupervisorEvent::Deleted(a));
    w.sup.flush().await;
    assert_eq!(*conn.left.lock().unwrap(), vec!["ga".to_owned()]);
    assert_eq!(
        conn.updates.lock().unwrap().clone(),
        vec![(vec![], vec!["ga".to_owned()])]
    );
}

/// inbound-ingress-split D8: a claim change that never produced an event is
/// picked up by the reconcile, without reconnecting the shared bot.
#[tokio::test]
async fn reconcile_applies_claim_changes_that_had_no_event() {
    let (a, b) = (TenantId::random(), TenantId::random());
    let w = start(Apps::ok(CONSOLE_APP, INTENT), |_, c, _| {
        c.set(&[("g1", a)]);
    });
    w.sup.flush().await;
    let (_, events, conn) = w.connector.shared_latest();
    events.send(ready());
    w.sup.flush().await;
    assert_eq!(w.sup.reconcile().await, 0);
    assert!(conn.updates.lock().unwrap().is_empty());

    w.claims.set(&[("g2", b)]);
    assert_eq!(w.sup.reconcile().await, 1);
    assert_eq!(
        conn.updates.lock().unwrap().clone(),
        vec![(vec!["g2".to_owned()], vec!["g1".to_owned()])]
    );
    assert_eq!(*conn.left.lock().unwrap(), vec!["g1".to_owned()]);
    assert!(!conn.closed.load(Ordering::SeqCst), "no reconnect");
    assert_eq!(w.connector.shared_count(), 1);
    assert_eq!(w.sup.reconcile().await, 0);
}

#[tokio::test]
async fn leave_if_unclaimed_spares_claimed_guilds() {
    let a = TenantId::random();
    let w = start(Apps::ok(CONSOLE_APP, INTENT), |_, c, _| {
        c.set(&[("g1", a)]);
    });
    w.sup.flush().await;
    let (_, _, conn) = w.connector.shared_latest();
    w.sup.leave_if_unclaimed("g1");
    w.sup.leave_if_unclaimed("g7");
    w.sup.flush().await;
    assert_eq!(*conn.left.lock().unwrap(), vec!["g7".to_owned()]);
}

// ----- api(tenant) by mode (D7) ---------------------------------------------

#[tokio::test]
async fn api_is_the_own_bot_for_own_tenants_and_the_confined_shared_bot_otherwise() {
    let (own, shared, other) = (TenantId::random(), TenantId::random(), TenantId::random());
    let w = start(Apps::ok(CONSOLE_APP, INTENT), |r, c, res| {
        r.bots.lock().unwrap().insert(own, "own-token".into());
        c.set(&[("gs", shared), ("go", other)]);
        res.set_guild("gs", Some(shared));
        res.set_guild("go", Some(other));
    });
    w.sup.flush().await;
    assert!(w.sup.uses_shared_bot(shared));
    assert!(!w.sup.uses_shared_bot(own));

    w.sup
        .api(own)
        .unwrap()
        .send_message("c-x", "hi")
        .await
        .unwrap();
    let api = w.sup.api(shared).expect("shared api");
    api.send_message("c-gs", "hi").await.unwrap();
    // Another tenant's guild is out of reach through the shared bot.
    assert!(api.send_message("c-go", "leak").await.is_err());
    assert_eq!(
        w.connector.sent(),
        vec![
            ("own".to_owned(), "c-x".to_owned()),
            ("shared".to_owned(), "c-gs".to_owned())
        ]
    );

    // An own tenant whose bot is offline never falls back to the shared bot.
    let (_, events, _) = w
        .connector
        .own
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("own conn");
    events.send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
    w.sup.flush().await;
    assert!(w.sup.api(own).is_none());

    // Removing the bot makes the tenant `shared`.
    w.registry.bots.lock().unwrap().remove(&own);
    w.sup.notify(SupervisorEvent::BotChanged(own));
    w.sup.flush().await;
    assert!(w.sup.uses_shared_bot(own));
    assert!(w.sup.api(own).is_some());
    let _ = &w.resolver;
}

// ----- discord_connections (inbound-ingress-split D8) ----------------------

/// Like [`start`], reporting to an in-memory store's `discord_connections`.
async fn start_reporting(apps: Arc<Apps>, setup: impl FnOnce(&Claims)) -> (World, Store) {
    let store = Store::open_in_memory().await.unwrap();
    let registry = Arc::new(Registry::default());
    let connector = Arc::new(Connector::default());
    let claims = Arc::new(Claims::default());
    let resolver = Arc::new(StaticResolver::new());
    setup(&claims);
    let (sup, _task) = BotSupervisor::spawn_reporting(
        registry.clone(),
        connector.clone(),
        SupervisorOptions {
            retry_base: RETRY,
            retry_max: RETRY * 4,
        },
        Some(SharedBot {
            token: SecretString::new(SHARED_TOKEN),
            application_id: CONSOLE_APP.into(),
            applications: apps,
            claims: claims.clone(),
            resolver: resolver.clone(),
        }),
        Some(ConnectionReport::new(Arc::new(StoreConnectionStates::new(
            store.clone(),
        )))),
    );
    let world = World {
        sup,
        registry,
        connector,
        claims,
        resolver,
    };
    (world, store)
}

async fn shared_row(store: &Store) -> agents_store::DiscordConnection {
    store
        .discord_connections()
        .get(SHARED_CONNECTION)
        .await
        .unwrap()
        .expect("shared row")
}

#[tokio::test]
async fn shared_connection_row_tracks_state_and_guilds() {
    let a = TenantId::random();
    let (w, store) = start_reporting(Apps::ok(CONSOLE_APP, INTENT), |c| {
        c.set(&[("g1", a)]);
    })
    .await;
    w.sup.flush().await;
    assert_eq!(
        shared_row(&store).await.status,
        ConnectionStatus::Connecting
    );

    let (_, events, _) = w.connector.shared_latest();
    events.send(ready());
    events.send(GatewayEvent::GuildCreate {
        guild_id: "g1".into(),
        name: "One".into(),
    });
    events.send(GatewayEvent::GuildCreate {
        guild_id: "g2".into(),
        name: "Unclaimed".into(),
    });
    w.sup.flush().await;
    let row = shared_row(&store).await;
    assert_eq!(row.status, ConnectionStatus::Connected);
    let ids: Vec<_> = row.guilds.iter().map(|g| g.id.as_str()).collect();
    assert_eq!(ids, ["g1", "g2"]);
    assert_eq!(row.guilds[0].name, "One");

    // GUILD_DELETE: the row drops the guild and the claim is still
    // released through `guild_removed`.
    events.send(GatewayEvent::GuildDelete {
        guild_id: "g1".into(),
    });
    w.sup.flush().await;
    let ids: Vec<_> = shared_row(&store)
        .await
        .guilds
        .into_iter()
        .map(|g| g.id)
        .collect();
    assert_eq!(ids, ["g2"]);
    assert_eq!(*w.claims.removed.lock().unwrap(), vec!["g1".to_owned()]);

    // 4004 turns the shared bot off: invalid.
    events.send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
    w.sup.flush().await;
    let row = shared_row(&store).await;
    assert_eq!(row.status, ConnectionStatus::Invalid);
    assert!(row.guilds.is_empty());
    let _ = (&w.registry, &w.resolver);
}

#[tokio::test]
async fn shared_bot_turned_off_at_start_is_reported() {
    let (w, store) = start_reporting(Apps::ok(CONSOLE_APP, 1 << 23), |_| {}).await;
    w.sup.flush().await;
    assert_eq!(
        shared_row(&store).await.status,
        ConnectionStatus::IntentMissing
    );
}
