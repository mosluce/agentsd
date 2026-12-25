//! Outbound Discord access without any gateway connection
//! (inbound-ingress-split D9).
//!
//! [`DiscordApis`] replaces `BotSupervisor::api`: the worker no longer runs
//! the gateway, and Discord's REST API does not need one.
//!
//! - An `own` mode tenant (one with a registered bot) gets a REST client
//!   built from its decrypted token, cached per tenant. The cache is
//!   refreshed by [`DiscordApis::invalidate`], which the platform calls on
//!   the tenant's bot, suspension, resumption and deletion events. A tenant
//!   that is not active, or whose token Discord rejected (status
//!   `invalid`), gets `None`; it never falls back to the shared bot.
//! - Any other tenant is served by the platform shared bot (when
//!   configured), confined to the guilds the [`TenantResolver`] maps to it
//!   ([`SharedTenantApi`], with the [`ChannelGuilds`] cache).
//!
//! Until [`DiscordApis::refresh_all`] has listed the tenants with a bot, a
//! tenant's mode is unknown and no shared client is handed out (the same
//! rule the supervisor had).
//!
//! Tokens are only handed to the HTTP clients: never logged or returned.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use agents_core::{TenantId, TenantStatus};
use agents_store::{BotStatus, SecretString};
use async_trait::async_trait;
use serenity::all::{Http, HttpBuilder};

use crate::adapter::SerenityApi;
use crate::api::DiscordApi;
use crate::backend::BackendError;
use crate::resolver::TenantResolver;
use crate::rest::{DISCORD_API_BASE, DiscordRest, RestError};
use crate::shared_api::{ChannelGuilds, SharedTenantApi};
use crate::supervisor::{BotRecord, BotRegistry, SharedClaims};

/// The platform shared bot as far as outbound messages are concerned.
pub struct SharedRestBot {
    /// The shared bot's token (`DISCORD_BOT_TOKEN`).
    pub token: SecretString,
    /// Confines `shared` mode tenants' messages to their guilds.
    pub resolver: Arc<dyn TenantResolver>,
    /// The guild claims, for [`DiscordApis::leave_if_unclaimed`].
    pub claims: Arc<dyn SharedClaims>,
}

impl std::fmt::Debug for SharedRestBot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedRestBot")
            .field("token", &"<redacted>")
            .finish_non_exhaustive()
    }
}

struct SharedState {
    token: SecretString,
    resolver: Arc<dyn TenantResolver>,
    claims: Arc<dyn SharedClaims>,
    /// The shared bot's REST client, not confined to any tenant.
    api: Arc<dyn DiscordApi>,
}

/// The REST clients the worker sends with. Cheap to share (`Arc`).
pub struct DiscordApis {
    registry: Arc<dyn BotRegistry>,
    /// `Some`: requests go to this base URL instead of Discord (tests).
    proxy: Option<String>,
    rest: DiscordRest,
    /// `own` mode tenants: their client, or `None` when they may not send
    /// (not active, token invalid).
    own: RwLock<HashMap<TenantId, Option<Arc<dyn DiscordApi>>>>,
    /// Bumped by every single-tenant update, so a full refresh that raced
    /// with one starts over.
    generation: AtomicU64,
    ready: AtomicBool,
    shared: Option<SharedState>,
    channels: Arc<ChannelGuilds>,
}

impl DiscordApis {
    /// `registry` gives the tenants' bots (decrypted tokens); `shared` is
    /// the platform shared bot, if configured. Call
    /// [`DiscordApis::refresh_all`] before use.
    pub fn new(registry: Arc<dyn BotRegistry>, shared: Option<SharedRestBot>) -> Self {
        Self::build(registry, shared, None)
    }

    /// Like [`DiscordApis::new`], with every request sent to `base` (e.g.
    /// `http://127.0.0.1:3000`) instead of `https://discord.com` (tests:
    /// a local mock server).
    pub fn with_proxy(
        registry: Arc<dyn BotRegistry>,
        shared: Option<SharedRestBot>,
        base: impl Into<String>,
    ) -> Self {
        Self::build(registry, shared, Some(base.into()))
    }

    fn build(
        registry: Arc<dyn BotRegistry>,
        shared: Option<SharedRestBot>,
        proxy: Option<String>,
    ) -> Self {
        let proxy = proxy.map(|p| p.trim_end_matches('/').to_owned());
        let rest = match &proxy {
            Some(base) => DiscordRest::new().with_api_base(format!(
                "{base}{}",
                DISCORD_API_BASE.trim_start_matches("https://discord.com")
            )),
            None => DiscordRest::new(),
        };
        let shared = shared.map(|s| SharedState {
            api: rest_api(&s.token, proxy.as_deref()),
            token: s.token,
            resolver: s.resolver,
            claims: s.claims,
        });
        Self {
            registry,
            proxy,
            rest,
            own: RwLock::new(HashMap::new()),
            generation: AtomicU64::new(0),
            ready: AtomicBool::new(false),
            shared,
            channels: Arc::new(ChannelGuilds::new()),
        }
    }

    /// The client of an `own` mode tenant's bot record.
    fn own_client(&self, record: &BotRecord) -> Option<Arc<dyn DiscordApi>> {
        let usable =
            record.tenant_status == TenantStatus::Active && record.bot_status != BotStatus::Invalid;
        usable.then(|| rest_api(&record.token, self.proxy.as_deref()))
    }

