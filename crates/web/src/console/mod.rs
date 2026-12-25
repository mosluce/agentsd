//! The tenant self-service web console (multi-tenancy design D7, D12, D13;
//! UX in `docs/console-ux.md`).
//!
//! [`router`] builds every `/console` route from injected [`ConsoleDeps`],
//! so the daemon can mount it on the public listener and tests can use
//! fakes.
//!
//! # Security model
//!
//! * **Sign-in**: Discord OAuth (`identify` only). The `state` is random,
//!   single-use, short-lived and bound to a pre-session cookie
//!   ([`auth`]). The Discord access token is dropped right after reading the
//!   user id.
//! * **Session**: server-side, cookie `__Host-agents_session` (`HttpOnly`,
//!   `Secure`, `SameSite=Lax`, `Path=/`); the database stores only the
//!   SHA-256 of the id. Idle timeout 12 h, absolute 7 days ([`session`]).
//! * **CSRF**: every non-GET request passes the session layer, which checks
//!   `Origin` (or `Referer`) against `public_url` and compares the form's
//!   `csrf` field with the session's token in constant time *before* any
//!   handler runs.
//! * **Authorization**: workspace routes extract [`workspace::Ws`], which
//!   re-reads membership and role from the database on every request.
//!   Workspaces the user is not a member of — like nonexistent ones — get
//!   the same 404 page.
//!
//! # Workspace pages
//!
//! Workspace pages are plain handlers taking [`workspace::Ws`], registered
//! in [`workspace::routes`]: overview and setup guide, agents ([`agents`],
//! written through the shared [`AgentDirectory`] so changes apply without a
//! restart), Discord bot ([`bot`]), servers and admin roles ([`servers`]),
//! usage ([`usage`]), members, settings and workspace deletion
//! ([`delete`]). Changes the runtime must react to leave through
//! [`TenantEventSink`] as [`ConsoleEvent`]s.

mod account;
mod agents;
mod auth;
mod billing;
mod bot;
mod bot_status;
mod chat;
pub use bot_status::{
    REFRESH_INTERVAL as BOT_STATUS_REFRESH_INTERVAL, STALE_AFTER_SECS, SharedGuildLeaver,
    StoreBotStatus,
};
pub use chat::{ConsoleChat, SHUTTING_DOWN_NOTICE};
mod delete;
mod github;
mod google;
pub mod i18n;
mod install;
mod landing;
mod line;
pub mod line_login;
pub use line_login::LineLogin;
mod members;
mod mfa;
mod ops;
mod schedules;
mod search;
pub mod security;
mod security_log;
mod servers;
mod session;
mod settings;
mod skills;
pub mod standalone;
mod usage;
mod view;
mod workspace;
mod workspaces;

use std::sync::Arc;

