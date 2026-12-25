//! The state a bot gateway connection works with (shared-discord-bot design
//! D3), independent of serenity.
//!
//! - [`TenantState`]: everything one tenant's events are handled with
//!   (router, commands, proposal buttons, inbound handler), all bound to
//!   that tenant.
//! - [`ConnectionState`]: a tenant's own bot ([`ConnectionState::Own`],
//!   one fixed [`TenantState`]) or the platform's shared bot
//!   ([`ConnectionState::Shared`]), which resolves every event to a tenant
//!   with a [`TenantResolver`] first and then hands it to that tenant's
//!   [`TenantState`] exactly as an own bot would. An event that resolves to
//!   no tenant is dropped (logged).
//! - [`TenantStateCache`]: the shared connection's [`TenantState`]s by
//!   tenant, built on demand with the [`TenantServicesFactory`].
//!
//! Security invariant: on the shared connection the resolved tenant is the
//! only tenant source. Event content (a proposal id, a channel id) never
//! selects a tenant; [`TenantResolver::proposal_tenant`] is only compared
//! with the resolved tenant.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agents_core::TenantId;
use agents_core::channel::{ChannelError, InboundHandler};
use async_trait::async_trait;

use crate::access::{Invoker, TenantAccess};
use crate::api::DiscordApi;
use crate::backend::BackendError;
use crate::bot::{TenantServices, TenantServicesFactory};
use crate::commands::{Commands, NOT_OWNER};
use crate::proposals::{
    ButtonPress, ButtonResponse, PROPOSAL_NOT_FOUND, ProposalButtons, parse_custom_id,
};
use crate::resolver::{DmResolution, TenantResolver};
use crate::router::{IgnoreReason, MessageEvent, MessageRouter, RouteOutcome, SpawnHandoff};
use crate::supervisor::EventSink;

/// Ephemeral reply to a guild command on the shared bot in a server no
/// active workspace has claimed.
pub const GUILD_NOT_LINKED: &str = "This server isn't linked to a workspace. A workspace admin \
can add the bot to it from the console (Servers page).";

/// Reply to a direct message (or `/new`) to the shared bot from an owner of
/// several workspaces who has not chosen which one their direct messages
/// go to. `console_url` is the console's base URL.
pub fn dm_workspace_reply(console_url: &str) -> String {
    format!(
        "You own more than one workspace that uses this bot. Choose which workspace your \
direct messages go to in the console: {}/console",
        console_url.trim_end_matches('/')
    )
}

/// The services of one tenant, as one bot connection uses them. Every part
/// is bound to the same tenant.
pub struct TenantState {
    tenant: Option<TenantId>,
    commands: Commands,
    router: MessageRouter,
    buttons: ProposalButtons,
    handler: Arc<dyn InboundHandler>,
    events: Option<EventSink>,
}

impl TenantState {
    /// `events` receives the gateway events of a tenant's own connection
    /// (`None` on the shared connection, whose gateway events are not any
    /// one tenant's).
    pub fn new(
        tenant: Option<TenantId>,
        services: TenantServices,
        events: Option<EventSink>,
    ) -> Self {
        let TenantServices {
            access,
            backends,
            handler,
            proposals,
        } = services;
        let mut router = MessageRouter::new(
            access.clone(),
            backends.bindings.clone(),
            backends.agents.clone(),
        );
        if let Some(t) = tenant {
            router = router.with_tenant(t);
        }
        Self {
            tenant,
            buttons: ProposalButtons::new(access.clone(), proposals),
            commands: Commands::new(access, backends),
            router,
            handler,
            events,
        }
    }

    pub fn tenant(&self) -> Option<TenantId> {
        self.tenant
    }

    pub fn commands(&self) -> &Commands {
        &self.commands
    }

    pub fn router(&self) -> &MessageRouter {
        &self.router
    }

    pub fn buttons(&self) -> &ProposalButtons {
        &self.buttons
    }

    pub fn handler(&self) -> &Arc<dyn InboundHandler> {
        &self.handler
    }

