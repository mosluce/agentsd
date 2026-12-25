//! [`BotSupervisor`]: one Discord gateway connection per `own` mode tenant
//! (multi-tenancy design D6, D13), plus the platform shared bot's single
//! connection (shared-discord-bot design D3, D5, D7, D8).
//!
//! The supervisor is a single actor task that owns every connection. It
//! reacts to [`SupervisorEvent`]s (bot registered or replaced, tenant
//! suspended / resumed / deleted, allowed guilds or shared-bot claims
//! changed) and to [`GatewayEvent`]s reported by the connections
//! themselves.
//!
//! The Discord client sits behind [`BotConnector`] / [`BotConnection`]
//! ([`crate::SerenityConnector`] in production, a fake in tests), and the
//! database behind [`BotRegistry`] ([`StoreBotRegistry`] in production) and
//! [`SharedClaims`] ([`StoreSharedClaims`]).
//!
//! Rules for tenant bots:
//!
//! - On start, every tenant with a registered bot whose tenant is active and
//!   whose bot status is not `invalid` gets a connection.
//! - Gateway close code 4004 (authentication failed): no retry, bot status
//!   `invalid` in the database. Close code 4014 (disallowed intents): no
//!   retry, status `intent_missing`. Both are cleared by registering the
//!   token again ([`SupervisorEvent::BotChanged`]).
//! - Any other end of a connection is retried with exponential back-off.
//! - Events of a replaced connection are ignored (each connection has a
//!   generation number).
//! - A failing tenant only affects its own entry: connections run in their
//!   own tasks and per-tenant errors are logged, never propagated.
//!
//! Rules for the shared bot ([`SharedBot`], optional):
//!
//! - Before connecting, `GET /applications/@me` must report the console's
//!   application id and the Message Content Intent; otherwise (or on 4004 /
//!   4014) the shared bot stays off and the error is logged. Tenant bots are
//!   unaffected either way.
//! - Its guild commands are registered in exactly the claimed guilds. On
//!   every claim change ([`SupervisorEvent::SharedGuildsChanged`], and
//!   [`SupervisorEvent::BotChanged`] / [`SupervisorEvent::Deleted`], which
//!   may release claims) the claims are re-read: new guilds get the
//!   commands, released ones lose them. The shared bot leaves every guild
//!   in the store's pending departures (recorded by a trigger on each
//!   deleted claim, design D5), on every re-sync and on (re)connect, then
//!   clears them; departures pile up in the store while it is offline.
//! - GUILD_DELETE (the bot was removed from a guild) deletes the guild's
//!   claim and records a `guild_removed` security event without an actor.
//! - Suspension keeps the claims (the resolver ignores a suspended tenant);
//!   the tenant's cached state is dropped.
//! - [`BotSupervisor::api`] of a `shared` mode tenant is the shared bot's
//!   REST client, confined to the tenant's guilds ([`SharedTenantApi`]).
//!
//! Bot tokens are handed to the connector and nowhere else: they are never
//! logged, kept in status views or returned.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use agents_core::{TenantId, TenantStatus};
use agents_store::{
    BotStatus, ConnectionGuild, ConnectionStatus, MasterKey, NewSecurityEvent, SHARED_CONNECTION,
    SecretString, SecurityEventKind, Store, TenantEventKind, own_connection,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::api::DiscordApi;
use crate::backend::BackendError;
use crate::resolver::TenantResolver;
use crate::rest::{BotApplications, RestError};
use crate::shared_api::{ChannelGuilds, SharedTenantApi};

/// Gateway close code: authentication failed (invalid token).
pub const CLOSE_AUTHENTICATION_FAILED: u16 = 4004;
/// Gateway close code: disallowed intents (privileged intent not enabled).
pub const CLOSE_DISALLOWED_INTENTS: u16 = 4014;

/// Why a gateway connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    /// Close code 4004: Discord rejected the token.
    AuthenticationFailed,
    /// Close code 4014: the Message Content Intent is not enabled.
    DisallowedIntents,
    /// Anything else (network, Discord outage, …); retried.
    Other(String),
}

impl CloseReason {
    /// Classifies a raw gateway close code.
    pub fn from_close_code(code: u16) -> Self {
        match code {
            CLOSE_AUTHENTICATION_FAILED => Self::AuthenticationFailed,
            CLOSE_DISALLOWED_INTENTS => Self::DisallowedIntents,
            other => Self::Other(format!("gateway closed with code {other}")),
        }
    }
}

/// What a connection reports to the supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayEvent {
    /// The gateway session is established (READY).
    Ready { bot_user_id: String },
    /// The bot is in this guild (GUILD_CREATE, also sent for every guild
    /// after READY).
    GuildCreate { guild_id: String, name: String },
    /// The bot left or was removed from this guild (GUILD_DELETE without
    /// `unavailable`).
    GuildDelete { guild_id: String },
    /// The connection ended and will not continue by itself.
    Closed(CloseReason),
}

/// Which connection a message is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Tenant(TenantId),
    Shared,
}

/// Delivers [`GatewayEvent`]s of one connection to the supervisor.
#[derive(Clone)]
pub struct EventSink {
    tx: mpsc::UnboundedSender<Msg>,
    source: Source,
    generation: u64,
}

impl EventSink {
    /// The tenant of an own bot's connection; `None` for the shared bot.
    pub fn tenant(&self) -> Option<TenantId> {
        match self.source {
            Source::Tenant(t) => Some(t),
            Source::Shared => None,
        }
    }

    /// Log label: the tenant id, or `shared`.
    pub fn label(&self) -> String {
        self.tenant()
            .map_or_else(|| "shared".to_owned(), |t| t.to_string())
    }

    pub fn send(&self, event: GatewayEvent) {
        let _ = self.tx.send(Msg::Gateway {
            source: self.source,
            generation: self.generation,
            event,
        });
    }
}

impl std::fmt::Debug for EventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventSink")
            .field("source", &self.source)
            .field("generation", &self.generation)
            .finish()
    }
}

/// Everything a connector needs to open one tenant's connection.
#[derive(Debug)]
pub struct BotSession {
    pub tenant: TenantId,
    /// Decrypted bot token: give it to the Discord client only.
    pub token: SecretString,
    /// Guilds to register the slash commands in.
    pub allowed_guilds: Vec<String>,
    pub events: EventSink,
}

/// Everything a connector needs to open the shared bot's connection.
#[derive(Debug)]
pub struct SharedSession {
    /// The shared bot's token: give it to the Discord client only.
    pub token: SecretString,
    /// Claimed guilds: the guild commands are registered in these.
    pub claimed_guilds: Vec<String>,
    pub events: EventSink,
}

/// A live (or starting) gateway connection.
pub trait BotConnection: Send + Sync {
    /// Closes the connection (non-blocking). No further events matter.
    fn shutdown(&self);
    /// Register the slash commands in `register` and remove them from
    /// `clear`. For a tenant's own bot `register` is the whole allowed list;
    /// for the shared bot both are changes only (the connection keeps the
    /// full claimed list for its next READY).
    fn update_commands(&self, register: Vec<String>, clear: Vec<String>);
    /// REST access with this connection's bot, for outbound messages.
    fn api(&self) -> Option<Arc<dyn DiscordApi>> {
        None
    }
    /// Makes the bot leave `guild_id` (shared bot; non-blocking, failures
    /// are logged).
    fn leave_guild(&self, guild_id: String) {
        let _ = guild_id;
    }
    /// Drops what the connection cached for `tenant` (shared bot).
    fn invalidate_tenant(&self, tenant: TenantId) {
        let _ = tenant;
    }
}

/// Opens gateway connections. Must not block: the connection runs in its
/// own task and reports through the session's [`EventSink`].
pub trait BotConnector: Send + Sync {
    fn connect(&self, session: BotSession) -> Box<dyn BotConnection>;
    /// Opens the shared bot's connection; `None` if this connector cannot
    /// serve it (the shared bot then stays off).
    fn connect_shared(&self, session: SharedSession) -> Option<Box<dyn BotConnection>> {
        let _ = session;
        None
    }
}

/// A tenant's bot as far as the supervisor is concerned.
#[derive(Debug, Clone)]
pub struct BotRecord {
    pub tenant_status: TenantStatus,
    pub bot_status: BotStatus,
    pub token: SecretString,
}

/// The supervisor's view of the database.
#[async_trait]
pub trait BotRegistry: Send + Sync {
    /// Tenants with a registered bot (any tenant or bot status).
    async fn tenants_with_bot(&self) -> Result<Vec<TenantId>, BackendError>;
    /// The tenant's bot, or `None` if the tenant or its bot does not exist.
    async fn load(&self, tenant: TenantId) -> Result<Option<BotRecord>, BackendError>;
    async fn allowed_guilds(&self, tenant: TenantId) -> Result<Vec<String>, BackendError>;
    async fn set_status(&self, tenant: TenantId, status: BotStatus) -> Result<(), BackendError>;
}

/// [`BotRegistry`] over the store; decrypts tokens with the master key.
#[derive(Clone)]
pub struct StoreBotRegistry {
    store: Store,
    key: MasterKey,
}

impl StoreBotRegistry {
    pub fn new(store: Store, key: MasterKey) -> Self {
        Self { store, key }
    }
}

fn backend(e: impl std::fmt::Display) -> BackendError {
    BackendError(e.to_string())
}

#[async_trait]
impl BotRegistry for StoreBotRegistry {
    async fn tenants_with_bot(&self) -> Result<Vec<TenantId>, BackendError> {
        let mut out = Vec::new();
        for tenant in self
            .store
            .operator()
            .list_tenants()
            .await
            .map_err(backend)?
        {
            if self
                .store
                .tenant(tenant.id)
                .bot()
                .await
                .map_err(backend)?
                .is_some()
            {
                out.push(tenant.id);
            }
        }
        Ok(out)
    }

    async fn load(&self, tenant: TenantId) -> Result<Option<BotRecord>, BackendError> {
        let ts = self.store.tenant(tenant);
        let Some(info) = ts.info().await.map_err(backend)? else {
            return Ok(None);
        };
        let Some(bot) = ts.bot().await.map_err(backend)? else {
            return Ok(None);
        };
        let Some(token) = ts.bot_token(&self.key).await.map_err(backend)? else {
            return Ok(None);
        };
        Ok(Some(BotRecord {
            tenant_status: info.status,
            bot_status: bot.status,
            token,
        }))
    }

    async fn allowed_guilds(&self, tenant: TenantId) -> Result<Vec<String>, BackendError> {
        self.store.tenant(tenant).guilds().await.map_err(backend)
    }

    async fn set_status(&self, tenant: TenantId, status: BotStatus) -> Result<(), BackendError> {
        self.store
            .tenant(tenant)
            .set_bot_status(status)
            .await
            .map(|_| ())
            .map_err(backend)
    }
}