use agents_channel_discord::{
    BotConnectionState, BotRegistrar, BotStatusView, BotSupervisor, RegisterError, RegisteredBot,
};
use agents_core::agent::Effort;
use agents_core::config::{PricingEntry, ProviderKind, RateLimitsConfig, TenantsConfig};
use agents_core::rate_limit::Gcra;
use agents_core::{EffectiveModel, PlatformModel, TenantId, effective_model};
use agents_store::{
    KeyProvider, KeyStatus, MasterKey, ModelKeyInfo, SecretString, SecurityLog, Store, StoreError,
    TenantEventKind,
};
use agents_tenancy::{AgentDirectory, TenantEvent};
use async_trait::async_trait;
use axum::Router;
use axum::http::{HeaderValue, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use chrono::{DateTime, Utc};
use url::Url;

pub use github::{GithubConsole, GithubConsoleError, GithubOwnerView, GithubRepoView, GithubState};
pub use google::{
    CalendarEntry, CalendarState, DRIVE_PAGE_SIZE, DriveDisconnected, DriveFileView,
    DriveKindFilter, DriveListQuery, DriveSort, DriveState, GoogleConnectors, GoogleError,
};
pub use i18n::{Lang, Message, Tr};

/// Product name; must equal the `-product-name` term of every locale
/// (checked by tests).
pub const PRODUCT_NAME: &str = "oh my agent";

/// Longest name (in characters) of an agent's dedicated Google calendar,
/// shared by the console form and the Calendar connector.
pub const MAX_CALENDAR_NAME_CHARS: usize = 200;

/// Default name of an agent's dedicated Google calendar:
/// `{PRODUCT_NAME} · {agent name}` (the slug when the name is blank), the
/// same in every locale. Longer than [`MAX_CALENDAR_NAME_CHARS`] → only the
/// agent part is cut.
pub fn default_calendar_name(agent_name: &str, slug: &str) -> String {
    let name = match agent_name.trim() {
        "" => slug.trim(),
        n => n,
    };
    let prefix = format!("{PRODUCT_NAME} \u{b7} ");
    let room = MAX_CALENDAR_NAME_CHARS.saturating_sub(prefix.chars().count());
    let mut out = prefix;
    out.extend(name.chars().take(room));
    out
}

#[cfg(test)]
mod default_calendar_name_tests {
    use super::*;

    #[test]
    fn default_calendar_name_formats_agent_name() {
        assert_eq!(
            default_calendar_name("行銷助理", "mkt"),
            "oh my agent · 行銷助理"
        );
        assert_eq!(
            default_calendar_name("  Writer \n", "w"),
            "oh my agent · Writer"
        );
    }

    #[test]
    fn default_calendar_name_falls_back_to_slug() {
        assert_eq!(default_calendar_name("", "helper"), "oh my agent · helper");
        assert_eq!(
            default_calendar_name("   ", "helper"),
            "oh my agent · helper"
        );
    }

    #[test]
    fn default_calendar_name_cuts_only_the_agent_part() {
        let long = "日".repeat(MAX_CALENDAR_NAME_CHARS * 2);
        let name = default_calendar_name(&long, "x");
        assert!(name.starts_with("oh my agent · 日"), "{name}");
        assert_eq!(name.chars().count(), MAX_CALENDAR_NAME_CHARS);
        assert!(
            name.chars()
                .skip("oh my agent · ".chars().count())
                .all(|c| c == '日')
        );
    }
}

/// Default Discord endpoints.
pub const DISCORD_AUTHORIZE_URL: &str = "https://discord.com/oauth2/authorize";
pub const DISCORD_API_BASE: &str = "https://discord.com/api/v10";

/// Current time, injectable for tests.
/// What the console needs from the shared LINE official account
/// (line-shared-oa). Claims, codes, links, bindings and push usage are read
/// and written through the store; this is only the live OA.
pub trait LineConsole: Send + Sync {
    /// The OA's display name.
    fn oa_name(&self) -> String;
    /// `https://line.me/R/ti/p/<basic id>`: add the OA as a friend (and from
    /// there invite it to a group).
    fn add_friend_url(&self) -> String;
    /// The OA's basic id (e.g. `@123abcde`), shown next to the add-friend
    /// link: on a desktop browser the link only shows a QR code, while the
    /// id can be searched in the LINE app. `None` hides it.
    fn basic_id(&self) -> Option<String> {
        None
    }
    /// `[line] max_groups` and `max_groups_per_tenant`.
    fn group_limits(&self) -> (u32, u32);
    /// Asks the LINE side to leave released groups now.
    fn wake_departures(&self);
}

pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

/// The system clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// The platform shared bot as the console sees it (shared-discord-bot
/// D8, D9): its connection state and guilds (never the token) and the
/// capacity `[shared_bot] max_guilds`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedBotStatus {
    pub view: BotStatusView,
    pub max_guilds: u32,
    /// The ingress has not reported the shared bot for a minute (or it
    /// stopped): the console shows its state as unknown, never connected.
    pub unknown: bool,
}