    pub fn events(&self) -> Option<&EventSink> {
        self.events.as_ref()
    }

    /// Routes `ev` for this tenant; a message that is to run is spawned on
    /// the tenant's handler (the run is not awaited).
    async fn route(
        &self,
        api: &dyn DiscordApi,
        ev: MessageEvent,
    ) -> Result<RouteOutcome, ChannelError> {
        let handoff = SpawnHandoff(self.handler.clone());
        self.router.route(api, &handoff, ev).await
    }
}

/// A tenant's [`TenantAccess`] on the shared connection: a guild is
/// served only while the resolver maps it to this very tenant (the claim,
/// not the own-mode allow-list); admin and owner checks are the tenant's
/// own.
struct SharedGuildAccess {
    tenant: TenantId,
    inner: Arc<dyn TenantAccess>,
    resolver: Arc<dyn TenantResolver>,
}

#[async_trait]
impl TenantAccess for SharedGuildAccess {
    async fn check_guild(&self, guild_id: &str) -> Result<bool, BackendError> {
        Ok(self.resolver.guild_tenant(guild_id).await == Some(self.tenant))
    }

    async fn check_admin(&self, invoker: &Invoker) -> Result<bool, BackendError> {
        self.inner.check_admin(invoker).await
    }

    async fn check_owner(&self, user_id: &str) -> Result<bool, BackendError> {
        self.inner.check_owner(user_id).await
    }
}

#[derive(Default)]
struct CacheInner {
    states: HashMap<TenantId, Arc<TenantState>>,
    /// Bumped by every invalidation, so a state built concurrently with one
    /// is not stored afterwards.
    generation: u64,
}

/// The shared connection's [`TenantState`]s by tenant. Building one calls
/// the [`TenantServicesFactory`], so they are kept until invalidated
/// (tenant suspended, deleted, bot changed). A cached state of a tenant
/// that no longer resolves is harmless: routing resolves every event first.
pub struct TenantStateCache {
    factory: Arc<dyn TenantServicesFactory>,
    resolver: Arc<dyn TenantResolver>,
    inner: Mutex<CacheInner>,
}

impl TenantStateCache {
    pub fn new(factory: Arc<dyn TenantServicesFactory>, resolver: Arc<dyn TenantResolver>) -> Self {
        Self {
            factory,
            resolver,
            inner: Mutex::new(CacheInner::default()),
        }
    }

    /// The state of `tenant`, built on first use. Its guild check consults
    /// the resolver (claims) instead of the own-mode allow-list.
    pub fn get(&self, tenant: TenantId) -> Arc<TenantState> {
        let generation = {
            let inner = self.inner.lock().expect("cache lock");
            if let Some(state) = inner.states.get(&tenant) {
                return state.clone();
            }
            inner.generation
        };
        let mut services = self.factory.services(tenant);
        services.access = Arc::new(SharedGuildAccess {
            tenant,
            inner: services.access,
            resolver: self.resolver.clone(),
        });
        let built = Arc::new(TenantState::new(Some(tenant), services, None));
        let mut inner = self.inner.lock().expect("cache lock");
        if inner.generation != generation {
            return built;
        }
        inner.states.entry(tenant).or_insert(built).clone()
    }

    /// Drops the state of `tenant` (rebuilt on next use).
    pub fn invalidate(&self, tenant: TenantId) {
        let mut inner = self.inner.lock().expect("cache lock");
        inner.generation += 1;
        inner.states.remove(&tenant);
    }

    /// Drops every state.
    pub fn clear(&self) {
        let mut inner = self.inner.lock().expect("cache lock");
        inner.generation += 1;
        inner.states.clear();
    }