/// The shared bot's guild claims as far as the supervisor is concerned.
#[async_trait]
pub trait SharedClaims: Send + Sync {
    /// Every claim: `(guild id, tenant)`, any tenant status.
    async fn claims(&self) -> Result<Vec<(String, TenantId)>, BackendError>;
    /// The shared bot was removed from `guild_id`: delete its claim and
    /// record a `guild_removed` security event (no actor). Returns the
    /// tenant that held it, if any.
    async fn guild_removed(&self, guild_id: &str) -> Result<Option<TenantId>, BackendError>;
    /// The tenant holding the claim on `guild_id`, if any.
    async fn claimed_by(&self, guild_id: &str) -> Result<Option<TenantId>, BackendError>;
    /// Guilds whose claim was deleted (release, `shared` to `own`, tenant
    /// deletion) and that are not claimed again: the shared bot leaves them
    /// (design D5). Recorded by the store, so claims made and dropped while
    /// the bot was offline, or not yet seen by the supervisor, are included.
    async fn pending_departures(&self) -> Result<Vec<String>, BackendError>;
    /// Forgets departures the shared bot has left.
    async fn clear_departures(&self, guild_ids: &[String]) -> Result<(), BackendError>;
}

/// [`SharedClaims`] over the store.
#[derive(Clone)]
pub struct StoreSharedClaims {
    store: Store,
}

impl StoreSharedClaims {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

#[async_trait]
impl SharedClaims for StoreSharedClaims {
    async fn claims(&self) -> Result<Vec<(String, TenantId)>, BackendError> {
        Ok(self
            .store
            .operator()
            .all_guild_claims()
            .await
            .map_err(backend)?
            .into_iter()
            .map(|(tenant, claim)| (claim.guild_id, tenant))
            .collect())
    }

    async fn guild_removed(&self, guild_id: &str) -> Result<Option<TenantId>, BackendError> {
        let tenant = self
            .store
            .operator()
            .remove_claim_by_guild(guild_id)
            .await
            .map_err(backend)?;
        if let Some(t) = tenant {
            let event = NewSecurityEvent::new(SecurityEventKind::GuildRemoved)
                .tenant(t)
                .subject(guild_id);
            if let Err(e) = self
                .store
                .security_events()
                .record(&event, Utc::now())
                .await
            {
                tracing::warn!(tenant_id = %t, guild_id = %guild_id, error = %e, "cannot record a security event");
            }
        }
        Ok(tenant)
    }

    async fn claimed_by(&self, guild_id: &str) -> Result<Option<TenantId>, BackendError> {
        self.store
            .operator()
            .guild_claim_tenant(guild_id)
            .await
            .map_err(backend)
    }

    async fn pending_departures(&self) -> Result<Vec<String>, BackendError> {
        self.store
            .operator()
            .pending_departures()
            .await
            .map_err(backend)
    }

    async fn clear_departures(&self, guild_ids: &[String]) -> Result<(), BackendError> {
        self.store
            .operator()
            .clear_departures(guild_ids)
            .await
            .map_err(backend)
    }
}

/// Where the supervisor reports each connection's state for the console
/// (`discord_connections`, inbound-ingress-split D8). Keys are
/// [`agents_store::own_connection`] or [`agents_store::SHARED_CONNECTION`].
#[async_trait]
pub trait ConnectionStates: Send + Sync {
    /// Inserts or replaces a connection's row (fresh `updated_at`).
    async fn upsert(
        &self,
        connection: &str,
        status: ConnectionStatus,
        guilds: &[ConnectionGuild],
    ) -> Result<(), BackendError>;
    /// Deletes a connection's row (tenant deleted, bot removed).
    async fn remove(&self, connection: &str) -> Result<(), BackendError>;
    /// Refreshes `updated_at` of these rows.
    async fn heartbeat(&self, connections: &[String]) -> Result<(), BackendError>;
    /// Every stored connection key.
    async fn connections(&self) -> Result<Vec<String>, BackendError>;
}

/// [`ConnectionStates`] over the store.
#[derive(Clone)]
pub struct StoreConnectionStates {
    store: Store,
}

impl StoreConnectionStates {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

#[async_trait]
impl ConnectionStates for StoreConnectionStates {
    async fn upsert(
        &self,
        connection: &str,
        status: ConnectionStatus,
        guilds: &[ConnectionGuild],
    ) -> Result<(), BackendError> {
        self.store
            .discord_connections()
            .upsert(connection, status, guilds, Utc::now())
            .await
            .map_err(backend)
    }

    async fn remove(&self, connection: &str) -> Result<(), BackendError> {
        self.store
            .discord_connections()
            .remove(connection)
            .await
            .map_err(backend)
    }

    async fn heartbeat(&self, connections: &[String]) -> Result<(), BackendError> {
        self.store
            .discord_connections()
            .heartbeat(connections, Utc::now())
            .await
            .map_err(backend)
    }

    async fn connections(&self) -> Result<Vec<String>, BackendError> {
        Ok(self
            .store
            .discord_connections()
            .list()
            .await
            .map_err(backend)?
            .into_iter()
            .map(|row| row.connection)
            .collect())
    }
}

/// Heartbeat interval of the connection rows (design D8: readers treat a
/// row older than 60 seconds as unknown).
pub const CONNECTION_HEARTBEAT: Duration = Duration::from_secs(20);

/// Connection state reporting of a supervisor.
#[derive(Clone)]
pub struct ConnectionReport {
    pub states: Arc<dyn ConnectionStates>,
    /// How often every row's `updated_at` is refreshed.
    pub heartbeat: Duration,
}

impl ConnectionReport {
    /// Reports to `states` with the [`CONNECTION_HEARTBEAT`] interval.
    pub fn new(states: Arc<dyn ConnectionStates>) -> Self {
        Self {
            states,
            heartbeat: CONNECTION_HEARTBEAT,
        }
    }
}

/// The platform shared bot (shared-discord-bot D8). Its token is used only
/// for the start-up check and the connector.
pub struct SharedBot {
    pub token: SecretString,
    /// The application the token must belong to: the console's
    /// (`[console] client_id`).
    pub application_id: String,
    /// Reads the token's application at start-up.
    pub applications: Arc<dyn BotApplications>,
    pub claims: Arc<dyn SharedClaims>,
    /// Confines `shared` mode tenants' outbound messages to their guilds.
    pub resolver: Arc<dyn TenantResolver>,
}

impl std::fmt::Debug for SharedBot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedBot")
            .field("token", &"<redacted>")
            .field("application_id", &self.application_id)
            .finish_non_exhaustive()
    }
}

/// A change the supervisor must act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorEvent {
    /// The bot was registered, replaced, re-checked or removed: reconnect
    /// with the current token (or disconnect if none). A registration from
    /// the shared bot also released the tenant's claims.
    BotChanged(TenantId),
    Suspended(TenantId),
    Resumed(TenantId),
    /// The tenant is gone: disconnect and forget it; the shared bot leaves
    /// the guilds it had claimed.
    Deleted(TenantId),
    /// The allowed guild list changed: re-register slash commands.
    GuildsChanged(TenantId),
    /// The tenant claimed or released a guild on the shared bot: re-read
    /// the claims, register commands in new guilds, remove them from
    /// released ones and leave those.
    SharedGuildsChanged(TenantId),
}

impl SupervisorEvent {
    /// The supervisor event for a stored tenant event, if it concerns bots.
    pub fn from_tenant_event(tenant: TenantId, kind: TenantEventKind) -> Option<Self> {
        match kind {
            TenantEventKind::BotChanged => Some(Self::BotChanged(tenant)),
            TenantEventKind::Suspended => Some(Self::Suspended(tenant)),
            TenantEventKind::Resumed => Some(Self::Resumed(tenant)),
            TenantEventKind::Deleted => Some(Self::Deleted(tenant)),
            TenantEventKind::GuildsChanged => Some(Self::GuildsChanged(tenant)),
            TenantEventKind::SharedGuildsChanged => Some(Self::SharedGuildsChanged(tenant)),
            TenantEventKind::Created
            | TenantEventKind::QuotaChanged
            | TenantEventKind::ConcurrencyChanged => None,
        }
    }
}

/// Connection state shown in the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotConnectionState {
    NotRegistered,
    Connecting,
    Connected,
    /// Discord rejected the token; needs a new token. For the shared bot
    /// also: the token belongs to another application.
    Invalid,
    /// The Message Content Intent is disabled.
    IntentMissing,
    /// The tenant is suspended; the bot is offline.
    Suspended,
}

impl BotConnectionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRegistered => "not_registered",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Invalid => "invalid",
            Self::IntentMissing => "intent_missing",
            Self::Suspended => "suspended",
        }
    }
}

/// A guild the bot is currently in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotGuild {
    pub id: String,
    pub name: String,
}

/// What the console may show about a connection (never the token).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotStatusView {
    pub state: BotConnectionState,
    /// Guilds the bot is in (from GUILD_CREATE / GUILD_DELETE), by id.
    pub guilds: Vec<BotGuild>,
    pub last_close: Option<CloseReason>,
    pub connected_at: Option<DateTime<Utc>>,
}

impl BotStatusView {
    fn with_state(state: BotConnectionState) -> Self {
        Self {
            state,
            guilds: Vec::new(),
            last_close: None,
            connected_at: None,
        }
    }
}

/// Retry timing of the supervisor.
#[derive(Debug, Clone, Copy)]
pub struct SupervisorOptions {
    pub retry_base: Duration,
    pub retry_max: Duration,
}

impl Default for SupervisorOptions {
    fn default() -> Self {
        Self {
            retry_base: Duration::from_secs(5),
            retry_max: Duration::from_secs(300),
        }
    }
}

enum Msg {
    Event(SupervisorEvent),
    Gateway {
        source: Source,
        generation: u64,
        event: GatewayEvent,
    },
    Retry {
        source: Source,
        generation: u64,
    },
    LeaveIfUnclaimed(String),
    /// Compare the registry and the claims with the connections and fix
    /// the differences; answers with the number of corrections.
    Reconcile(oneshot::Sender<usize>),
    /// Refresh the reported connection rows.
    Heartbeat,
    Flush(oneshot::Sender<()>),
    Stop(oneshot::Sender<()>),
}

#[derive(Default)]
struct Shared {
    status: RwLock<HashMap<TenantId, BotStatusView>>,
    apis: RwLock<HashMap<TenantId, Arc<dyn DiscordApi>>>,
    /// Tenants with a registered bot (`own` mode), as the actor knows them.
    own: RwLock<HashSet<TenantId>>,
    /// Set once the start-up listing of tenant bots is done: until then a
    /// tenant's mode is unknown and no shared api is handed out.
    ready: AtomicBool,
    /// `None` without a configured shared bot.
    shared_status: RwLock<Option<BotStatusView>>,
    shared_api: RwLock<Option<Arc<dyn DiscordApi>>>,
    resolver: Option<Arc<dyn TenantResolver>>,
    channels: Arc<ChannelGuilds>,
}

/// Handle to the supervisor actor. Cheap to clone.
#[derive(Clone)]
pub struct BotSupervisor {
    tx: mpsc::UnboundedSender<Msg>,
    shared: Arc<Shared>,
}

impl BotSupervisor {
    /// Starts the actor without a shared bot; it first connects every
    /// eligible tenant.
    pub fn spawn(
        registry: Arc<dyn BotRegistry>,
        connector: Arc<dyn BotConnector>,
        options: SupervisorOptions,
    ) -> (Self, JoinHandle<()>) {
        Self::spawn_with_shared(registry, connector, options, None)
    }

    /// Starts the actor; it first connects every eligible tenant, then the
    /// shared bot (if any).
    pub fn spawn_with_shared(
        registry: Arc<dyn BotRegistry>,
        connector: Arc<dyn BotConnector>,
        options: SupervisorOptions,
        shared_bot: Option<SharedBot>,
    ) -> (Self, JoinHandle<()>) {
        Self::spawn_reporting(registry, connector, options, shared_bot, None)
    }