    /// Reads every tenant with a registered bot and rebuilds the cache. On
    /// success the tenants' modes are known (shared clients are handed
    /// out from then on).
    pub async fn refresh_all(&self) -> Result<(), BackendError> {
        loop {
            let generation = self.generation.load(Ordering::Acquire);
            let mut own = HashMap::new();
            for tenant in self.registry.tenants_with_bot().await? {
                if let Some(record) = self.registry.load(tenant).await? {
                    own.insert(tenant, self.own_client(&record));
                }
            }
            let mut map = self.own.write().expect("apis lock");
            if self.generation.load(Ordering::Acquire) != generation {
                // A tenant was updated meanwhile: read again.
                continue;
            }
            *map = own;
            self.ready.store(true, Ordering::Release);
            return Ok(());
        }
    }

    /// Re-reads `tenant`'s bot. Call it on the tenant's `bot_changed`,
    /// `suspended`, `resumed` and `deleted` events. A failed read keeps the
    /// current entry (logged).
    pub async fn invalidate(&self, tenant: TenantId) {
        match self.registry.load(tenant).await {
            Ok(record) => {
                let entry = record.map(|r| self.own_client(&r));
                let mut map = self.own.write().expect("apis lock");
                self.generation.fetch_add(1, Ordering::AcqRel);
                match entry {
                    Some(client) => map.insert(tenant, client),
                    None => map.remove(&tenant),
                };
            }
            Err(e) => {
                tracing::warn!(tenant_id = %tenant, error = %e, "cannot re-read the tenant's bot");
            }
        }
    }

    /// Whether `tenant` is served by the shared bot: no bot of its own
    /// (as last read) and a shared bot is configured.
    pub fn uses_shared_bot(&self, tenant: TenantId) -> bool {
        self.shared.is_some()
            && self.ready.load(Ordering::Acquire)
            && !self.own.read().expect("apis lock").contains_key(&tenant)
    }

    /// REST access for the tenant's outbound messages: its own bot; for a
    /// `shared` mode tenant the shared bot confined to the tenant's guilds
    /// and direct messages. `None` for an `own` tenant that may not send,
    /// and without a shared bot.
    pub fn api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        if let Some(entry) = self.own.read().expect("apis lock").get(&tenant) {
            return entry.clone();
        }
        if !self.uses_shared_bot(tenant) {
            return None;
        }
        let shared = self.shared.as_ref()?;
        Some(Arc::new(SharedTenantApi::new(
            shared.api.clone(),
            tenant,
            shared.resolver.clone(),
            self.channels.clone(),
        )))
    }

    /// The client of `tenant`'s own bot (never the shared bot), reading the
    /// tenant's bot first when it is not cached yet (a bot registered just
    /// before its first event).
    pub async fn own_api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        if let Some(entry) = self.own.read().expect("apis lock").get(&tenant) {
            return entry.clone();
        }
        self.invalidate(tenant).await;
        self.own
            .read()
            .expect("apis lock")
            .get(&tenant)
            .cloned()
            .flatten()
    }

    /// The shared bot's client, not confined to any tenant: for events
    /// the shared bot received, which are resolved to a tenant first.
    pub fn shared_bot_api(&self) -> Option<Arc<dyn DiscordApi>> {
        self.shared.as_ref().map(|s| s.api.clone())
    }

    /// Makes the shared bot leave `guild_id` unless some tenant has claimed
    /// it (e.g. after an install whose claim was refused). Returns whether
    /// it left; failures are logged.
    pub async fn leave_if_unclaimed(&self, guild_id: &str) -> bool {
        let Some(shared) = &self.shared else {
            return false;
        };
        match shared.claims.claimed_by(guild_id).await {
            Ok(None) => {}
            Ok(Some(_)) => return false,
            Err(e) => {
                tracing::warn!(guild_id = %guild_id, error = %e, "cannot read the guild's claim; not leaving");
                return false;
            }
        }
        match self.rest.leave_guild(shared.token.expose(), guild_id).await {
            Ok(()) => {
                tracing::info!(guild_id = %guild_id, "shared bot left an unclaimed guild");
                true
            }
            Err(RestError::NotFound) => false,
            Err(e) => {
                tracing::warn!(guild_id = %guild_id, error = %e, "cannot leave the guild");
                false
            }
        }
    }
}

/// A REST-only client for `token`.
fn rest_api(token: &SecretString, proxy: Option<&str>) -> Arc<dyn DiscordApi> {
    let http = match proxy {
        Some(base) => HttpBuilder::new(token.expose())
            .proxy(base)
            .ratelimiter_disabled(true)
            .build(),
        None => Http::new(token.expose()),
    };
    Arc::new(SerenityApi::new(Arc::new(http), None))
}

/// The bot clients the Discord dispatch sends with
/// ([`crate::DiscordDispatch`]); [`DiscordApis`] in production.
#[async_trait]
pub trait ConnectionApis: Send + Sync {
    /// The client of `tenant`'s own bot; `None` when it may not send.
    async fn own_api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>>;
    /// The shared bot's client, not confined to any tenant.
    fn shared_bot_api(&self) -> Option<Arc<dyn DiscordApi>>;
}

#[async_trait]
impl ConnectionApis for DiscordApis {
    async fn own_api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        DiscordApis::own_api(self, tenant).await
    }

    fn shared_bot_api(&self) -> Option<Arc<dyn DiscordApi>> {
        DiscordApis::shared_bot_api(self)
    }
}

#[cfg(test)]
mod tests;