impl SharedBotStatus {
    /// Whether the shared bot serves tenants: configured and not turned off
    /// at start-up (token of another application, intent missing). A
    /// temporary disconnect still counts as enabled.
    pub fn enabled(&self) -> bool {
        !matches!(
            self.view.state,
            BotConnectionState::Invalid | BotConnectionState::IntentMissing
        )
    }
}

/// Live bot connection state and guild list of a tenant (never the token),
/// and the platform shared bot.
pub trait BotStatusSource: Send + Sync {
    /// The last known state of the tenant's own bot.
    fn status(&self, tenant: TenantId) -> BotStatusView;

    /// Whether [`BotStatusSource::status`] may be out of date (the ingress
    /// has not reported it for a minute, or stopped): the console then
    /// shows the state as unknown, never connected. An in-process
    /// supervisor is always up to date.
    fn status_unknown(&self, _tenant: TenantId) -> bool {
        false
    }

    /// The shared bot; `None` when the platform runs none.
    fn shared(&self) -> Option<SharedBotStatus> {
        None
    }

    /// Makes the shared bot leave `guild_id` unless a tenant claimed it
    /// (an install whose claim was refused, design D4).
    fn leave_if_unclaimed(&self, _guild_id: &str) {}
}

impl BotStatusSource for BotSupervisor {
    fn status(&self, tenant: TenantId) -> BotStatusView {
        BotSupervisor::status(self, tenant)
    }

    fn shared(&self) -> Option<SharedBotStatus> {
        self.shared_status().map(|view| SharedBotStatus {
            view,
            max_guilds: agents_core::config::DEFAULT_SHARED_BOT_MAX_GUILDS,
            unknown: false,
        })
    }

    fn leave_if_unclaimed(&self, guild_id: &str) {
        BotSupervisor::leave_if_unclaimed(self, guild_id);
    }
}

/// Validates and stores bot tokens (stage B: bot page).
#[async_trait]
pub trait BotRegistration: Send + Sync {
    async fn register(&self, tenant: TenantId, token: &str)
    -> Result<RegisteredBot, RegisterError>;
    async fn recheck(&self, tenant: TenantId) -> Result<RegisteredBot, RegisterError>;
}

#[async_trait]
impl BotRegistration for BotRegistrar {
    async fn register(
        &self,
        tenant: TenantId,
        token: &str,
    ) -> Result<RegisteredBot, RegisterError> {
        BotRegistrar::register(self, tenant, token).await
    }

    async fn recheck(&self, tenant: TenantId) -> Result<RegisteredBot, RegisterError> {
        BotRegistrar::recheck(self, tenant).await
    }
}

/// What the console changed that running components must react to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleEvent {
    /// A runtime tenant event: `BotChanged` (token registered, replaced,
    /// re-checked or removed), `Deleted` (workspace deleted) or
    /// `AgentChanged` (agent created, edited, enabled / disabled, deleted).
    Tenant(TenantEvent),
    /// The allowed server list changed: the bot re-registers its slash
    /// commands.
    GuildsChanged(TenantId),
    /// The tenant claimed or released a guild on the platform shared bot:
    /// its commands follow the claims and it leaves released guilds
    /// (shared-discord-bot D4, D5).
    SharedGuildsChanged(TenantId),
}

impl ConsoleEvent {
    pub fn tenant_id(&self) -> TenantId {
        match self {
            Self::Tenant(e) => e.tenant_id(),
            Self::GuildsChanged(t) | Self::SharedGuildsChanged(t) => *t,
        }
    }
}

/// Receives the changes made in the console. With the bots in the same
/// process (embedded ingress) the daemon dispatches them to the bot
/// supervisor and the runner in-process; otherwise they reach the ingress
/// through the `tenant_events` log ([`StoreEventSink`]).
#[async_trait]
pub trait TenantEventSink: Send + Sync {
    async fn emit(&self, event: ConsoleEvent) -> Result<(), StoreError>;
}