    /// Like [`BotSupervisor::spawn_with_shared`], and also reports every
    /// connection's state and guilds to `report` (inbound-ingress-split
    /// D8): on each change, with a heartbeat, and `offline` on
    /// [`BotSupervisor::stop`].
    pub fn spawn_reporting(
        registry: Arc<dyn BotRegistry>,
        connector: Arc<dyn BotConnector>,
        options: SupervisorOptions,
        shared_bot: Option<SharedBot>,
        report: Option<ConnectionReport>,
    ) -> (Self, JoinHandle<()>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            shared_status: RwLock::new(
                shared_bot
                    .as_ref()
                    .map(|_| BotStatusView::with_state(BotConnectionState::Connecting)),
            ),
            resolver: shared_bot.as_ref().map(|b| b.resolver.clone()),
            ..Shared::default()
        });
        let actor = Actor {
            registry,
            connector,
            options,
            tx: tx.clone(),
            shared: shared.clone(),
            entries: HashMap::new(),
            next_generation: 0,
            sbot: shared_bot.map(|bot| SharedEntry {
                bot,
                generation: 0,
                conn: None,
                claims: BTreeMap::new(),
                guilds: BTreeMap::new(),
                failures: 0,
            }),
            report,
            reported: BTreeMap::new(),
        };
        let task = tokio::spawn(actor.run(rx));
        (Self { tx, shared }, task)
    }

    pub fn notify(&self, event: SupervisorEvent) {
        let _ = self.tx.send(Msg::Event(event));
    }

    /// Makes the shared bot leave `guild_id` unless some tenant has claimed
    /// it (e.g. after an install whose claim was refused, design D4).
    pub fn leave_if_unclaimed(&self, guild_id: impl Into<String>) {
        let _ = self.tx.send(Msg::LeaveIfUnclaimed(guild_id.into()));
    }

    /// The full reconcile (inbound-ingress-split D8): re-reads the tenants
    /// with a bot, their tenant and bot status, tokens and allowed guilds,
    /// and the shared bot's claims, and connects, disconnects or updates
    /// slash commands only where the running connections differ. Nothing
    /// that already matches is reconnected. Returns the number of
    /// corrections made (`0` when the actor is gone).
    pub async fn reconcile(&self) -> usize {
        let (done, wait) = oneshot::channel();
        if self.tx.send(Msg::Reconcile(done)).is_err() {
            return 0;
        }
        wait.await.unwrap_or(0)
    }

    /// Waits until every message sent before this call has been handled.
    pub async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        if self.tx.send(Msg::Flush(done)).is_ok() {
            let _ = wait.await;
        }
    }

    /// Closes every connection and stops the actor.
    pub async fn stop(&self) {
        let (done, wait) = oneshot::channel();
        if self.tx.send(Msg::Stop(done)).is_ok() {
            let _ = wait.await;
        }
    }

    /// The tenant's connection state, guilds and last close reason.
    pub fn status(&self, tenant: TenantId) -> BotStatusView {
        self.shared
            .status
            .read()
            .expect("status lock")
            .get(&tenant)
            .cloned()
            .unwrap_or_else(|| BotStatusView::with_state(BotConnectionState::NotRegistered))
    }

    /// The shared bot's connection state and the guilds it is in; `None`
    /// when no shared bot is configured. A state of `invalid` or
    /// `intent_missing` means it was turned off at start-up or by Discord.
    pub fn shared_status(&self) -> Option<BotStatusView> {
        self.shared
            .shared_status
            .read()
            .expect("status lock")
            .clone()
    }

    /// Guilds the shared bot is currently in (empty without one).
    pub fn shared_guilds(&self) -> Vec<BotGuild> {
        self.shared_status().map(|v| v.guilds).unwrap_or_default()
    }

    /// Whether the shared bot is configured and passed its start-up check
    /// (it may be reconnecting).
    pub fn shared_available(&self) -> bool {
        self.shared_status().is_some_and(|v| {
            matches!(
                v.state,
                BotConnectionState::Connecting | BotConnectionState::Connected
            )
        }) && self.shared.shared_api.read().expect("api lock").is_some()
    }

    /// Whether `tenant` is served by the shared bot right now: no bot of
    /// its own and the shared bot is available.
    pub fn uses_shared_bot(&self, tenant: TenantId) -> bool {
        self.shared.ready.load(Ordering::Acquire)
            && !self.shared.own.read().expect("own lock").contains(&tenant)
            && self.shared.shared_api.read().expect("api lock").is_some()
    }

    /// REST access for the tenant's outbound messages: its own bot while it
    /// has a connection; for a `shared` mode tenant the shared bot,
    /// confined to the tenant's claimed guilds and direct messages
    /// ([`SharedTenantApi`]). `None` otherwise (including an `own` tenant
    /// whose bot is offline: it never falls back to the shared bot).
    pub fn api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        if let Some(api) = self
            .shared
            .apis
            .read()
            .expect("api lock")
            .get(&tenant)
            .cloned()
        {
            return Some(api);
        }
        if !self.uses_shared_bot(tenant) {
            return None;
        }
        let inner = self.shared.shared_api.read().expect("api lock").clone()?;
        let resolver = self.shared.resolver.clone()?;
        Some(Arc::new(SharedTenantApi::new(
            inner,
            tenant,
            resolver,
            self.shared.channels.clone(),
        )))
    }
}

struct Entry {
    generation: u64,
    conn: Option<Box<dyn BotConnection>>,
    /// The token the last connection was opened with (compared by the
    /// reconcile; never logged).
    token: Option<SecretString>,
    allowed_guilds: Vec<String>,
    guilds: BTreeMap<String, String>,
    db_status: BotStatus,
    failures: u32,
}

struct SharedEntry {
    bot: SharedBot,
    generation: u64,
    conn: Option<Box<dyn BotConnection>>,
    /// Claims as last read: guild id → tenant. The guild commands are
    /// registered in exactly these.
    claims: BTreeMap<String, TenantId>,
    /// Guilds the bot is in (presence).
    guilds: BTreeMap<String, String>,
    failures: u32,
}

struct Actor {
    registry: Arc<dyn BotRegistry>,
    connector: Arc<dyn BotConnector>,
    options: SupervisorOptions,
    tx: mpsc::UnboundedSender<Msg>,
    shared: Arc<Shared>,
    entries: HashMap<TenantId, Entry>,
    next_generation: u64,
    sbot: Option<SharedEntry>,
    report: Option<ConnectionReport>,
    /// Rows as last written successfully: connection key → state.
    reported: BTreeMap<String, ConnectionRow>,
}

/// One reported connection row (without its timestamp).
type ConnectionRow = (ConnectionStatus, Vec<ConnectionGuild>);

/// The stored status of a console state; `None` for no row.
fn connection_status(state: BotConnectionState) -> Option<ConnectionStatus> {
    Some(match state {
        BotConnectionState::NotRegistered => return None,
        BotConnectionState::Connecting => ConnectionStatus::Connecting,
        BotConnectionState::Connected => ConnectionStatus::Connected,
        BotConnectionState::Invalid => ConnectionStatus::Invalid,
        BotConnectionState::IntentMissing => ConnectionStatus::IntentMissing,
        BotConnectionState::Suspended => ConnectionStatus::Suspended,
    })
}

fn connection_row(view: &BotStatusView) -> Option<ConnectionRow> {
    let status = connection_status(view.state)?;
    let guilds = view
        .guilds
        .iter()
        .map(|g| ConnectionGuild {
            id: g.id.clone(),
            name: g.name.clone(),
        })
        .collect();
    Some((status, guilds))
}

impl Actor {
    /// The rows the status views call for.
    fn desired_rows(&self) -> BTreeMap<String, ConnectionRow> {
        let mut rows: BTreeMap<String, ConnectionRow> = self
            .shared
            .status
            .read()
            .expect("status lock")
            .iter()
            .filter_map(|(tenant, view)| Some((own_connection(*tenant), connection_row(view)?)))
            .collect();
        if let Some(row) = self
            .shared
            .shared_status
            .read()
            .expect("status lock")
            .as_ref()
            .and_then(connection_row)
        {
            rows.insert(SHARED_CONNECTION.to_owned(), row);
        }
        rows
    }

    /// Writes the rows that changed since the last report and deletes those
    /// that are gone. A failed write is logged and retried on the next
    /// report.
    async fn report(&mut self) {
        let Some(states) = self.report.as_ref().map(|r| r.states.clone()) else {
            return;
        };
        let desired = self.desired_rows();
        for (connection, row) in &desired {
            if self.reported.get(connection) == Some(row) {
                continue;
            }
            match states.upsert(connection, row.0, &row.1).await {
                Ok(()) => {
                    self.reported.insert(connection.clone(), row.clone());
                }
                Err(e) => {
                    tracing::error!(connection = %connection, error = %e, "cannot report a connection state");
                }
            }
        }
        let gone: Vec<String> = self
            .reported
            .keys()
            .filter(|c| !desired.contains_key(*c))
            .cloned()
            .collect();
        for connection in gone {
            match states.remove(&connection).await {
                Ok(()) => {
                    self.reported.remove(&connection);
                }
                Err(e) => {
                    tracing::error!(connection = %connection, error = %e, "cannot remove a connection state");
                }
            }
        }
    }