    /// Number of cached states.
    pub fn len(&self) -> usize {
        self.inner.lock().expect("cache lock").states.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Where a direct message (or a DM-only command) to the shared bot goes.
pub enum DmTarget {
    Tenant(Arc<TenantState>),
    /// Several candidate workspaces and none chosen.
    Ambiguous,
    /// Not an owner of any shared-mode workspace.
    None,
}

/// The platform shared bot's per-event resolution.
pub struct SharedConnection {
    resolver: Arc<dyn TenantResolver>,
    cache: Arc<TenantStateCache>,
    console_url: String,
    /// The shared connection's own gateway events (READY, guild presence,
    /// removals) for the supervisor.
    events: Option<EventSink>,
}

impl SharedConnection {
    /// `console_url` is the console's base URL (linked from the
    /// direct-message workspace reply).
    pub fn new(
        resolver: Arc<dyn TenantResolver>,
        factory: Arc<dyn TenantServicesFactory>,
        console_url: impl Into<String>,
    ) -> Self {
        Self {
            cache: Arc::new(TenantStateCache::new(factory, resolver.clone())),
            resolver,
            console_url: console_url.into(),
            events: None,
        }
    }

    /// Reports the connection's gateway events to `events` (the
    /// supervisor's shared-bot sink).
    pub fn with_events(mut self, events: EventSink) -> Self {
        self.events = Some(events);
        self
    }

    pub fn resolver(&self) -> &Arc<dyn TenantResolver> {
        &self.resolver
    }

    pub fn cache(&self) -> &TenantStateCache {
        &self.cache
    }

    /// The cache, for invalidation from outside the connection.
    pub fn cache_handle(&self) -> Arc<TenantStateCache> {
        self.cache.clone()
    }

    /// The reply asking an owner of several workspaces to choose one.
    pub fn dm_workspace_reply(&self) -> String {
        dm_workspace_reply(&self.console_url)
    }

    /// The tenant serving events of `guild_id`, if any.
    pub async fn guild_state(&self, guild_id: &str) -> Option<Arc<TenantState>> {
        let tenant = self.resolver.guild_tenant(guild_id).await?;
        Some(self.cache.get(tenant))
    }

    /// The tenant the direct messages of `user_id` go to.
    pub async fn dm_state(&self, user_id: &str) -> DmTarget {
        match self.resolver.dm_tenant(user_id).await {
            DmResolution::Tenant(t) => DmTarget::Tenant(self.cache.get(t)),
            DmResolution::Ambiguous => DmTarget::Ambiguous,
            DmResolution::None => DmTarget::None,
        }
    }

    async fn route_message(
        &self,
        api: &dyn DiscordApi,
        ev: MessageEvent,
    ) -> Result<RouteOutcome, ChannelError> {
        // Before any lookup: bots (including this one) are never served.
        if ev.author_is_bot {
            return Ok(RouteOutcome::Ignored(IgnoreReason::FromBot));
        }
        match ev.guild_id.clone() {
            Some(guild) => match self.guild_state(&guild).await {
                Some(state) => state.route(api, ev).await,
                None => {
                    log_unlinked(&guild, ev.mentions_bot);
                    Ok(RouteOutcome::Ignored(IgnoreReason::GuildNotLinked(guild)))
                }
            },
            None => match self.dm_state(&ev.author.id).await {
                DmTarget::Tenant(state) => state.route(api, ev).await,
                DmTarget::Ambiguous => {
                    api.reply(&ev.channel_id, &ev.message_id, &self.dm_workspace_reply())
                        .await?;
                    Ok(RouteOutcome::DmWorkspaceNotChosen)
                }
                DmTarget::None => {
                    tracing::debug!(
                        user_id = %ev.author.id,
                        "ignoring a direct message to the shared bot from a user who owns no shared workspace"
                    );
                    Ok(RouteOutcome::Ignored(IgnoreReason::DirectMessage))
                }
            },
        }
    }

    async fn handle_button(&self, press: &ButtonPress) -> ButtonResponse {
        let Some((proposal, _)) = parse_custom_id(&press.custom_id) else {
            return ButtonResponse::Ignore;
        };
        let state = match press.guild_id.as_deref() {
            Some(guild) => match self.guild_state(guild).await {
                Some(state) => state,
                None => {
                    log_unlinked(guild, true);
                    return ButtonResponse::Ignore;
                }
            },
            None => match self.dm_state(&press.user_id).await {
                DmTarget::Tenant(state) => state,
                DmTarget::Ambiguous => return ButtonResponse::Notice(self.dm_workspace_reply()),
                DmTarget::None => return ButtonResponse::Ignore,
            },
        };
        // The proposal must be the resolved tenant's own; otherwise it is
        // reported exactly like a missing one and nothing changes.
        let resolved = state.tenant();
        let owner = self.resolver.proposal_tenant(proposal).await;
        if owner.is_none() || owner != resolved {
            tracing::warn!(
                tenant_id = %tenant_field(resolved),
                "proposal button for a proposal outside the resolved workspace"
            );
            return ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into());
        }
        state.buttons.handle(press).await
    }
}

fn log_unlinked(guild: &str, addressed: bool) {
    if addressed {
        tracing::warn!(guild_id = %guild, "ignoring shared bot event from a guild not linked to any active workspace");
    } else {
        tracing::debug!(guild_id = %guild, "ignoring shared bot event from a guild not linked to any active workspace");
    }
}

fn tenant_field(tenant: Option<TenantId>) -> String {
    tenant.map_or_else(|| "none".to_owned(), |t| t.to_string())
}

/// What one gateway connection serves: one tenant's own bot, or the
/// platform's shared bot.
pub enum ConnectionState {
    Own(Arc<TenantState>),
    Shared(SharedConnection),
}

impl ConnectionState {
    /// Log label: the tenant id of an own bot, `shared` for the shared bot.
    pub fn label(&self) -> String {
        match self {
            Self::Own(state) => tenant_field(state.tenant),
            Self::Shared(_) => "shared".to_owned(),
        }
    }