/// Writes console events to the `tenant_events` table, which the worker and
/// the ingress poll (inbound-ingress-split D8).
///
/// * `BotChanged` → `bot_changed`; `GuildsChanged` → `guilds_changed` (the
///   bot re-registers its slash commands); `SharedGuildsChanged` →
///   `shared_guilds_changed` (the shared bot follows the claims).
/// * `Deleted` is not written again: [`agents_store::TenantStore::delete_tenant`]
///   already logged it in the deleting transaction.
/// * `AgentChanged` has no log kind: the console writes agents through the
///   daemon's shared [`AgentDirectory`], which has already applied it.
#[derive(Debug, Clone)]
pub struct StoreEventSink {
    store: Store,
}

impl StoreEventSink {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

#[async_trait]
impl TenantEventSink for StoreEventSink {
    async fn emit(&self, event: ConsoleEvent) -> Result<(), StoreError> {
        let kind = match event {
            ConsoleEvent::Tenant(TenantEvent::BotChanged { .. }) => TenantEventKind::BotChanged,
            ConsoleEvent::GuildsChanged(_)
            | ConsoleEvent::Tenant(TenantEvent::GuildsChanged { .. }) => {
                TenantEventKind::GuildsChanged
            }
            ConsoleEvent::SharedGuildsChanged(_)
            | ConsoleEvent::Tenant(TenantEvent::SharedGuildsChanged { .. }) => {
                TenantEventKind::SharedGuildsChanged
            }
            ConsoleEvent::Tenant(TenantEvent::Suspended { .. }) => TenantEventKind::Suspended,
            ConsoleEvent::Tenant(TenantEvent::Resumed { .. }) => TenantEventKind::Resumed,
            ConsoleEvent::Tenant(TenantEvent::LimitsChanged { .. }) => {
                TenantEventKind::QuotaChanged
            }
            ConsoleEvent::Tenant(
                TenantEvent::Deleted { .. } | TenantEvent::AgentChanged { .. },
            ) => {
                return Ok(());
            }
        };
        self.store
            .operator()
            .append_event(event.tenant_id(), kind)
            .await?;
        Ok(())
    }
}

/// Which vendor a model belongs to; mirrors `agents_model::ModelFamily`
/// (this crate does not depend on `agents-model`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelFamily {
    Claude,
    OpenAi,
}

impl ModelFamily {
    /// Stable lowercase name (`claude` / `openai`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::OpenAi => "openai",
        }
    }

    /// The tenant key provider that serves this family.
    pub fn key_provider(self) -> KeyProvider {
        match self {
            Self::Claude => KeyProvider::Anthropic,
            Self::OpenAi => KeyProvider::OpenAi,
        }
    }
}

/// Platform price of a model (micro-USD per million tokens).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelPrice {
    pub input_per_mtok_micros: u64,
    pub output_per_mtok_micros: u64,
}

/// A catalog model. `platform_price` is set for the platform model only
/// (the one model with a price, platform-fixed-model D1); a tenant may save
/// the platform model, or any model of a family it registered a key for
/// (see [`App::model_allowed`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    pub family: ModelFamily,
    pub platform_price: Option<ModelPrice>,
}

/// Whose credentials a model would be called with for a tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSource {
    Platform,
    /// The workspace's own key for the model's family.
    Workspace,
}