    /// Deletes rows of connections this supervisor does not have (left by
    /// an earlier run, e.g. a tenant deleted meanwhile), then reports.
    async fn start_reporting(&mut self) {
        let Some(report) = self.report.clone() else {
            return;
        };
        let desired = self.desired_rows();
        match report.states.connections().await {
            Ok(stored) => {
                for connection in stored.iter().filter(|c| !desired.contains_key(*c)) {
                    if let Err(e) = report.states.remove(connection).await {
                        tracing::error!(connection = %connection, error = %e, "cannot remove a stale connection state");
                    }
                }
            }
            Err(e) => tracing::error!(error = %e, "cannot list connection states"),
        }
        self.report().await;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(report.heartbeat);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticks.tick().await;
            loop {
                ticks.tick().await;
                if tx.send(Msg::Heartbeat).is_err() {
                    return;
                }
            }
        });
    }

    /// Rewrites every row in full (status, guilds, `updated_at`), not only
    /// the timestamp: another process (e.g. a stopping embedded agentsd that
    /// reported `offline`) may have overwritten a row this supervisor still
    /// owns, and `self.reported` cannot tell (deploy-hygiene D4). Such a row
    /// is corrected within one heartbeat.
    async fn heartbeat(&mut self) {
        self.reported.clear();
        self.report().await;
    }

    /// Marks every reported connection `offline` (the supervisor stops).
    async fn report_offline(&mut self) {
        let Some(states) = self.report.as_ref().map(|r| r.states.clone()) else {
            return;
        };
        for connection in self.reported.keys() {
            if let Err(e) = states
                .upsert(connection, ConnectionStatus::Offline, &[])
                .await
            {
                tracing::error!(connection = %connection, error = %e, "cannot report a connection offline");
            }
        }
        self.reported.clear();
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Msg>) {
        match self.registry.tenants_with_bot().await {
            Ok(tenants) => {
                for tenant in tenants {
                    self.connect(tenant).await;
                }
            }
            Err(e) => tracing::error!(error = %e, "cannot list tenant bots"),
        }
        self.shared.ready.store(true, Ordering::Release);
        self.start_shared().await;
        self.start_reporting().await;
        while let Some(msg) = rx.recv().await {
            if let Msg::Stop(done) = msg {
                let tenants: Vec<_> = self.entries.keys().copied().collect();
                for tenant in tenants {
                    self.disconnect(tenant);
                }
                self.disconnect_shared();
                self.report_offline().await;
                let _ = done.send(());
                return;
            }
            self.handle(msg).await;
            // Every status change is written right away (design D8).
            self.report().await;
        }
    }

    async fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Event(event) => self.on_event(event).await,
            Msg::Gateway {
                source: Source::Tenant(tenant),
                generation,
                event,
            } => self.on_gateway(tenant, generation, event).await,
            Msg::Gateway {
                source: Source::Shared,
                generation,
                event,
            } => self.on_shared_gateway(generation, event).await,
            Msg::Retry {
                source: Source::Tenant(tenant),
                generation,
            } => {
                if self.current(tenant, generation) {
                    self.connect(tenant).await;
                }
            }
            Msg::Retry {
                source: Source::Shared,
                generation,
            } => {
                if self
                    .sbot
                    .as_ref()
                    .is_some_and(|s| s.generation == generation)
                {
                    self.start_shared().await;
                }
            }
            Msg::LeaveIfUnclaimed(guild) => self.leave_if_unclaimed(guild).await,
            Msg::Reconcile(done) => {
                let changes = self.reconcile().await;
                let _ = done.send(changes);
            }
            Msg::Heartbeat => self.heartbeat().await,
            Msg::Flush(done) => {
                // Writes of earlier messages are done; this one changes
                // nothing.
                let _ = done.send(());
            }
            // Handled by `run`.
            Msg::Stop(done) => {
                let _ = done.send(());
            }
        }
    }

    fn current(&self, tenant: TenantId, generation: u64) -> bool {
        self.entries
            .get(&tenant)
            .is_some_and(|e| e.generation == generation)
    }

    fn set_view(&self, tenant: TenantId, f: impl FnOnce(&mut BotStatusView)) {
        let mut status = self.shared.status.write().expect("status lock");
        let view = status
            .entry(tenant)
            .or_insert_with(|| BotStatusView::with_state(BotConnectionState::NotRegistered));
        f(view);
    }

    fn set_state(&self, tenant: TenantId, state: BotConnectionState) {
        self.set_view(tenant, |v| v.state = state);
    }

    async fn on_event(&mut self, event: SupervisorEvent) {
        match event {
            SupervisorEvent::BotChanged(t) => {
                self.connect(t).await;
                // Registering from the shared bot released the claims.
                self.invalidate_shared(t);
                self.resync_shared().await;
            }
            SupervisorEvent::Resumed(t) => {
                self.connect(t).await;
                self.invalidate_shared(t);
            }
            SupervisorEvent::Suspended(t) => {
                self.disconnect(t);
                // Keep showing "not registered" for tenants without a bot.
                if self.entries.contains_key(&t) {
                    self.set_state(t, BotConnectionState::Suspended);
                }
                // Claims are kept; the resolver ignores a suspended tenant.
                self.invalidate_shared(t);
                tracing::info!(tenant_id = %t, "tenant suspended; bot offline");
            }
            SupervisorEvent::Deleted(t) => {
                self.disconnect(t);
                self.forget(t);
                self.invalidate_shared(t);
                // Its claims went with it: leave those guilds.
                self.resync_shared().await;
                tracing::info!(tenant_id = %t, "tenant deleted; bot offline");
            }
            SupervisorEvent::GuildsChanged(t) => self.guilds_changed(t).await,
            SupervisorEvent::SharedGuildsChanged(t) => {
                self.invalidate_shared(t);
                self.resync_shared().await;
            }
        }
    }

    /// Removes the tenant's entry and status: it has no bot (any more).
    fn forget(&mut self, tenant: TenantId) {
        self.entries.remove(&tenant);
        self.shared
            .status
            .write()
            .expect("status lock")
            .remove(&tenant);
        self.shared.own.write().expect("own lock").remove(&tenant);
    }

    /// Closes the tenant's connection (if any) and invalidates its pending
    /// events and retries. The entry itself is kept.
    fn disconnect(&mut self, tenant: TenantId) {
        self.next_generation += 1;
        let generation = self.next_generation;
        if let Some(entry) = self.entries.get_mut(&tenant) {
            entry.generation = generation;
            entry.guilds.clear();
            if let Some(conn) = entry.conn.take() {
                conn.shutdown();
            }
        }
        self.shared.apis.write().expect("api lock").remove(&tenant);
        self.set_view(tenant, |v| {
            v.guilds.clear();
            v.connected_at = None;
        });
    }

    /// (Re)connects the tenant with its current token, or records why not.
    async fn connect(&mut self, tenant: TenantId) {
        self.disconnect(tenant);
        let record = match self.registry.load(tenant).await {
            Ok(Some(record)) => record,
            Ok(None) => {
                self.forget(tenant);
                return;
            }
            Err(e) => {
                tracing::error!(tenant_id = %tenant, error = %e, "cannot load tenant bot");
                self.ensure_entry(tenant, BotStatus::Active);
                self.set_state(tenant, BotConnectionState::Connecting);
                self.schedule_retry(tenant);
                return;
            }
        };
        let entry = self.ensure_entry(tenant, record.bot_status);
        entry.db_status = record.bot_status;
        if record.tenant_status != TenantStatus::Active {
            self.set_state(tenant, BotConnectionState::Suspended);
            return;
        }
        if record.bot_status == BotStatus::Invalid {
            self.set_state(tenant, BotConnectionState::Invalid);
            return;
        }
        let allowed_guilds = match self.registry.allowed_guilds(tenant).await {
            Ok(guilds) => guilds,
            Err(e) => {
                tracing::error!(tenant_id = %tenant, error = %e, "cannot load allowed guilds");
                self.set_state(tenant, BotConnectionState::Connecting);
                self.schedule_retry(tenant);
                return;
            }
        };
        let generation = self.entries[&tenant].generation;
        let token = record.token.clone();
        let conn = self.connector.connect(BotSession {
            tenant,
            token: record.token,
            allowed_guilds: allowed_guilds.clone(),
            events: EventSink {
                tx: self.tx.clone(),
                source: Source::Tenant(tenant),
                generation,
            },
        });
        if let Some(api) = conn.api() {
            self.shared
                .apis
                .write()
                .expect("api lock")
                .insert(tenant, api);
        }
        let entry = self.entries.get_mut(&tenant).expect("entry exists");
        entry.conn = Some(conn);
        entry.token = Some(token);
        entry.allowed_guilds = allowed_guilds;
        self.set_state(tenant, BotConnectionState::Connecting);
        tracing::info!(tenant_id = %tenant, "connecting tenant bot");
    }

    fn ensure_entry(&mut self, tenant: TenantId, db_status: BotStatus) -> &mut Entry {
        self.shared.own.write().expect("own lock").insert(tenant);
        let generation = self.next_generation;
        self.entries.entry(tenant).or_insert_with(|| Entry {
            generation,
            conn: None,
            token: None,
            allowed_guilds: Vec::new(),
            guilds: BTreeMap::new(),
            db_status,
            failures: 0,
        })
    }

    fn backoff(&self, failures: u32) -> Duration {
        let exp = failures.saturating_sub(1).min(16);
        self.options
            .retry_base
            .saturating_mul(1u32 << exp)
            .min(self.options.retry_max)
    }

    fn spawn_retry(&self, source: Source, generation: u64, delay: Duration) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = tx.send(Msg::Retry { source, generation });
        });
    }

    fn schedule_retry(&mut self, tenant: TenantId) {
        let Some(entry) = self.entries.get_mut(&tenant) else {
            return;
        };
        entry.failures = entry.failures.saturating_add(1);
        let (failures, generation) = (entry.failures, entry.generation);
        let delay = self.backoff(failures);
        tracing::info!(tenant_id = %tenant, delay_secs = delay.as_secs_f64(), "retrying tenant bot later");
        self.spawn_retry(Source::Tenant(tenant), generation, delay);
    }

    /// See [`BotSupervisor::reconcile`]. A registry error leaves everything
    /// as it is (logged); the next reconcile tries again.
    async fn reconcile(&mut self) -> usize {
        let listed = match self.registry.tenants_with_bot().await {
            Ok(tenants) => tenants,
            Err(e) => {
                tracing::error!(error = %e, "reconcile: cannot list tenant bots");
                return 0;
            }
        };
        let mut tenants: BTreeSet<TenantId> = listed.iter().copied().collect();
        tenants.extend(self.entries.keys().copied());
        let mut changes = 0;
        for tenant in tenants {
            if self.reconcile_tenant(tenant).await {
                changes += 1;
            }
        }
        if self.reconcile_shared().await {
            changes += 1;
        }
        if changes > 0 {
            tracing::info!(changes, "reconcile corrected the bot connections");
        }
        changes
    }

    /// Brings one tenant's connection in line with the registry; `true`
    /// when something had to change.
    async fn reconcile_tenant(&mut self, tenant: TenantId) -> bool {
        let record = match self.registry.load(tenant).await {
            Ok(record) => record,
            Err(e) => {
                tracing::error!(tenant_id = %tenant, error = %e, "reconcile: cannot load tenant bot");
                return false;
            }
        };
        let state = self.status_of(tenant);
        let Some(record) = record else {
            // The bot (or the tenant) is gone.
            if !self.entries.contains_key(&tenant) {
                return false;
            }
            self.disconnect(tenant);
            self.forget(tenant);
            self.invalidate_shared(tenant);
            return true;
        };
        let Some(entry) = self.entries.get(&tenant) else {
            // A bot the supervisor never heard of.
            self.connect(tenant).await;
            return true;
        };
        let connected = entry.conn.is_some();
        let fix = if record.tenant_status != TenantStatus::Active {
            connected || state != BotConnectionState::Suspended
        } else if record.bot_status == BotStatus::Invalid {
            connected || state != BotConnectionState::Invalid
        } else if entry.token.as_ref().is_some_and(|t| *t != record.token) {
            // The token was replaced since the last connection.
            true
        } else if connected {
            false
        } else {
            // Not connected: fine while a retry is pending (`connecting`)
            // or Discord refused the intent; a resumed tenant or a bot
            // whose `invalid` status was cleared needs a connection.
            matches!(
                state,
                BotConnectionState::Suspended
                    | BotConnectionState::Invalid
                    | BotConnectionState::NotRegistered
            )
        };
        if fix {
            self.connect(tenant).await;
            self.invalidate_shared(tenant);
            return true;
        }
        if !connected {
            return false;
        }
        // Same connection: only the slash command guilds may differ.
        let allowed = match self.registry.allowed_guilds(tenant).await {
            Ok(guilds) => guilds,
            Err(e) => {
                tracing::error!(tenant_id = %tenant, error = %e, "reconcile: cannot load allowed guilds");
                return false;
            }
        };
        let current: BTreeSet<&String> = self.entries[&tenant].allowed_guilds.iter().collect();
        if current == allowed.iter().collect::<BTreeSet<_>>() {
            return false;
        }
        self.guilds_changed(tenant).await;
        true
    }

    /// Re-reads the shared bot's claims when it is connected; `true` when
    /// they differed from what its commands are registered for.
    async fn reconcile_shared(&mut self) -> bool {
        let Some(s) = self.sbot.as_ref() else {
            return false;
        };
        if s.conn.is_none() {
            return false;
        }
        let before = s.claims.clone();
        self.resync_shared().await;
        self.sbot.as_ref().is_some_and(|s| s.claims != before)
    }

    fn status_of(&self, tenant: TenantId) -> BotConnectionState {
        self.shared
            .status
            .read()
            .expect("status lock")
            .get(&tenant)
            .map_or(BotConnectionState::NotRegistered, |v| v.state)
    }

    async fn guilds_changed(&mut self, tenant: TenantId) {
        let Some(entry) = self.entries.get(&tenant) else {
            return;
        };
        if entry.conn.is_none() {
            return;
        }
        let new = match self.registry.allowed_guilds(tenant).await {
            Ok(guilds) => guilds,
            Err(e) => {
                tracing::error!(tenant_id = %tenant, error = %e, "cannot load allowed guilds");
                return;
            }
        };
        let Some(entry) = self.entries.get_mut(&tenant) else {
            return;
        };
        let clear: Vec<String> = entry
            .allowed_guilds
            .iter()
            .filter(|g| !new.contains(g))
            .cloned()
            .collect();
        if let Some(conn) = &entry.conn {
            conn.update_commands(new.clone(), clear);
        }
        entry.allowed_guilds = new;
    }

    async fn on_gateway(&mut self, tenant: TenantId, generation: u64, event: GatewayEvent) {
        if !self.current(tenant, generation) {
            return;
        }
        match event {
            GatewayEvent::Ready { .. } => {
                let entry = self.entries.get_mut(&tenant).expect("current entry");
                entry.failures = 0;
                let was = entry.db_status;
                entry.db_status = BotStatus::Active;
                self.set_view(tenant, |v| {
                    v.state = BotConnectionState::Connected;
                    v.connected_at = Some(Utc::now());
                    v.last_close = None;
                });
                tracing::info!(tenant_id = %tenant, "tenant bot connected");
                if was != BotStatus::Active {
                    // The intent was enabled since; the bot works again.
                    if let Err(e) = self.registry.set_status(tenant, BotStatus::Active).await {
                        tracing::error!(tenant_id = %tenant, error = %e, "cannot update bot status");
                    }
                }
            }
            GatewayEvent::GuildCreate { guild_id, name } => {
                let entry = self.entries.get_mut(&tenant).expect("current entry");
                entry.guilds.insert(guild_id, name);
                self.publish_guilds(tenant);
            }
            GatewayEvent::GuildDelete { guild_id } => {
                let entry = self.entries.get_mut(&tenant).expect("current entry");
                entry.guilds.remove(&guild_id);
                self.publish_guilds(tenant);
            }
            GatewayEvent::Closed(reason) => self.on_closed(tenant, reason).await,
        }
    }

    fn publish_guilds(&self, tenant: TenantId) {
        let guilds = guild_list(&self.entries[&tenant].guilds);
        self.set_view(tenant, |v| v.guilds = guilds);
    }

    async fn on_closed(&mut self, tenant: TenantId, reason: CloseReason) {
        // The connection is over: drop it and ignore anything else it says.
        self.disconnect(tenant);
        self.set_view(tenant, |v| v.last_close = Some(reason.clone()));
        let fatal = match &reason {
            CloseReason::AuthenticationFailed => {
                tracing::warn!(tenant_id = %tenant, "Discord rejected the bot token (4004); not retrying");
                Some((BotStatus::Invalid, BotConnectionState::Invalid))
            }
            CloseReason::DisallowedIntents => {
                tracing::warn!(
                    tenant_id = %tenant,
                    "Message Content Intent is disabled (4014); not retrying"
                );
                Some((BotStatus::IntentMissing, BotConnectionState::IntentMissing))
            }
            CloseReason::Other(detail) => {
                tracing::warn!(tenant_id = %tenant, detail = %detail, "tenant bot disconnected");
                None
            }
        };
        match fatal {
            Some((db_status, state)) => {
                if let Some(entry) = self.entries.get_mut(&tenant) {
                    entry.db_status = db_status;
                }
                self.set_state(tenant, state);
                if let Err(e) = self.registry.set_status(tenant, db_status).await {
                    tracing::error!(tenant_id = %tenant, error = %e, "cannot update bot status");
                }
            }
            None => {
                self.set_state(tenant, BotConnectionState::Connecting);
                self.schedule_retry(tenant);
            }
        }
    }

    // ----- shared bot ----------------------------------------------------

    /// Closes the shared connection (if any) and invalidates its pending
    /// events and retries.
    fn disconnect_shared(&mut self) {
        self.next_generation += 1;
        let generation = self.next_generation;
        let Some(s) = self.sbot.as_mut() else {
            return;
        };
        s.generation = generation;
        s.guilds.clear();
        if let Some(conn) = s.conn.take() {
            conn.shutdown();
        }
        *self.shared.shared_api.write().expect("api lock") = None;
        set_shared_view(&self.shared, |v| {
            v.guilds.clear();
            v.connected_at = None;
        });
    }

    /// Turns the shared bot off until the next start (`state` says why).
    fn disable_shared(&mut self, state: BotConnectionState, why: &str) {
        self.disconnect_shared();
        set_shared_view(&self.shared, |v| v.state = state);
        tracing::error!(reason = why, "the shared Discord bot is disabled");
    }

    fn schedule_shared_retry(&mut self) {
        let Some(s) = self.sbot.as_mut() else {
            return;
        };
        s.failures = s.failures.saturating_add(1);
        let (failures, generation) = (s.failures, s.generation);
        let delay = self.backoff(failures);
        tracing::info!(
            delay_secs = delay.as_secs_f64(),
            "retrying the shared bot later"
        );
        self.spawn_retry(Source::Shared, generation, delay);
    }

    /// Checks the shared bot's application (design D8) and (re)connects it
    /// with the current claims.
    async fn start_shared(&mut self) {
        if self.sbot.is_none() {
            return;
        }
        self.disconnect_shared();
        let s = self.sbot.as_ref().expect("shared bot");
        let checked = s.bot.applications.current_application(&s.bot.token).await;
        match checked {
            Err(RestError::Unauthorized) => {
                return self.disable_shared(
                    BotConnectionState::Invalid,
                    "Discord rejected the shared bot token (DISCORD_BOT_TOKEN)",
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot check the shared bot's application");
                set_shared_view(&self.shared, |v| v.state = BotConnectionState::Connecting);
                return self.schedule_shared_retry();
            }
            Ok(app) if app.id != s.bot.application_id => {
                return self.disable_shared(
                    BotConnectionState::Invalid,
                    "the shared bot token belongs to another Discord application than the console's ([console] client_id)",
                );
            }
            Ok(app) if !app.message_content_intent() => {
                return self.disable_shared(
                    BotConnectionState::IntentMissing,
                    "the console application's Message Content Intent is disabled",
                );
            }
            Ok(_) => {}
        }
        let claims = match s.bot.claims.claims().await {
            Ok(claims) => claims,
            Err(e) => {
                tracing::error!(error = %e, "cannot load the shared bot's claims");
                set_shared_view(&self.shared, |v| v.state = BotConnectionState::Connecting);
                return self.schedule_shared_retry();
            }
        };
        let new: BTreeMap<String, TenantId> = claims.into_iter().collect();
        let departures = load_departures(s.bot.claims.as_ref()).await;
        let session = SharedSession {
            token: s.bot.token.clone(),
            claimed_guilds: new.keys().cloned().collect(),
            events: EventSink {
                tx: self.tx.clone(),
                source: Source::Shared,
                generation: s.generation,
            },
        };
        let Some(conn) = self.connector.connect_shared(session) else {
            return self.disable_shared(
                BotConnectionState::Invalid,
                "this Discord connector cannot run the shared bot",
            );
        };
        *self.shared.shared_api.write().expect("api lock") = conn.api();
        let s = self.sbot.as_mut().expect("shared bot");
        // Claims released while the bot was offline: leave those guilds.
        let released: Vec<String> = s
            .claims
            .keys()
            .filter(|g| !new.contains_key(*g))
            .cloned()
            .collect();
        let claims = Arc::clone(&s.bot.claims);
        leave_released(conn.as_ref(), &new, released, departures.as_deref());
        s.claims = new;
        s.conn = Some(conn);
        clear_departures(claims.as_ref(), departures).await;
        set_shared_view(&self.shared, |v| v.state = BotConnectionState::Connecting);
        tracing::info!("connecting the shared bot");
    }

    fn invalidate_shared(&self, tenant: TenantId) {
        if let Some(conn) = self.sbot.as_ref().and_then(|s| s.conn.as_ref()) {
            conn.invalidate_tenant(tenant);
        }
    }

    /// Re-reads the claims: commands for new guilds, none for released
    /// ones, which the shared bot also leaves.
    async fn resync_shared(&mut self) {
        let Some(s) = self.sbot.as_ref() else {
            return;
        };
        if s.conn.is_none() {
            // Offline: the next start reads the claims (and leaves the
            // released guilds).
            return;
        }
        let claims = match s.bot.claims.claims().await {
            Ok(claims) => claims,
            Err(e) => {
                tracing::error!(error = %e, "cannot load the shared bot's claims");
                return;
            }
        };
        let new: BTreeMap<String, TenantId> = claims.into_iter().collect();
        let departures = load_departures(s.bot.claims.as_ref()).await;
        let s = self.sbot.as_mut().expect("shared bot");
        let Some(conn) = s.conn.as_ref() else {
            return;
        };
        let register: Vec<String> = new
            .keys()
            .filter(|g| !s.claims.contains_key(*g))
            .cloned()
            .collect();
        let released: Vec<String> = s
            .claims
            .keys()
            .filter(|g| !new.contains_key(*g))
            .cloned()
            .collect();
        // Tenants whose claims changed get a fresh state.
        let mut touched: HashSet<TenantId> = HashSet::new();
        for (guild, tenant) in &new {
            if s.claims.get(guild) != Some(tenant) {
                touched.insert(*tenant);
            }
        }
        for guild in &released {
            touched.insert(s.claims[guild]);
        }
        if !register.is_empty() || !released.is_empty() {
            tracing::info!(
                added = register.len(),
                released = released.len(),
                "shared bot claims changed"
            );
            conn.update_commands(register, released.clone());
        }
        leave_released(conn.as_ref(), &new, released, departures.as_deref());
        for tenant in touched {
            conn.invalidate_tenant(tenant);
        }
        s.claims = new;
        let claims = Arc::clone(&s.bot.claims);
        clear_departures(claims.as_ref(), departures).await;
    }

    async fn leave_if_unclaimed(&mut self, guild: String) {
        let Some(s) = self.sbot.as_ref() else {
            return;
        };
        if s.conn.is_none() || s.claims.contains_key(&guild) {
            return;
        }
        match s.bot.claims.claimed_by(&guild).await {
            Ok(None) => {
                if let Some(conn) = &s.conn {
                    tracing::info!(guild_id = %guild, "shared bot leaving an unclaimed guild");
                    conn.leave_guild(guild);
                }
            }
            Ok(Some(_)) => {}
            Err(e) => tracing::error!(guild_id = %guild, error = %e, "cannot read a guild claim"),
        }
    }

    async fn on_shared_gateway(&mut self, generation: u64, event: GatewayEvent) {
        let Some(s) = self.sbot.as_mut() else {
            return;
        };
        if s.generation != generation {
            return;
        }
        match event {
            GatewayEvent::Ready { .. } => {
                s.failures = 0;
                set_shared_view(&self.shared, |v| {
                    v.state = BotConnectionState::Connected;
                    v.connected_at = Some(Utc::now());
                    v.last_close = None;
                });
                tracing::info!("shared bot connected");
            }
            GatewayEvent::GuildCreate { guild_id, name } => {
                if !s.claims.contains_key(&guild_id) {
                    // Added without a claim (generic invite, or an install
                    // whose callback is still on its way): ignored, kept.
                    tracing::info!(guild_id = %guild_id, "shared bot is in an unclaimed guild");
                }
                s.guilds.insert(guild_id, name);
                let guilds = guild_list(&s.guilds);
                set_shared_view(&self.shared, |v| v.guilds = guilds);
            }
            GatewayEvent::GuildDelete { guild_id } => {
                s.guilds.remove(&guild_id);
                s.claims.remove(&guild_id);
                let guilds = guild_list(&s.guilds);
                set_shared_view(&self.shared, |v| v.guilds = guilds);
                let s = self.sbot.as_ref().expect("shared bot");
                match s.bot.claims.guild_removed(&guild_id).await {
                    Ok(Some(tenant)) => {
                        tracing::info!(tenant_id = %tenant, guild_id = %guild_id, "shared bot removed from a claimed guild; claim released");
                        if let Some(conn) = &s.conn {
                            conn.invalidate_tenant(tenant);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::error!(guild_id = %guild_id, error = %e, "cannot release the claim of a guild the shared bot left");
                    }
                }
            }
            GatewayEvent::Closed(reason) => self.on_shared_closed(reason),
        }
    }

    fn on_shared_closed(&mut self, reason: CloseReason) {
        self.disconnect_shared();
        set_shared_view(&self.shared, |v| v.last_close = Some(reason.clone()));
        match reason {
            CloseReason::AuthenticationFailed => self.disable_shared(
                BotConnectionState::Invalid,
                "Discord rejected the shared bot token (4004)",
            ),
            CloseReason::DisallowedIntents => self.disable_shared(
                BotConnectionState::IntentMissing,
                "the console application's Message Content Intent is disabled (4014)",
            ),
            CloseReason::Other(detail) => {
                tracing::warn!(detail = %detail, "shared bot disconnected");
                set_shared_view(&self.shared, |v| v.state = BotConnectionState::Connecting);
                self.schedule_shared_retry();
            }
        }
    }
}

/// Updates the shared bot's status view (if one is configured).
/// The store's pending departures; `None` (logged) if they cannot be read,
/// in which case they stay recorded for the next pass.
async fn load_departures(claims: &dyn SharedClaims) -> Option<Vec<String>> {
    match claims.pending_departures().await {
        Ok(guilds) => Some(guilds),
        Err(e) => {
            tracing::error!(error = %e, "cannot load the shared bot's pending departures");
            None
        }
    }
}

/// Leaves every guild that is released in memory or a pending departure
/// (design D5), each once, except those claimed in `claims`.
fn leave_released(
    conn: &dyn BotConnection,
    claims: &BTreeMap<String, TenantId>,
    released: Vec<String>,
    departures: Option<&[String]>,
) {
    let leave: BTreeSet<String> = released
        .into_iter()
        .chain(departures.unwrap_or_default().iter().cloned())
        .filter(|g| !claims.contains_key(g))
        .collect();
    for guild in leave {
        tracing::info!(guild_id = %guild, "shared bot leaving a released guild");
        conn.leave_guild(guild);
    }
}

/// Forgets the departures just left.
async fn clear_departures(claims: &dyn SharedClaims, departures: Option<Vec<String>>) {
    let Some(guilds) = departures.filter(|g| !g.is_empty()) else {
        return;
    };
    if let Err(e) = claims.clear_departures(&guilds).await {
        tracing::error!(error = %e, "cannot clear the shared bot's departures");
    }
}

fn set_shared_view(shared: &Shared, f: impl FnOnce(&mut BotStatusView)) {
    if let Some(view) = shared.shared_status.write().expect("status lock").as_mut() {
        f(view);
    }
}

fn guild_list(guilds: &BTreeMap<String, String>) -> Vec<BotGuild> {
    guilds
        .iter()
        .map(|(id, name)| BotGuild {
            id: id.clone(),
            name: name.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[derive(Clone)]
    struct FakeBot {
        tenant_status: TenantStatus,
        bot_status: BotStatus,
        token: String,
    }

    #[derive(Default)]
    struct FakeRegistry {
        bots: Mutex<HashMap<TenantId, FakeBot>>,
        guilds: Mutex<HashMap<TenantId, Vec<String>>>,
        status_writes: Mutex<Vec<(TenantId, BotStatus)>>,
    }

    impl FakeRegistry {
        fn add(
            &self,
            tenant: TenantId,
            tenant_status: TenantStatus,
            bot_status: BotStatus,
            token: &str,
        ) {
            self.bots.lock().unwrap().insert(
                tenant,
                FakeBot {
                    tenant_status,
                    bot_status,
                    token: token.into(),
                },
            );
        }

        fn update(&self, tenant: TenantId, f: impl FnOnce(&mut FakeBot)) {
            f(self.bots.lock().unwrap().get_mut(&tenant).unwrap());
        }

        fn writes(&self) -> Vec<(TenantId, BotStatus)> {
            self.status_writes.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl BotRegistry for FakeRegistry {
        async fn tenants_with_bot(&self) -> Result<Vec<TenantId>, BackendError> {
            Ok(self.bots.lock().unwrap().keys().copied().collect())
        }
        async fn load(&self, tenant: TenantId) -> Result<Option<BotRecord>, BackendError> {
            Ok(self.bots.lock().unwrap().get(&tenant).map(|b| BotRecord {
                tenant_status: b.tenant_status,
                bot_status: b.bot_status,
                token: SecretString::new(b.token.clone()),
            }))
        }
        async fn allowed_guilds(&self, tenant: TenantId) -> Result<Vec<String>, BackendError> {
            Ok(self
                .guilds
                .lock()
                .unwrap()
                .get(&tenant)
                .cloned()
                .unwrap_or_default())
        }
        async fn set_status(
            &self,
            tenant: TenantId,
            status: BotStatus,
        ) -> Result<(), BackendError> {
            self.status_writes.lock().unwrap().push((tenant, status));
            if let Some(b) = self.bots.lock().unwrap().get_mut(&tenant) {
                b.bot_status = status;
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeConn {
        closed: AtomicBool,
        updates: Mutex<Vec<(Vec<String>, Vec<String>)>>,
    }

    struct FakeHandle(Arc<FakeConn>);

    impl BotConnection for FakeHandle {
        fn shutdown(&self) {
            self.0.closed.store(true, Ordering::SeqCst);
        }
        fn update_commands(&self, register: Vec<String>, clear: Vec<String>) {
            self.0.updates.lock().unwrap().push((register, clear));
        }
    }

    struct Opened {
        tenant: TenantId,
        token: String,
        guilds: Vec<String>,
        events: EventSink,
        conn: Arc<FakeConn>,
    }

    #[derive(Default)]
    struct FakeConnector(Mutex<Vec<Opened>>);

    impl FakeConnector {
        /// Connections opened for `tenant`, oldest first.
        fn opened(&self, tenant: TenantId) -> Vec<(String, Vec<String>, EventSink, Arc<FakeConn>)> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|o| o.tenant == tenant)
                .map(|o| {
                    (
                        o.token.clone(),
                        o.guilds.clone(),
                        o.events.clone(),
                        o.conn.clone(),
                    )
                })
                .collect()
        }

        fn latest(&self, tenant: TenantId) -> (String, EventSink, Arc<FakeConn>) {
            let (token, _, events, conn) = self.opened(tenant).pop().expect("a connection");
            (token, events, conn)
        }
    }

    impl BotConnector for FakeConnector {
        fn connect(&self, session: BotSession) -> Box<dyn BotConnection> {
            let conn = Arc::new(FakeConn::default());
            self.0.lock().unwrap().push(Opened {
                tenant: session.tenant,
                token: session.token.expose().to_owned(),
                guilds: session.allowed_guilds,
                events: session.events,
                conn: conn.clone(),
            });
            Box::new(FakeHandle(conn))
        }
    }

    const RETRY: Duration = Duration::from_millis(20);

    fn start(registry: &Arc<FakeRegistry>, connector: &Arc<FakeConnector>) -> BotSupervisor {
        let (sup, _task) = BotSupervisor::spawn(
            registry.clone(),
            connector.clone(),
            SupervisorOptions {
                retry_base: RETRY,
                retry_max: RETRY * 4,
            },
        );
        sup
    }

    fn ready() -> GatewayEvent {
        GatewayEvent::Ready {
            bot_user_id: "1".into(),
        }
    }

    #[tokio::test]
    async fn start_connects_active_tenants_with_usable_bots() {
        let reg = Arc::new(FakeRegistry::default());
        let (active, suspended, invalid, intent) = (
            TenantId::random(),
            TenantId::random(),
            TenantId::random(),
            TenantId::random(),
        );
        reg.add(active, TenantStatus::Active, BotStatus::Active, "tok-a");
        reg.add(
            suspended,
            TenantStatus::Suspended,
            BotStatus::Active,
            "tok-s",
        );
        reg.add(invalid, TenantStatus::Active, BotStatus::Invalid, "tok-i");
        reg.add(
            intent,
            TenantStatus::Active,
            BotStatus::IntentMissing,
            "tok-m",
        );
        reg.guilds.lock().unwrap().insert(active, vec!["g1".into()]);
        let conn = Arc::new(FakeConnector::default());
        let sup = start(&reg, &conn);
        sup.flush().await;

        let opened = conn.opened(active);
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].0, "tok-a");
        assert_eq!(opened[0].1, vec!["g1".to_owned()]);
        assert!(conn.opened(suspended).is_empty());
        assert!(conn.opened(invalid).is_empty());
        // intent_missing is retried at start: the intent may be on by now.
        assert_eq!(conn.opened(intent).len(), 1);

        assert_eq!(sup.status(active).state, BotConnectionState::Connecting);
        assert_eq!(sup.status(suspended).state, BotConnectionState::Suspended);
        assert_eq!(sup.status(invalid).state, BotConnectionState::Invalid);
        assert_eq!(
            sup.status(TenantId::random()).state,
            BotConnectionState::NotRegistered
        );

        conn.latest(active).1.send(ready());
        conn.latest(intent).1.send(ready());
        sup.flush().await;
        assert_eq!(sup.status(active).state, BotConnectionState::Connected);
        assert!(sup.status(active).connected_at.is_some());
        // READY proves the intent is on again.
        assert_eq!(reg.writes(), vec![(intent, BotStatus::Active)]);
    }

    #[tokio::test]
    async fn token_replacement_reconnects_only_that_tenant() {
        let reg = Arc::new(FakeRegistry::default());
        let (a, b) = (TenantId::random(), TenantId::random());
        reg.add(a, TenantStatus::Active, BotStatus::Active, "old-token");
        reg.add(b, TenantStatus::Active, BotStatus::Active, "tok-b");
        let conn = Arc::new(FakeConnector::default());
        let sup = start(&reg, &conn);
        sup.flush().await;
        let (_, old_events, old_conn) = conn.latest(a);
        old_events.send(ready());
        conn.latest(b).1.send(ready());
        sup.flush().await;

        reg.update(a, |bot| bot.token = "new-token".into());
        sup.notify(SupervisorEvent::BotChanged(a));
        sup.flush().await;

        assert!(old_conn.closed.load(Ordering::SeqCst), "old bot closed");
        let (token, new_events, new_conn) = conn.latest(a);
        assert_eq!(token, "new-token");
        assert!(!new_conn.closed.load(Ordering::SeqCst));
        assert_eq!(sup.status(a).state, BotConnectionState::Connecting);

        // Late events of the replaced connection are ignored.
        old_events.send(ready());
        old_events.send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
        sup.flush().await;
        assert_eq!(sup.status(a).state, BotConnectionState::Connecting);
        assert!(reg.writes().is_empty());

        new_events.send(ready());
        sup.flush().await;
        assert_eq!(sup.status(a).state, BotConnectionState::Connected);

        // The other tenant was never touched.
        assert_eq!(conn.opened(b).len(), 1);
        assert!(!conn.latest(b).2.closed.load(Ordering::SeqCst));
        assert_eq!(sup.status(b).state, BotConnectionState::Connected);
    }

    #[tokio::test]
    async fn rejected_token_is_not_retried_and_does_not_affect_others() {
        let reg = Arc::new(FakeRegistry::default());
        let (a, b) = (TenantId::random(), TenantId::random());
        reg.add(a, TenantStatus::Active, BotStatus::Active, "revoked");
        reg.add(b, TenantStatus::Active, BotStatus::Active, "tok-b");
        let conn = Arc::new(FakeConnector::default());
        let sup = start(&reg, &conn);
        sup.flush().await;
        conn.latest(b).1.send(ready());
        conn.latest(a)
            .1
            .send(GatewayEvent::Closed(CloseReason::from_close_code(4004)));
        sup.flush().await;

        assert_eq!(sup.status(a).state, BotConnectionState::Invalid);
        assert_eq!(
            sup.status(a).last_close,
            Some(CloseReason::AuthenticationFailed)
        );
        assert_eq!(reg.writes(), vec![(a, BotStatus::Invalid)]);
        assert!(sup.api(a).is_none());

        tokio::time::sleep(RETRY * 6).await;
        sup.flush().await;
        assert_eq!(conn.opened(a).len(), 1, "no retry after 4004");
        assert_eq!(sup.status(b).state, BotConnectionState::Connected);
        assert!(!conn.latest(b).2.closed.load(Ordering::SeqCst));

        // A restart (or resume) keeps it offline until a new token arrives.
        sup.notify(SupervisorEvent::Resumed(a));
        sup.flush().await;
        assert_eq!(conn.opened(a).len(), 1);
        reg.update(a, |bot| {
            bot.token = "fresh".into();
            bot.bot_status = BotStatus::Active;
        });
        sup.notify(SupervisorEvent::BotChanged(a));
        sup.flush().await;
        assert_eq!(conn.latest(a).0, "fresh");
    }

    #[tokio::test]
    async fn disallowed_intents_are_not_retried() {
        let reg = Arc::new(FakeRegistry::default());
        let a = TenantId::random();
        reg.add(a, TenantStatus::Active, BotStatus::Active, "tok");
        let conn = Arc::new(FakeConnector::default());
        let sup = start(&reg, &conn);
        sup.flush().await;
        conn.latest(a)
            .1
            .send(GatewayEvent::Closed(CloseReason::from_close_code(4014)));
        sup.flush().await;
        assert_eq!(sup.status(a).state, BotConnectionState::IntentMissing);
        assert_eq!(reg.writes(), vec![(a, BotStatus::IntentMissing)]);
        tokio::time::sleep(RETRY * 6).await;
        sup.flush().await;
        assert_eq!(conn.opened(a).len(), 1);
    }

    #[tokio::test]
    async fn other_disconnects_are_retried_with_the_current_token() {
        let reg = Arc::new(FakeRegistry::default());
        let a = TenantId::random();
        reg.add(a, TenantStatus::Active, BotStatus::Active, "tok");
        let conn = Arc::new(FakeConnector::default());
        let sup = start(&reg, &conn);
        sup.flush().await;
        conn.latest(a)
            .1
            .send(GatewayEvent::Closed(CloseReason::Other("network".into())));
        sup.flush().await;
        assert_eq!(sup.status(a).state, BotConnectionState::Connecting);
        tokio::time::sleep(RETRY * 5).await;
        sup.flush().await;
        assert_eq!(conn.opened(a).len(), 2, "reconnected after back-off");
        assert!(reg.writes().is_empty());
    }

    #[tokio::test]
    async fn suspend_resume_and_delete() {
        let reg = Arc::new(FakeRegistry::default());
        let (a, b) = (TenantId::random(), TenantId::random());
        reg.add(a, TenantStatus::Active, BotStatus::Active, "tok-a");
        reg.add(b, TenantStatus::Active, BotStatus::Active, "tok-b");
        let conn = Arc::new(FakeConnector::default());
        let sup = start(&reg, &conn);
        sup.flush().await;
        let (_, events, first) = conn.latest(a);
        events.send(ready());
        events.send(GatewayEvent::GuildCreate {
            guild_id: "g1".into(),
            name: "Guild".into(),
        });
        sup.flush().await;
        assert_eq!(sup.status(a).guilds.len(), 1);

        reg.update(a, |bot| bot.tenant_status = TenantStatus::Suspended);
        sup.notify(SupervisorEvent::Suspended(a));
        sup.flush().await;
        assert!(first.closed.load(Ordering::SeqCst));
        assert_eq!(sup.status(a).state, BotConnectionState::Suspended);
        assert!(sup.status(a).guilds.is_empty());

        reg.update(a, |bot| bot.tenant_status = TenantStatus::Active);
        sup.notify(SupervisorEvent::Resumed(a));
        sup.flush().await;
        assert_eq!(conn.opened(a).len(), 2);
        let (_, events, second) = conn.latest(a);
        events.send(ready());
        sup.flush().await;
        assert_eq!(sup.status(a).state, BotConnectionState::Connected);

        reg.bots.lock().unwrap().remove(&a);
        sup.notify(SupervisorEvent::Deleted(a));
        sup.flush().await;
        assert!(second.closed.load(Ordering::SeqCst));
        assert_eq!(sup.status(a).state, BotConnectionState::NotRegistered);

        // B kept its single connection throughout.
        assert_eq!(conn.opened(b).len(), 1);
        assert!(!conn.latest(b).2.closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn removed_bot_goes_offline_as_not_registered() {
        let reg = Arc::new(FakeRegistry::default());
        let a = TenantId::random();
        reg.add(a, TenantStatus::Active, BotStatus::Active, "tok-a");
        let conn = Arc::new(FakeConnector::default());
        let sup = start(&reg, &conn);
        sup.flush().await;
        reg.bots.lock().unwrap().remove(&a);
        sup.notify(SupervisorEvent::BotChanged(a));
        sup.flush().await;
        assert!(conn.latest(a).2.closed.load(Ordering::SeqCst));
        assert_eq!(sup.status(a).state, BotConnectionState::NotRegistered);
    }

    #[tokio::test]
    async fn guild_presence_and_command_registration() {
        let reg = Arc::new(FakeRegistry::default());
        let a = TenantId::random();
        reg.add(a, TenantStatus::Active, BotStatus::Active, "tok-a");
        reg.guilds
            .lock()
            .unwrap()
            .insert(a, vec!["g1".into(), "g2".into()]);
        let conn = Arc::new(FakeConnector::default());
        let sup = start(&reg, &conn);
        sup.flush().await;
        let (_, events, c) = conn.latest(a);
        events.send(ready());
        for (id, name) in [("g2", "Two"), ("g9", "Nine"), ("g1", "One")] {
            events.send(GatewayEvent::GuildCreate {
                guild_id: id.into(),
                name: name.into(),
            });
        }
        events.send(GatewayEvent::GuildDelete {
            guild_id: "g9".into(),
        });
        sup.flush().await;
        let ids: Vec<_> = sup.status(a).guilds.into_iter().map(|g| g.id).collect();
        assert_eq!(ids, vec!["g1", "g2"]);

        reg.guilds
            .lock()
            .unwrap()
            .insert(a, vec!["g2".into(), "g3".into()]);
        sup.notify(SupervisorEvent::GuildsChanged(a));
        sup.flush().await;
        assert_eq!(
            c.updates.lock().unwrap().clone(),
            vec![(
                vec!["g2".to_owned(), "g3".to_owned()],
                vec!["g1".to_owned()]
            )]
        );
        assert!(!c.closed.load(Ordering::SeqCst), "no reconnect needed");
    }

    #[test]
    fn tenant_events_map_to_supervisor_events() {
        let t = TenantId::random();
        assert_eq!(
            SupervisorEvent::from_tenant_event(t, TenantEventKind::BotChanged),
            Some(SupervisorEvent::BotChanged(t))
        );
        assert_eq!(
            SupervisorEvent::from_tenant_event(t, TenantEventKind::QuotaChanged),
            None
        );
    }

    // ----- discord_connections (inbound-ingress-split D8) ---------------

    /// A supervisor reporting to an in-memory store's `discord_connections`.
    async fn start_reporting(
        registry: &Arc<FakeRegistry>,
        connector: &Arc<FakeConnector>,
        heartbeat: Duration,
    ) -> (BotSupervisor, Store) {
        let store = Store::open_in_memory().await.unwrap();
        let (sup, _task) = BotSupervisor::spawn_reporting(
            registry.clone(),
            connector.clone(),
            SupervisorOptions {
                retry_base: RETRY,
                retry_max: RETRY * 4,
            },
            None,
            Some(ConnectionReport {
                states: Arc::new(StoreConnectionStates::new(store.clone())),
                heartbeat,
            }),
        );
        (sup, store)
    }

    async fn row(store: &Store, tenant: TenantId) -> Option<agents_store::DiscordConnection> {
        store
            .discord_connections()
            .get(&own_connection(tenant))
            .await
            .unwrap()
    }

    fn guild(id: &str, name: &str) -> ConnectionGuild {
        ConnectionGuild {
            id: id.into(),
            name: name.into(),
        }
    }

    const NO_HEARTBEAT: Duration = Duration::from_secs(3600);

    #[tokio::test]
    async fn connection_rows_follow_state_and_guilds() {
        let reg = Arc::new(FakeRegistry::default());
        let (a, suspended) = (TenantId::random(), TenantId::random());
        reg.add(a, TenantStatus::Active, BotStatus::Active, "tok-a");
        reg.add(
            suspended,
            TenantStatus::Suspended,
            BotStatus::Active,
            "tok-s",
        );
        let conn = Arc::new(FakeConnector::default());
        let (sup, store) = start_reporting(&reg, &conn, NO_HEARTBEAT).await;
        sup.flush().await;

        let r = row(&store, a).await.unwrap();
        assert_eq!(r.status, ConnectionStatus::Connecting);
        assert!(r.guilds.is_empty());
        assert_eq!(
            row(&store, suspended).await.unwrap().status,
            ConnectionStatus::Suspended
        );

        let (_, events, _) = conn.latest(a);
        events.send(ready());
        events.send(GatewayEvent::GuildCreate {
            guild_id: "g2".into(),
            name: "Two".into(),
        });
        events.send(GatewayEvent::GuildCreate {
            guild_id: "g1".into(),
            name: "One".into(),
        });
        sup.flush().await;
        let r = row(&store, a).await.unwrap();
        assert_eq!(r.status, ConnectionStatus::Connected);
        assert_eq!(r.guilds, [guild("g1", "One"), guild("g2", "Two")]);

        events.send(GatewayEvent::GuildDelete {
            guild_id: "g2".into(),
        });
        sup.flush().await;
        assert_eq!(row(&store, a).await.unwrap().guilds, [guild("g1", "One")]);

        // 4004: invalid, and the bot status write is unchanged.
        events.send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
        sup.flush().await;
        let r = row(&store, a).await.unwrap();
        assert_eq!(r.status, ConnectionStatus::Invalid);
        assert!(r.guilds.is_empty());
        assert_eq!(reg.writes(), vec![(a, BotStatus::Invalid)]);

        // Deleting the tenant removes its row.
        reg.bots.lock().unwrap().remove(&a);
        sup.notify(SupervisorEvent::Deleted(a));
        sup.flush().await;
        assert!(row(&store, a).await.is_none());
        assert!(row(&store, suspended).await.is_some());
    }

    #[tokio::test]
    async fn connection_rows_for_intent_missing_suspend_and_removed_bot() {
        let reg = Arc::new(FakeRegistry::default());
        let (a, b) = (TenantId::random(), TenantId::random());
        reg.add(a, TenantStatus::Active, BotStatus::Active, "tok-a");
        reg.add(b, TenantStatus::Active, BotStatus::Active, "tok-b");
        let conn = Arc::new(FakeConnector::default());
        let (sup, store) = start_reporting(&reg, &conn, NO_HEARTBEAT).await;
        sup.flush().await;

        conn.latest(a)
            .1
            .send(GatewayEvent::Closed(CloseReason::DisallowedIntents));
        sup.flush().await;
        assert_eq!(
            row(&store, a).await.unwrap().status,
            ConnectionStatus::IntentMissing
        );

        reg.update(b, |bot| bot.tenant_status = TenantStatus::Suspended);
        sup.notify(SupervisorEvent::Suspended(b));
        sup.flush().await;
        assert_eq!(
            row(&store, b).await.unwrap().status,
            ConnectionStatus::Suspended
        );

        // Bot removed: forgotten, so the row goes too.
        reg.bots.lock().unwrap().remove(&b);
        sup.notify(SupervisorEvent::BotChanged(b));
        sup.flush().await;
        assert!(row(&store, b).await.is_none());
    }

    #[tokio::test]
    async fn heartbeat_refreshes_rows() {
        let reg = Arc::new(FakeRegistry::default());
        let a = TenantId::random();
        reg.add(a, TenantStatus::Active, BotStatus::Active, "tok-a");
        let conn = Arc::new(FakeConnector::default());
        let (sup, store) = start_reporting(&reg, &conn, Duration::from_millis(50)).await;
        sup.flush().await;
        let first = row(&store, a).await.unwrap().updated_at;
        // `updated_at` is stored to the second.
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        sup.flush().await;
        let later = row(&store, a).await.unwrap();
        assert!(later.updated_at > first, "{first} -> {}", later.updated_at);
        assert_eq!(later.status, ConnectionStatus::Connecting, "state kept");
    }

    #[tokio::test]
    async fn heartbeat_corrects_a_row_another_process_overwrote() {
        let reg = Arc::new(FakeRegistry::default());
        let a = TenantId::random();
        reg.add(a, TenantStatus::Active, BotStatus::Active, "tok-a");
        let conn = Arc::new(FakeConnector::default());
        let (sup, store) = start_reporting(&reg, &conn, Duration::from_millis(50)).await;
        sup.flush().await;
        let mine = row(&store, a).await.unwrap();
        // A stopping process marks the same connection offline.
        store
            .discord_connections()
            .upsert(
                &own_connection(a),
                ConnectionStatus::Offline,
                &[],
                Utc::now(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        sup.flush().await;
        let fixed = row(&store, a).await.unwrap();
        assert_eq!(
            fixed.status, mine.status,
            "status rewritten by the heartbeat"
        );
        assert_eq!(
            fixed.guilds, mine.guilds,
            "guilds rewritten by the heartbeat"
        );
    }

    #[tokio::test]
    async fn stale_rows_are_removed_at_start_and_stop_reports_offline() {
        let reg = Arc::new(FakeRegistry::default());
        let a = TenantId::random();
        reg.add(a, TenantStatus::Active, BotStatus::Active, "tok-a");
        let conn = Arc::new(FakeConnector::default());
        let store = Store::open_in_memory().await.unwrap();
        let gone = own_connection(TenantId::random());
        store
            .discord_connections()
            .upsert(&gone, ConnectionStatus::Connected, &[], Utc::now())
            .await
            .unwrap();
        let (sup, _task) = BotSupervisor::spawn_reporting(
            reg.clone(),
            conn.clone(),
            SupervisorOptions::default(),
            None,
            Some(ConnectionReport::new(Arc::new(StoreConnectionStates::new(
                store.clone(),
            )))),
        );
        sup.flush().await;
        assert!(
            store
                .discord_connections()
                .get(&gone)
                .await
                .unwrap()
                .is_none(),
            "row of a tenant without a bot removed"
        );
        conn.latest(a).1.send(ready());
        conn.latest(a).1.send(GatewayEvent::GuildCreate {
            guild_id: "g".into(),
            name: "G".into(),
        });
        sup.flush().await;
        assert_eq!(
            row(&store, a).await.unwrap().status,
            ConnectionStatus::Connected
        );

        sup.stop().await;
        let r = row(&store, a).await.unwrap();
        assert_eq!(r.status, ConnectionStatus::Offline);
        assert!(r.guilds.is_empty());
    }

    #[test]
    fn console_states_map_to_stored_statuses() {
        assert_eq!(connection_status(BotConnectionState::NotRegistered), None);
        for (state, status) in [
            (BotConnectionState::Connecting, ConnectionStatus::Connecting),
            (BotConnectionState::Connected, ConnectionStatus::Connected),
            (BotConnectionState::Invalid, ConnectionStatus::Invalid),
            (
                BotConnectionState::IntentMissing,
                ConnectionStatus::IntentMissing,
            ),
            (BotConnectionState::Suspended, ConnectionStatus::Suspended),
        ] {
            assert_eq!(connection_status(state), Some(status));
        }
    }

    /// Changes made without an event are fixed by the reconcile; matching
    /// connections are left alone.
    #[tokio::test]
    async fn reconcile_fixes_only_what_differs() {
        let reg = Arc::new(FakeRegistry::default());
        let (keep, suspend, resume, replace, guilds, gone, added) = (
            TenantId::random(),
            TenantId::random(),
            TenantId::random(),
            TenantId::random(),
            TenantId::random(),
            TenantId::random(),
            TenantId::random(),
        );
        for t in [keep, suspend, replace, guilds, gone] {
            reg.add(t, TenantStatus::Active, BotStatus::Active, "tok");
        }
        reg.add(resume, TenantStatus::Suspended, BotStatus::Active, "tok");
        reg.guilds.lock().unwrap().insert(guilds, vec!["g1".into()]);
        let conn = Arc::new(FakeConnector::default());
        let sup = start(&reg, &conn);
        sup.flush().await;
        for t in [keep, suspend, replace, guilds, gone] {
            conn.latest(t).1.send(ready());
        }
        sup.flush().await;

        // Nothing changed: nothing happens.
        assert_eq!(sup.reconcile().await, 0);
        assert_eq!(conn.opened(keep).len(), 1);

        // Changes written to the database without any event.
        reg.update(suspend, |b| b.tenant_status = TenantStatus::Suspended);
        reg.update(resume, |b| b.tenant_status = TenantStatus::Active);
        reg.update(replace, |b| b.token = "new".into());
        reg.guilds
            .lock()
            .unwrap()
            .insert(guilds, vec!["g1".into(), "g2".into()]);
        reg.bots.lock().unwrap().remove(&gone);
        reg.add(added, TenantStatus::Active, BotStatus::Active, "tok-new");

        assert_eq!(sup.reconcile().await, 6);
        // Untouched.
        assert_eq!(conn.opened(keep).len(), 1);
        assert!(!conn.latest(keep).2.closed.load(Ordering::SeqCst));
        assert_eq!(sup.status(keep).state, BotConnectionState::Connected);
        // Suspended: offline.
        assert!(conn.latest(suspend).2.closed.load(Ordering::SeqCst));
        assert_eq!(sup.status(suspend).state, BotConnectionState::Suspended);
        // Resumed: connected.
        assert_eq!(conn.opened(resume).len(), 1);
        // Replaced token: reconnected with it.
        assert_eq!(conn.latest(replace).0, "new");
        assert_eq!(conn.opened(replace).len(), 2);
        // Guilds: commands updated on the same connection.
        assert_eq!(conn.opened(guilds).len(), 1);
        assert_eq!(
            conn.latest(guilds).2.updates.lock().unwrap().clone(),
            vec![(vec!["g1".to_owned(), "g2".to_owned()], Vec::new())]
        );
        // Removed bot: disconnected and forgotten.
        assert!(conn.latest(gone).2.closed.load(Ordering::SeqCst));
        assert_eq!(sup.status(gone).state, BotConnectionState::NotRegistered);
        // New bot: connected.
        assert_eq!(conn.latest(added).0, "tok-new");

        // A second pass finds nothing left to fix.
        assert_eq!(sup.reconcile().await, 0);
    }

    /// A bot refused by Discord (4004 / 4014) or waiting for a retry is not
    /// reconnected by the reconcile.
    #[tokio::test]
    async fn reconcile_leaves_refused_and_retrying_bots_alone() {
        let reg = Arc::new(FakeRegistry::default());
        let (invalid, intent, retrying) =
            (TenantId::random(), TenantId::random(), TenantId::random());
        for t in [invalid, intent, retrying] {
            reg.add(t, TenantStatus::Active, BotStatus::Active, "tok");
        }
        let conn = Arc::new(FakeConnector::default());
        let (sup, _task) = BotSupervisor::spawn(
            reg.clone(),
            conn.clone(),
            SupervisorOptions {
                retry_base: Duration::from_secs(60),
                retry_max: Duration::from_secs(60),
            },
        );
        sup.flush().await;
        conn.latest(invalid)
            .1
            .send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
        conn.latest(intent)
            .1
            .send(GatewayEvent::Closed(CloseReason::DisallowedIntents));
        conn.latest(retrying)
            .1
            .send(GatewayEvent::Closed(CloseReason::Other("reset".into())));
        sup.flush().await;

        assert_eq!(sup.reconcile().await, 0);
        for t in [invalid, intent, retrying] {
            assert_eq!(conn.opened(t).len(), 1);
        }
        assert_eq!(sup.status(invalid).state, BotConnectionState::Invalid);
        assert_eq!(sup.status(intent).state, BotConnectionState::IntentMissing);
        assert_eq!(sup.status(retrying).state, BotConnectionState::Connecting);
    }
}