    /// Where the connection reports its gateway events (an own bot's sink,
    /// or the shared bot's own sink set with
    /// [`SharedConnection::with_events`]).
    pub fn events(&self) -> Option<&EventSink> {
        match self {
            Self::Own(state) => state.events(),
            Self::Shared(shared) => shared.events.as_ref(),
        }
    }

    /// Routes one inbound message.
    pub async fn route_message(
        &self,
        api: &dyn DiscordApi,
        ev: MessageEvent,
    ) -> Result<RouteOutcome, ChannelError> {
        match self {
            Self::Own(state) => state.route(api, ev).await,
            Self::Shared(shared) => shared.route_message(api, ev).await,
        }
    }

    /// The tenant a guild command run in `guild_id` is handled for. The
    /// error is the (ephemeral) reply. An own bot always answers with its
    /// tenant; the command's own guild check still applies.
    pub async fn guild_command_state(&self, guild_id: &str) -> Result<Arc<TenantState>, String> {
        match self {
            Self::Own(state) => Ok(state.clone()),
            Self::Shared(shared) => match shared.guild_state(guild_id).await {
                Some(state) => Ok(state),
                None => {
                    log_unlinked(guild_id, true);
                    Err(GUILD_NOT_LINKED.into())
                }
            },
        }
    }

    /// The tenant a direct-message command (`/new`) of `user_id` is handled
    /// for. The error is the (ephemeral) reply; the command's own owner
    /// check still applies.
    pub async fn dm_command_state(&self, user_id: &str) -> Result<Arc<TenantState>, String> {
        match self {
            Self::Own(state) => Ok(state.clone()),
            Self::Shared(shared) => match shared.dm_state(user_id).await {
                DmTarget::Tenant(state) => Ok(state),
                DmTarget::Ambiguous => Err(shared.dm_workspace_reply()),
                // An interaction needs an answer; the same one an own bot
                // gives a non-owner.
                DmTarget::None => Err(NOT_OWNER.into()),
            },
        }
    }

    /// Handles a press of a message component.
    pub async fn handle_button(&self, press: &ButtonPress) -> ButtonResponse {
        match self {
            Self::Own(state) => state.buttons.handle(press).await,
            Self::Shared(shared) => shared.handle_button(press).await,
        }
    }
}

#[cfg(test)]
mod tests;