/// The catalog models with their platform prices, in catalog order.
/// `catalog` is the daemon's model list with families; `platform` lists
/// the providers the platform serves (Bedrock or the Anthropic API for
/// Claude), each with the family it serves; `pricing` holds the platform
/// model's price only, so only that model gets a `platform_price`.
pub fn available_models(
    catalog: &[(&str, ModelFamily)],
    pricing: &[PricingEntry],
    platform: &[(ProviderKind, ModelFamily)],
) -> Vec<ModelOption> {
    catalog
        .iter()
        .map(|(id, family)| {
            let platform_price = platform
                .iter()
                .filter(|(_, f)| f == family)
                .find_map(|(kind, _)| {
                    pricing
                        .iter()
                        .find(|p| p.provider == *kind && p.model == *id)
                })
                .map(|p| ModelPrice {
                    input_per_mtok_micros: p.input_per_mtok_micros,
                    output_per_mtok_micros: p.output_per_mtok_micros,
                });
            ModelOption {
                id: (*id).to_owned(),
                family: *family,
                platform_price,
            }
        })
        .collect()
}

/// Result of checking a pasted model API key with its provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyValidation {
    Valid,
    /// Rejected by the provider; the reason never contains the key.
    Invalid(String),
    /// The provider could not be reached or failed; try again later.
    Unavailable(String),
}

/// Validates a tenant model API key against its provider before it is
/// stored (implemented by the daemon with `agents_model::validate_key`).
#[async_trait]
pub trait ModelKeyValidator: Send + Sync {
    async fn validate(&self, provider: KeyProvider, key: &str) -> KeyValidation;
}

/// Discord OAuth client settings.
#[derive(Debug, Clone)]
pub struct DiscordOAuth {
    pub client_id: String,
    pub client_secret: SecretString,
    /// Authorization page, normally [`DISCORD_AUTHORIZE_URL`].
    pub authorize_url: String,
    /// REST API base (token exchange, `/users/@me`), normally
    /// [`DISCORD_API_BASE`]; tests point it at a mock server.
    pub api_base: String,
}

impl DiscordOAuth {
    pub fn new(client_id: impl Into<String>, client_secret: SecretString) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret,
            authorize_url: DISCORD_AUTHORIZE_URL.to_owned(),
            api_base: DISCORD_API_BASE.to_owned(),
        }
    }
}

/// Everything the console needs, injected by the daemon (or tests).
pub struct ConsoleDeps {
    pub store: Store,
    /// External base URL (`[server] public_url`): OAuth redirect URI and the
    /// only accepted `Origin` of state-changing requests.
    pub public_url: Url,
    pub oauth: DiscordOAuth,
    /// LINE sign-in and binding (`[line_login]`, console-line-login D3);
    /// `None` offers Discord only.
    pub line_login: Option<line_login::LineLogin>,
    /// `[console] support_url`, shown on quota and suspension pages.
    pub support_url: Option<String>,
    /// Platform tenant defaults (quota, concurrency) and resource ceilings.
    pub tenants: TenantsConfig,
    /// The model catalog with platform prices (see [`available_models`]);
    /// which models a tenant may use is computed per request.
    pub models: Vec<ModelOption>,
    /// The platform model and effort (`[model_provider] model` / `effort`,
    /// platform-fixed-model D1); must be in `models`.
    pub platform: PlatformModel,
    /// Platform master key: encrypts the model API keys tenants register.
    pub master_key: MasterKey,
    /// Checks tenant model API keys with their provider before storing.
    pub key_validator: Arc<dyn ModelKeyValidator>,
    /// Whether the Google Drive connector is configured (`[google]`); only
    /// then agents can enable it.
    pub gdrive_enabled: bool,
    /// Whether the Google Calendar connector is enabled (`[google]
    /// calendar = true`); only then agents can enable it.
    pub gcal_enabled: bool,
    /// Whether the platform image key is enabled (`[image_generation]
    /// platform = true`): image generation then needs no tenant OpenAI key.
    pub image_platform_key: bool,
    /// The Google connectors behind the agent page's "Google services" tab
    /// (connectors-to-console D1); `None` hides the tab.
    pub google: Option<Arc<dyn GoogleConnectors>>,
    /// The GitHub connector behind the agent page's "GitHub" tab
    /// (github-connector D9); `None` (`[github]` not configured) hides it.
    pub github: Option<Arc<dyn GithubConsole>>,
    /// The platform shared LINE official account (line-shared-oa); `None`
    /// (`[line]` off or its token rejected at start-up) hides every LINE
    /// feature.
    pub line: Option<Arc<dyn LineConsole>>,
    pub directory: Arc<AgentDirectory>,
    pub bot_status: Arc<dyn BotStatusSource>,
    pub registrar: Arc<dyn BotRegistration>,
    pub events: Arc<dyn TenantEventSink>,
    pub clock: Arc<dyn Clock>,
    /// Whether agents' internet access works (gvisor-sandbox D7); when the
    /// platform's egress probe failed, the overview and the agent form say
    /// that agents with internet access run without network.
    pub egress: Arc<dyn agents_core::sandbox::EgressStatusSource>,
    /// The platform scheduler: agents' schedules and schedule proposals
    /// (agent-schedules design D6). Decisions made in the console are
    /// broadcast through [`agents_scheduler::Scheduler::proposal_events`],
    /// which the Discord side uses to update proposal cards.
    pub scheduler: agents_scheduler::Scheduler,
    /// `[rate_limits]`: the console uses the per-session limit of
    /// state-changing requests (security-hardening D3).
    pub rate_limits: RateLimitsConfig,
    /// Security event log (security-hardening D6); `None` records nothing.
    pub security_log: Option<SecurityLog>,
    /// The console chat runtime (console-webchat); `None` (standalone
    /// console, tests without a runtime) hides the Chat page.
    pub chat: Option<Arc<dyn ConsoleChat>>,
    /// `[testing] cli_sessions` (staging-e2e-session D2): whether sessions
    /// of test accounts (`t_…`) are accepted. When false they are treated
    /// as no session at all.
    pub testing_sessions: bool,
}

/// Shared handler state.
#[derive(Clone)]
pub(crate) struct App {
    pub deps: Arc<ConsoleDeps>,
    pub http: reqwest::Client,
    /// `public_url`'s origin, e.g. `https://agents.example.com`.
    pub origin: Arc<str>,
    /// Per-session limit of non-GET requests, keyed by the session id hash
    /// (security-hardening D3).
    pub console_write: Arc<Gcra<Vec<u8>>>,
}

impl App {
    fn new(deps: ConsoleDeps) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        let origin: Arc<str> = deps.public_url.origin().ascii_serialization().into();
        let rl = &deps.rate_limits;
        let console_write = Arc::new(Gcra::new(
            rl.console_write_per_minute,
            rl.console_write_burst,
            rl.max_keys,
        ));
        Self {
            deps: Arc::new(deps),
            http,
            origin,
            console_write,
        }
    }

    /// Record a security event in the background, if a log is configured.
    pub fn security_event(&self, event: agents_store::NewSecurityEvent) {
        if let Some(log) = &self.deps.security_log {
            log.record(event);
        }
    }

    pub fn now(&self) -> DateTime<Utc> {
        self.deps.clock.now()
    }

    pub fn store(&self) -> &Store {
        &self.deps.store
    }

    /// The display name of a person (a stored person id, e.g. a session's
    /// `user_id`), if known (console-line-login D8).
    pub async fn person_name(&self, person: &str) -> Option<String> {
        self.store()
            .accounts()
            .person(&agents_store::PersonId::from_stored(person))
            .await
            .ok()
            .flatten()
            .map(|p| p.display_name)
    }

    /// Publishes a console change; a failure is logged (the change itself
    /// is already stored).
    pub async fn emit(&self, event: ConsoleEvent) {
        if let Err(e) = self.deps.events.emit(event).await {
            tracing::error!(tenant = %event.tenant_id(), ?event, error = %e, "cannot publish console event");
        }
    }

    /// The model and effort runs without a tenant key use
    /// (platform-fixed-model D1).
    pub fn platform_model(&self) -> &PlatformModel {
        &self.deps.platform
    }

    /// Whether a tenant holding keys for `keys` (any status) has one for
    /// `model`'s family; `false` for a model the catalog does not know.
    pub fn has_key_for(&self, model: &str, keys: &[KeyProvider]) -> bool {
        self.deps
            .models
            .iter()
            .find(|m| m.id == model)
            .is_some_and(|m| keys.contains(&m.family.key_provider()))
    }

    /// The model and effort a run of an agent saved with `model` / `effort`
    /// uses for a tenant holding keys for `keys`: the same rule as the run
    /// loop (platform-fixed-model D2).
    pub fn effective<'a>(
        &'a self,
        model: &'a str,
        effort: Effort,
        keys: &[KeyProvider],
    ) -> EffectiveModel<'a> {
        effective_model(
            model,
            effort,
            self.has_key_for(model, keys),
            &self.deps.platform,
        )
    }

    /// Whether a member may save `model`: the platform model, or a catalog
    /// model of a family the tenant registered a key for.
    pub fn model_allowed(&self, model: &str, keys: &[KeyProvider]) -> bool {
        model == self.deps.platform.model || self.has_key_for(model, keys)
    }

    /// The models a member may choose, in display order: the platform model
    /// first when the tenant has no key for its family, then every catalog
    /// model of the families the tenant has a key for (catalog order).
    pub fn model_choices(&self, keys: &[KeyProvider]) -> Vec<(&ModelOption, ModelSource)> {
        let mut out = Vec::new();
        let platform = &self.deps.platform.model;
        if !self.has_key_for(platform, keys)
            && let Some(m) = self.deps.models.iter().find(|m| &m.id == platform)
        {
            out.push((m, ModelSource::Platform));
        }
        out.extend(
            self.deps
                .models
                .iter()
                .filter(|m| keys.contains(&m.family.key_provider()))
                .map(|m| (m, ModelSource::Workspace)),
        );
        out
    }

    /// The workspace key an agent saved with `model` runs with when that key
    /// is marked invalid (the agent needs attention, platform-fixed-model
    /// D5); `None` otherwise.
    pub fn invalid_key_for(&self, model: &str, keys: &[ModelKeyInfo]) -> Option<KeyProvider> {
        let family = self.deps.models.iter().find(|m| m.id == model)?.family;
        keys.iter()
            .find(|k| k.provider == family.key_provider())
            .filter(|k| k.status == KeyStatus::Invalid)
            .map(|k| k.provider)
    }
}

const CONSOLE_CSS: &str = include_str!("../../static/console.css");

/// Cache-busting version of the console's stylesheet and scripts: the
/// first 12 hex digits of the SHA-256 of all of them. Pages reference
/// `…?v=<this>`, so a deploy that changes a file changes its URL even when
/// the package version stays the same (the files are cached for an hour).
pub(crate) fn asset_version() -> &'static str {
    static VERSION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for file in [CONSOLE_CSS, SEARCH_JS, SETUP_JS, LINE_JS, RUNS_JS, CHAT_JS] {
            h.update(file.as_bytes());
            h.update([0u8]);
        }
        h.finalize()[..6]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    });
    &VERSION
}

async fn console_css() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/css; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            ),
        ],
        CONSOLE_CSS,
    )
}

/// The Cmd/Ctrl+K search dialog (console-search); the only script of the
/// console, allowed by the signed-in pages' CSP as `script-src 'self'`.
const SEARCH_JS: &str = include_str!("../../static/search.js");

async fn search_js() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/javascript; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            ),
        ],
        SEARCH_JS,
    )
}

/// Setup guide live progress (shared-discord-bot): reloads an unfinished
/// setup page when a step completes elsewhere (e.g. `/agent bind`).
const SETUP_JS: &str = include_str!("../../static/setup.js");

async fn setup_js() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/javascript; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            ),
        ],
        SETUP_JS,
    )
}

/// LINE page live update (line-shared-oa): opens the LINE page again when
/// a group is claimed while a claim code is shown.
const LINE_JS: &str = include_str!("../../static/line.js");

async fn line_js() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/javascript; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            ),
        ],
        LINE_JS,
    )
}

/// Chat page: sending, live updates and mention hints (console-webchat).
const CHAT_JS: &str = include_str!("../../static/chat.js");

async fn chat_js() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/javascript; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            ),
        ],
        CHAT_JS,
    )
}

/// Usage page run id copy buttons (run-cost-trace).
const RUNS_JS: &str = include_str!("../../static/runs.js");

async fn runs_js() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/javascript; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            ),
        ],
        RUNS_JS,
    )
}

/// Display face of the console (Bricolage Grotesque, Latin subset, OFL; see
/// `static/fonts/OFL.txt`). The URL names the file, so a new font gets a new
/// file name and the long immutable cache never serves a stale one.
const DISPLAY_FONT: &[u8] = include_bytes!("../../static/fonts/bricolage-grotesque.woff2");

async fn display_font() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("font/woff2")),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
        ],
        DISPLAY_FONT,
    )
}

/// All `/console` routes and the public landing page at `/`. Mount with
/// [`crate::PublicRouter::merge`].
pub fn router(deps: ConsoleDeps) -> Router {
    let app = App::new(deps);
    Router::new()
        .route("/", get(landing::page))
        .route("/console", get(workspaces::home))
        .route("/console/", get(workspaces::home))
        .route("/console/login", get(auth::login_page))
        .route("/console/auth/discord", post(auth::start))
        .route("/console/auth/callback", get(auth::callback))
        .route("/console/auth/line", post(auth::start_line))
        .route(auth::LINE_CALLBACK_PATH, get(auth::line_callback))
        .route("/console/account", get(account::page))
        .route("/console/account/bind/discord", post(auth::bind_discord))
        .route("/console/account/bind/line", post(auth::bind_line))
        .route("/console/account/unbind", post(account::unbind))
        .route("/console/account/2fa/setup", post(mfa::setup))
        .route("/console/account/2fa/enable", post(mfa::enable))
        .route("/console/account/2fa/disable", post(mfa::disable))
        .route("/console/account/2fa/recovery-codes", post(mfa::regenerate))
        .route(session::MFA_PATH, get(mfa::page).post(mfa::verify))
        .route("/console/ops", get(ops::tenants))
        .route(
            "/console/ops/invites",
            get(ops::invites).post(ops::create_invite),
        )
        .route(
            "/console/ops/tenants/{id}/topup",
            get(ops::tenant_topup_redirect),
        )
        .route(
            "/console/ops/accounts/{id}/topup",
            get(ops::topup_form).post(ops::topup),
        )
        .route(
            "/console/account/billing",
            get(billing::page).post(billing::set_sublimit),
        )
        .route("/console/discord/install/callback", get(install::callback))
        .route("/console/logout", post(auth::logout))
        .route("/console/lang", post(session::switch_lang))
        .route("/console/static/console.css", get(console_css))
        .route("/console/static/search.js", get(search_js))
        .route("/console/static/setup.js", get(setup_js))
        .route("/console/static/line.js", get(line_js))
        .route("/console/static/runs.js", get(runs_js))
        .route("/console/static/chat.js", get(chat_js))
        .route(
            "/console/static/fonts/bricolage-grotesque.woff2",
            get(display_font),
        )
        .route(
            "/console/workspaces",
            get(workspaces::list).post(workspaces::create),
        )
        .route("/console/workspaces/new", get(workspaces::new_form))
        .route("/console/workspaces/dm", post(workspaces::set_dm_workspace))
        .merge(workspace::routes())
        .route(
            "/console/{*rest}",
            get(view::not_found_handler).post(view::not_found_handler),
        )
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            session::layer,
        ))
        .with_state(app)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "tests_line.rs"]
mod tests_line;
