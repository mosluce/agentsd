//! Configuration file (TOML) and environment secrets.
//!
//! Static, version-controllable settings live in the TOML file; secrets are
//! read from environment variables only.
//!
//! The file holds platform settings only: agents and Discord bots are
//! managed per tenant in the web console (multi-tenancy design D4), so the
//! former `[[agent]]` and `[discord]` blocks are rejected with a message
//! saying so. Agents' models and prices are checked when an agent is saved
//! in the console and when it runs, not at startup.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use url::Url;

pub use crate::agent::Effort;
use crate::agent::{PlatformModel, ResourceLimits};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    /// TOML syntax error, missing field, unknown field or wrong type.
    /// The message names the offending key and its location.
    #[error("invalid config file {path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("missing required environment variable {0}")]
    MissingEnv(&'static str),
    #[error("invalid config: {0}")]
    Invalid(String),
}

/// Top-level configuration file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Root directory for the database and agent workspaces.
    pub data_dir: PathBuf,
    /// Public HTTPS base URL (Google OAuth redirect, Picker page).
    pub public_url: Url,
    #[serde(default)]
    pub server: ServerConfig,
    pub runtime_image: RuntimeImageConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    /// Model provider (required): the platform's Claude provider, its one
    /// model and effort, and that model's price (platform-fixed-model D1).
    pub model_provider: ModelProviderConfig,
    #[serde(default)]
    pub google: Option<GoogleConfig>,
    /// GitHub connector (github-connector D8). Without it the platform
    /// offers no GitHub tools, console tab or prompt hint.
    #[serde(default)]
    pub github: Option<GithubConfig>,
    /// Web console (Discord OAuth login). Without it the platform runs, but
    /// tenants cannot sign in to manage their agents and bots.
    #[serde(default)]
    pub console: Option<ConsoleConfig>,
    /// Platform-wide tenant defaults and ceilings.
    #[serde(default)]
    pub tenants: TenantsConfig,
    /// Tool sandbox settings (container runtime, orphan sweep).
    #[serde(default)]
    pub sandbox: SandboxSettings,
    /// HTTP rate limits.
    #[serde(default)]
    pub rate_limits: RateLimitsConfig,
    /// Security event log.
    #[serde(default)]
    pub security: SecurityConfig,
    /// Per-run trace files (run-cost-trace D5).
    #[serde(default)]
    pub trace: TraceConfig,
    /// Test accounts and CLI-issued console sessions (staging-e2e-session
    /// D2); off unless `[testing] cli_sessions = true`. Never on in prod.
    #[serde(default)]
    pub testing: TestingConfig,
    /// Platform-run shared Discord bot (shared-discord-bot D8).
    #[serde(default)]
    pub shared_bot: Option<SharedBotConfig>,
    /// Platform-run shared LINE official account (line-shared-oa D13).
    #[serde(default)]
    pub line: Option<LineConfig>,
    /// Console sign-in with LINE (console-line-login D3). Without it the
    /// console offers Discord sign-in only.
    #[serde(default)]
    pub line_login: Option<LineLoginConfig>,
    /// Image generation (image-generation D1). Without it, image
    /// generation is offered only with a tenant's own OpenAI key, using
    /// [`crate::image::DEFAULT_IMAGE_MODEL`].
    #[serde(default)]
    pub image_generation: Option<ImageGenerationConfig>,
    /// The receiving component and the inbound event queue
    /// (inbound-ingress-split D11).
    #[serde(default)]
    pub ingress: IngressConfig,
}

/// How the ingress runs (inbound-ingress-split D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IngressMode {
    /// `agentsd run` starts the ingress tasks in its own process.
    #[default]
    Embedded,
    /// The ingress runs as `agentsd ingress`; `agentsd run` only consumes
    /// the queue.
    External,
}

/// Default for [`IngressConfig::listen`].
pub const DEFAULT_INGRESS_LISTEN: &str = "127.0.0.1:8081";
/// Default for [`IngressConfig::poll_interval_ms`].
pub const DEFAULT_INGRESS_POLL_INTERVAL_MS: u64 = 200;
/// Default for [`IngressConfig::dispatch_concurrency`].
pub const DEFAULT_INGRESS_DISPATCH_CONCURRENCY: usize = 8;
/// Upper bound of the replay age of Discord interactions: their token can
/// answer for 15 minutes.
pub const INTERACTION_MAX_AGE_SECS: u64 = 840;

/// `[ingress]` (inbound-ingress-split D11). `replay_max_age_secs` and
/// `event_retention_days` fall back to the deprecated `[line]` keys of the
/// same name, then to their defaults; see [`Config::inbound_replay_max_age_secs`]
/// and [`Config::inbound_event_retention_days`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct IngressConfig {
    pub mode: IngressMode,
    /// Listen address of the ingress' LINE webhook in `external` mode
    /// (loopback unless `[server] allow_public_listen`).
    pub listen: String,
    /// Saved events older than this many seconds are skipped (`>= 60`).
    pub replay_max_age_secs: Option<u64>,
    /// Days finished event records are kept (`>= 1`).
    pub event_retention_days: Option<u32>,
    /// How often the worker polls the queue (`50..=5000`).
    pub poll_interval_ms: u64,
    /// Events of different chats dispatched at once (`1..=64`).
    pub dispatch_concurrency: usize,
}

impl Default for IngressConfig {
    fn default() -> Self {
        Self {
            mode: IngressMode::Embedded,
            listen: DEFAULT_INGRESS_LISTEN.to_owned(),
            replay_max_age_secs: None,
            event_retention_days: None,
            poll_interval_ms: DEFAULT_INGRESS_POLL_INTERVAL_MS,
            dispatch_concurrency: DEFAULT_INGRESS_DISPATCH_CONCURRENCY,
        }
    }
}

impl IngressConfig {
    fn validate_into(&self, problems: &mut Vec<String>) {
        if self.listen.parse::<std::net::SocketAddr>().is_err() {
            problems.push("[ingress]: `listen` must be an address like 127.0.0.1:8081".to_owned());
        }
        if self.replay_max_age_secs.is_some_and(|v| v < 60) {
            problems.push("[ingress]: `replay_max_age_secs` must be >= 60".to_owned());
        }
        if self.event_retention_days.is_some_and(|v| v < 1) {
            problems.push("[ingress]: `event_retention_days` must be >= 1".to_owned());
        }
        if !(50..=5000).contains(&self.poll_interval_ms) {
            problems.push("[ingress]: `poll_interval_ms` must be between 50 and 5000".to_owned());
        }
        if !(1..=64).contains(&self.dispatch_concurrency) {
            problems.push("[ingress]: `dispatch_concurrency` must be between 1 and 64".to_owned());
        }
    }
}

impl Config {
    /// Replay age of saved inbound events: `[ingress]`, else the deprecated
    /// `[line] replay_max_age_secs` when it was written, else the default.
    pub fn inbound_replay_max_age_secs(&self) -> u64 {
        self.ingress
            .replay_max_age_secs
            .or_else(|| {
                self.line
                    .as_ref()
                    .map(|l| l.replay_max_age_secs)
                    .filter(|v| *v != DEFAULT_LINE_REPLAY_MAX_AGE_SECS)
            })
            .unwrap_or(DEFAULT_LINE_REPLAY_MAX_AGE_SECS)
    }

    /// Replay age of saved Discord interactions: the inbound replay age,
    /// capped at [`INTERACTION_MAX_AGE_SECS`].
    pub fn interaction_replay_max_age_secs(&self) -> u64 {
        self.inbound_replay_max_age_secs()
            .min(INTERACTION_MAX_AGE_SECS)
    }

    /// Retention of finished inbound event records, like
    /// [`Config::inbound_replay_max_age_secs`].
    pub fn inbound_event_retention_days(&self) -> u32 {
        self.ingress
            .event_retention_days
            .or_else(|| {
                self.line
                    .as_ref()
                    .map(|l| l.event_retention_days)
                    .filter(|v| *v != DEFAULT_LINE_EVENT_RETENTION_DAYS)
            })
            .unwrap_or(DEFAULT_LINE_EVENT_RETENTION_DAYS)
    }

    /// Whether the deprecated `[line]` replay or retention keys decide a
    /// value (callers log a deprecation warning once at startup).
    pub fn uses_deprecated_line_inbound_keys(&self) -> bool {
        let line = self.line.as_ref();
        (self.ingress.replay_max_age_secs.is_none()
            && line.is_some_and(|l| l.replay_max_age_secs != DEFAULT_LINE_REPLAY_MAX_AGE_SECS))
            || (self.ingress.event_retention_days.is_none()
                && line
                    .is_some_and(|l| l.event_retention_days != DEFAULT_LINE_EVENT_RETENTION_DAYS))
    }
}

/// `[image_generation]` (image-generation D1). The platform key is read from
/// [`crate::image::PLATFORM_IMAGE_KEY_ENV`], never from this file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageGenerationConfig {
    /// Image model used with both tenant keys and the platform key.
    #[serde(default = "default_image_model")]
    pub model: String,
    /// Whether the platform's own image key is enabled (requires the env
    /// variable and `price`).
    #[serde(default)]
    pub platform: bool,
    /// Upper bound of one generation request, in seconds.
    #[serde(default = "default_image_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_max_input_images")]
    pub max_input_images: usize,
    #[serde(default = "default_max_input_image_bytes")]
    pub max_input_image_bytes: usize,
    /// Prices of the image model (required with `platform = true`).
    #[serde(default)]
    pub price: Option<ImagePrices>,
}

impl Default for ImageGenerationConfig {
    fn default() -> Self {
        Self {
            model: default_image_model(),
            platform: false,
            timeout_secs: default_image_timeout_secs(),
            max_input_images: default_max_input_images(),
            max_input_image_bytes: default_max_input_image_bytes(),
            price: None,
        }
    }
}

impl ImageGenerationConfig {
    /// Reads the platform image key from [`crate::image::PLATFORM_IMAGE_KEY_ENV`].
    /// `Ok(None)` when `platform = false` (the variable is ignored); an error
    /// naming the variable when `platform = true` and it is missing or empty.
    /// `OPENAI_API_KEY` is never read.
    pub fn platform_key_from_env(&self) -> Result<Option<String>, String> {
        self.platform_key_with(|name| std::env::var(name).ok())
    }

    /// [`Self::platform_key_from_env`] with an injectable variable lookup.
    pub fn platform_key_with(
        &self,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<String>, String> {
        if !self.platform {
            return Ok(None);
        }
        let name = crate::image::PLATFORM_IMAGE_KEY_ENV;
        match lookup(name) {
            Some(v) if !v.trim().is_empty() => Ok(Some(v)),
            _ => Err(format!(
                "[image_generation] platform = true requires the {name} environment variable"
            )),
        }
    }

    fn validate_into(&self, problems: &mut Vec<String>) {
        if self.model.trim().is_empty() {
            problems.push("[image_generation]: `model` must not be empty".to_owned());
        }
        if self.timeout_secs < 1 {
            problems.push("[image_generation]: `timeout_secs` must be at least 1".to_owned());
        }
        if !(1..=16).contains(&self.max_input_images) {
            problems.push("[image_generation]: `max_input_images` must be 1 to 16".to_owned());
        }
        if self.max_input_image_bytes == 0 {
            problems.push(
                "[image_generation]: `max_input_image_bytes` must be greater than 0".to_owned(),
            );
        }
        if self.platform && self.price.is_none() {
            problems.push(
                "[image_generation.price]: `platform = true` requires the image model's price"
                    .to_owned(),
            );
        }
    }
}

fn default_image_model() -> String {
    crate::image::DEFAULT_IMAGE_MODEL.to_owned()
}
fn default_image_timeout_secs() -> u64 {
    180
}
fn default_max_input_images() -> usize {
    4
}
fn default_max_input_image_bytes() -> usize {
    20 * 1024 * 1024
}

/// `[image_generation.price]`: the image model's prices in micro-USD per
/// million tokens (image-generation D1, D7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImagePrices {
    pub text_input_per_mtok_micros: u64,
    #[serde(default)]
    pub text_cached_input_per_mtok_micros: u64,
    pub image_input_per_mtok_micros: u64,
    #[serde(default)]
    pub image_cached_input_per_mtok_micros: u64,
    pub image_output_per_mtok_micros: u64,
}

/// Default for [`LineConfig::max_groups`].
pub const DEFAULT_LINE_MAX_GROUPS: u32 = 500;
/// Default for [`LineConfig::max_groups_per_tenant`].
pub const DEFAULT_LINE_MAX_GROUPS_PER_TENANT: u32 = 20;
/// Default for [`LineConfig::reply_window_secs`]: LINE's (unofficial,
/// about one minute) reply token lifetime, less a buffer.
pub const DEFAULT_LINE_REPLY_WINDOW_SECS: u64 = 50;

/// Default for [`LineConfig::history_runs`] (line-history-window).
pub const DEFAULT_LINE_HISTORY_RUNS: u32 = 10;

fn default_line_history_runs() -> u32 {
    DEFAULT_LINE_HISTORY_RUNS
}

/// Default for [`LineConfig::replay_max_age_secs`].
pub const DEFAULT_LINE_REPLAY_MAX_AGE_SECS: u64 = 1800;
/// Default for [`LineConfig::event_retention_days`].
pub const DEFAULT_LINE_EVENT_RETENTION_DAYS: u32 = 7;

fn default_line_replay_max_age_secs() -> u64 {
    DEFAULT_LINE_REPLAY_MAX_AGE_SECS
}

fn default_line_event_retention_days() -> u32 {
    DEFAULT_LINE_EVENT_RETENTION_DAYS
}

fn default_line_max_groups() -> u32 {
    DEFAULT_LINE_MAX_GROUPS
}

fn default_line_max_groups_per_tenant() -> u32 {
    DEFAULT_LINE_MAX_GROUPS_PER_TENANT
}

fn default_line_reply_window_secs() -> u64 {
    DEFAULT_LINE_REPLY_WINDOW_SECS
}

/// `[line]`: the channel secret and access token are read from
/// `LINE_CHANNEL_SECRET` and `LINE_CHANNEL_ACCESS_TOKEN` (see
/// [`LineSettings::resolve`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Most groups claimed on the platform in total (`>= 1`).
    #[serde(default = "default_line_max_groups")]
    pub max_groups: u32,
    /// Most groups one tenant may claim (`>= 1`).
    #[serde(default = "default_line_max_groups_per_tenant")]
    pub max_groups_per_tenant: u32,
    /// Expected reply token lifetime in seconds (`1..=55`). Results always
    /// try the (free) reply token first, whatever their age, and are pushed
    /// only when LINE refuses it (line-reply-first); a reply accepted after
    /// this many seconds is logged as `line: late reply accepted`.
    #[serde(default = "default_line_reply_window_secs")]
    pub reply_window_secs: u64,
    /// Stored webhook events older than this many seconds are skipped
    /// instead of replayed after a restart (`>= 60`).
    #[serde(default = "default_line_replay_max_age_secs")]
    pub replay_max_age_secs: u64,
    /// Days finished webhook event records are kept (`>= 1`).
    #[serde(default = "default_line_event_retention_days")]
    pub event_retention_days: u32,
    /// Model requests of LINE conversations carry only the messages of the
    /// last this many runs (question and answer); `0`: all of them.
    #[serde(default = "default_line_history_runs")]
    pub history_runs: u32,
}

/// LINE as resolved at startup: enabled and holding both secrets. `Debug`
/// never prints them.
#[derive(Clone, PartialEq, Eq)]
pub struct LineSettings {
    channel_secret: String,
    access_token: String,
    pub max_groups: u32,
    pub max_groups_per_tenant: u32,
    pub reply_window_secs: u64,
    pub replay_max_age_secs: u64,
    pub event_retention_days: u32,
    pub history_runs: u32,
}

impl fmt::Debug for LineSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LineSettings")
            .field("channel_secret", &"<redacted>")
            .field("access_token", &"<redacted>")
            .field("max_groups", &self.max_groups)
            .field("max_groups_per_tenant", &self.max_groups_per_tenant)
            .field("reply_window_secs", &self.reply_window_secs)
            .field("replay_max_age_secs", &self.replay_max_age_secs)
            .field("event_retention_days", &self.event_retention_days)
            .field("history_runs", &self.history_runs)
            .finish()
    }
}

impl LineSettings {
    pub const LINE_CHANNEL_SECRET: &'static str = "LINE_CHANNEL_SECRET";
    pub const LINE_CHANNEL_ACCESS_TOKEN: &'static str = "LINE_CHANNEL_ACCESS_TOKEN";

    /// The channel secret (webhook signatures). Never log it.
    pub fn channel_secret(&self) -> &str {
        &self.channel_secret
    }

    /// The channel access token (Messaging API calls). Never log it.
    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    /// Settings built directly (tests).
    pub fn new(channel_secret: &str, access_token: &str, config: &LineConfig) -> Self {
        Self {
            channel_secret: channel_secret.to_owned(),
            access_token: access_token.to_owned(),
            max_groups: config.max_groups,
            max_groups_per_tenant: config.max_groups_per_tenant,
            reply_window_secs: config.reply_window_secs,
            replay_max_age_secs: config.replay_max_age_secs,
            event_retention_days: config.event_retention_days,
            history_runs: config.history_runs,
        }
    }

    /// `None` when `[line]` is absent or `enabled = false`. When it is
    /// enabled but a secret is missing or empty, logs an error and returns
    /// `None`: LINE is disabled, startup continues.
    pub fn resolve(config: &Config, vars: &HashMap<String, String>) -> Option<Self> {
        let line = config.line.as_ref().filter(|l| l.enabled)?;
        let get = |name: &str| vars.get(name).filter(|v| !v.is_empty());
        match (
            get(Self::LINE_CHANNEL_SECRET),
            get(Self::LINE_CHANNEL_ACCESS_TOKEN),
        ) {
            (Some(secret), Some(token)) => Some(Self::new(secret, token, line)),
            _ => {
                tracing::error!(
                    "[line] is enabled but {} or {} is not set; LINE is disabled",
                    Self::LINE_CHANNEL_SECRET,
                    Self::LINE_CHANNEL_ACCESS_TOKEN
                );
                None
            }
        }
    }

    /// [`LineSettings::resolve`] over the process environment.
    pub fn from_env(config: &Config) -> Option<Self> {
        let vars: HashMap<String, String> = std::env::vars().collect();
        Self::resolve(config, &vars)
    }
}

/// `[line_login]` (console-line-login D3): the LINE Login channel used to
/// sign in to the console. The channel secret is read from
/// `LINE_LOGIN_CHANNEL_SECRET` (see [`LineLoginSettings::resolve`]). The
/// channel must be in the same LINE provider as the shared official account,
/// so that the user id from sign-in is the one the account's 1:1 chats see.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineLoginConfig {
    /// The LINE Login channel id (digits, from the LINE Developers Console).
    pub channel_id: String,
}

/// LINE Login as resolved at startup: the channel id and its secret.
/// `Debug` never prints the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct LineLoginSettings {
    pub channel_id: String,
    channel_secret: String,
}

impl fmt::Debug for LineLoginSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LineLoginSettings")
            .field("channel_id", &self.channel_id)
            .field("channel_secret", &"<redacted>")
            .finish()
    }
}

impl LineLoginSettings {
    pub const LINE_LOGIN_CHANNEL_SECRET: &'static str = "LINE_LOGIN_CHANNEL_SECRET";

    /// The channel secret (token exchange). Never log it.
    pub fn channel_secret(&self) -> &str {
        &self.channel_secret
    }

    /// Settings built directly (tests).
    pub fn new(channel_id: &str, channel_secret: &str) -> Self {
        Self {
            channel_id: channel_id.to_owned(),
            channel_secret: channel_secret.to_owned(),
        }
    }

    /// `None` when `[line_login]` is absent. When it is present but
    /// `LINE_LOGIN_CHANNEL_SECRET` is missing or empty, logs an error and
    /// returns `None`: LINE sign-in is disabled, startup continues (like
    /// `[line]` and `[shared_bot]`).
    pub fn resolve(config: &Config, vars: &HashMap<String, String>) -> Option<Self> {
        let ll = config.line_login.as_ref()?;
        match vars
            .get(Self::LINE_LOGIN_CHANNEL_SECRET)
            .filter(|v| !v.is_empty())
        {
            Some(secret) => Some(Self::new(&ll.channel_id, secret)),
            None => {
                tracing::error!(
                    "[line_login] is set but {} is not; LINE sign-in is disabled",
                    Self::LINE_LOGIN_CHANNEL_SECRET
                );
                None
            }
        }
    }

    /// [`LineLoginSettings::resolve`] over the process environment.
    pub fn from_env(config: &Config) -> Option<Self> {
        let vars: HashMap<String, String> = std::env::vars().collect();
        Self::resolve(config, &vars)
    }
}

/// Default for [`SharedBotConfig::max_guilds`]: below Discord's limit of 100
/// guilds for unverified bots, leaving a buffer.
pub const DEFAULT_SHARED_BOT_MAX_GUILDS: u32 = 90;

fn default_shared_bot_max_guilds() -> u32 {
    DEFAULT_SHARED_BOT_MAX_GUILDS
}

/// `[shared_bot]`: the bot token is read from `DISCORD_BOT_TOKEN` (see
/// [`SharedBotSettings::resolve`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedBotConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Capacity: most guilds the shared bot may serve in total (`>= 1`).
    #[serde(default = "default_shared_bot_max_guilds")]
    pub max_guilds: u32,
}

/// The shared bot as resolved at startup: enabled and holding a token.
/// `Debug` never prints the token.
#[derive(Clone, PartialEq, Eq)]
pub struct SharedBotSettings {
    token: String,
    pub max_guilds: u32,
}

impl fmt::Debug for SharedBotSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedBotSettings")
            .field("token", &"<redacted>")
            .field("max_guilds", &self.max_guilds)
            .finish()
    }
}

impl SharedBotSettings {
    pub const DISCORD_BOT_TOKEN: &'static str = "DISCORD_BOT_TOKEN";

    /// The bot token. Platform use only (connecting to the gateway); never
    /// log it.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// `None` when `[shared_bot]` is absent or `enabled = false`. When it is
    /// enabled but `DISCORD_BOT_TOKEN` is missing or empty, logs an error
    /// and returns `None`: the shared bot is disabled, startup continues.
    pub fn resolve(config: &Config, vars: &HashMap<String, String>) -> Option<Self> {
        let sb = config.shared_bot.as_ref().filter(|s| s.enabled)?;
        match vars.get(Self::DISCORD_BOT_TOKEN).filter(|v| !v.is_empty()) {
            Some(token) => Some(Self {
                token: token.clone(),
                max_guilds: sb.max_guilds,
            }),
            None => {
                tracing::error!(
                    "[shared_bot] is enabled but {} is not set; the shared bot is disabled",
                    Self::DISCORD_BOT_TOKEN
                );
                None
            }
        }
    }

    /// [`SharedBotSettings::resolve`] over the process environment.
    pub fn from_env(config: &Config) -> Option<Self> {
        let vars: HashMap<String, String> = std::env::vars().collect();
        Self::resolve(config, &vars)
    }
}

/// Container runtime the tool sandboxes run under (gvisor-sandbox design D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerRuntime {
    /// gVisor: the sandbox does not share the host kernel's system call
    /// interface. The secure default.
    #[default]
    Runsc,
    /// The engine's ordinary runtime. Only for development machines that
    /// cannot run gVisor (macOS / OrbStack); unsuitable for multi-tenant
    /// production.
    Runc,
}

impl ContainerRuntime {
    /// Name the runtime is registered under in the container engine.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Runsc => "runsc",
            Self::Runc => "runc",
        }
    }

    /// Whether this runtime gives the strong (gVisor) isolation.
    pub fn is_isolated(self) -> bool {
        matches!(self, Self::Runsc)
    }
}

impl fmt::Display for ContainerRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Allowed range of [`SandboxSettings::orphan_sweep_secs`]. The upper bound
/// keeps late-created containers from outliving the 10 minutes the
/// agent-runtime spec allows.
pub const ORPHAN_SWEEP_SECS_RANGE: std::ops::RangeInclusive<u64> = 60..=600;

/// Default of [`SandboxSettings::container_user`].
pub const DEFAULT_CONTAINER_USER: &str = "1000:1000";

/// `[sandbox]` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SandboxSettings {
    /// Container runtime of the tool sandboxes (default `runsc`).
    pub runtime: ContainerRuntime,
    /// Interval of the periodic removal of leftover run containers, in
    /// seconds (default 300, allowed 60–600).
    pub orphan_sweep_secs: u64,
    /// Numeric `uid:gid` tool containers run as **when the platform runs as
    /// root** (the workspace is then handed to it). Neither may be 0.
    /// Otherwise containers run as the platform's own uid:gid (gvisor-sandbox
    /// design D3). Default `1000:1000`.
    pub container_user: String,
    /// DNS servers of egress sandboxes. Empty (default): under runc,
    /// Docker's embedded resolver; under gVisor, which cannot reach that
    /// resolver, the host's non-loopback resolvers (see `docs/sandbox.md`).
    pub dns: Vec<std::net::IpAddr>,
    /// Extra `ip:port` addresses the startup egress probe tries to connect
    /// to (gvisor-sandbox design D7), e.g. a database on the host's private
    /// network. Besides these the probe always tries the cloud metadata
    /// service, the egress bridge's gateway and the host's own address on
    /// the platform's web port. Any of them reachable: egress is disabled.
    pub egress_probe_targets: Vec<std::net::SocketAddr>,
}

impl SandboxSettings {
    /// [`SandboxSettings::orphan_sweep_secs`] as a duration.
    pub fn orphan_sweep_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.orphan_sweep_secs)
    }
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            runtime: ContainerRuntime::default(),
            orphan_sweep_secs: 300,
            container_user: DEFAULT_CONTAINER_USER.to_owned(),
            dns: Vec::new(),
            egress_probe_targets: Vec::new(),
        }
    }
}

/// Web console settings. The OAuth client secret is read from
/// `DISCORD_CLIENT_SECRET` (see [`ConsoleSecrets`]).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsoleConfig {
    /// Discord OAuth application client id.
    pub client_id: String,
    /// Where tenants can contact the platform operator (shown on the quota
    /// and suspension pages). Optional (design D13).
    #[serde(default)]
    pub support_url: Option<String>,
}

/// Platform-wide tenant defaults and the ceilings tenants may configure.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TenantsConfig {
    /// Default monthly spending quota per billing account, in USD (`>= 0`);
    /// shared by every tenant the account pays for (billing-accounts). Use
    /// [`TenantsConfig::default_monthly_quota_micros`] for the stored form.
    pub default_monthly_quota_usd: f64,
    /// Default number of concurrent runs per billing account (`>= 1`),
    /// shared by the tenants it pays for.
    pub default_max_concurrent_runs: u32,
    /// Upper bound for per-agent container resources a tenant may configure.
    pub max_resources: ResourceLimits,
}

impl Default for TenantsConfig {
    fn default() -> Self {
        Self {
            default_monthly_quota_usd: 50.0,
            default_max_concurrent_runs: 2,
            max_resources: ResourceLimits::default(),
        }
    }
}

impl TenantsConfig {
    /// Default monthly quota as integer micro-USD. Only valid after the
    /// config passed validation (which rejects unconvertible values).
    pub fn default_monthly_quota_micros(&self) -> i64 {
        usd_to_micros(self.default_monthly_quota_usd).unwrap_or(0)
    }
}

/// Convert a USD amount to integer micro-USD, rounding to the nearest micro.
/// Rejects negative, non-finite and out-of-range values.
pub fn usd_to_micros(usd: f64) -> Result<i64, String> {
    if !usd.is_finite() {
        return Err(format!("{usd} is not a finite number"));
    }
    if usd < 0.0 {
        return Err(format!("{usd} must not be negative"));
    }
    let micros = (usd * 1_000_000.0).round();
    // 2^63 as f64 is exact; anything at or above it does not fit in i64.
    if micros >= 9_223_372_036_854_775_808.0 {
        return Err(format!("{usd} is too large"));
    }
    Ok(micros as i64)
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServerConfig {
    /// Listen address for the public web routes (behind a reverse proxy).
    pub listen: String,
    /// Request header carrying the real client IP, set by the reverse proxy
    /// or tunnel (e.g. `CF-Connecting-IP`). Only honoured when the TCP peer
    /// is a loopback address (security-hardening D4).
    pub client_ip_header: Option<String>,
    /// Allow `listen` to be a non-loopback address (security-hardening D5).
    pub allow_public_listen: bool,
    /// Time a connection may take to send its request headers.
    pub header_read_timeout_secs: u64,
    /// Time one request may take to be handled.
    pub request_timeout_secs: u64,
    /// Largest accepted request body.
    pub max_body_bytes: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            client_ip_header: None,
            allow_public_listen: false,
            header_read_timeout_secs: 10,
            request_timeout_secs: 30,
            max_body_bytes: 1024 * 1024,
        }
    }
}

impl ServerConfig {
    pub fn header_read_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.header_read_timeout_secs)
    }
    pub fn request_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.request_timeout_secs)
    }
}

/// `[rate_limits]`: HTTP rate limits (security-hardening D3). Rates are
/// per minute; `*_burst` is how many requests may arrive at once.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RateLimitsConfig {
    /// Unauthenticated sensitive endpoints, per client IP.
    pub unauth_per_minute: u32,
    pub unauth_burst: u32,
    /// State-changing console requests, per session.
    pub console_write_per_minute: u32,
    pub console_write_burst: u32,
    /// Most keys one limiter tracks at once.
    pub max_keys: usize,
}

impl Default for RateLimitsConfig {
    fn default() -> Self {
        Self {
            unauth_per_minute: 30,
            unauth_burst: 10,
            console_write_per_minute: 60,
            console_write_burst: 20,
            max_keys: 100_000,
        }
    }
}

/// `[security]`: security event log (security-hardening D6).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SecurityConfig {
    /// Security events older than this many days are deleted.
    pub audit_retention_days: u32,
}

/// Shortest allowed `[security] audit_retention_days`.
pub const MIN_AUDIT_RETENTION_DAYS: u32 = 7;

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            audit_retention_days: 180,
        }
    }
}

impl SecurityConfig {
    pub fn audit_retention(&self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::from(self.audit_retention_days) * 86_400)
    }
}

/// `[trace]`: per-run trace files under `<data_dir>/runs/` (run-cost-trace D5).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TraceConfig {
    /// Whether runs write a trace file. Run records are kept either way.
    pub enabled: bool,
    /// Trace date directories older than this many days are deleted.
    pub retention_days: u32,
}

/// Shortest allowed `[trace] retention_days`.
pub const MIN_TRACE_RETENTION_DAYS: u32 = 1;

/// `[testing]`: test accounts and CLI-issued console sessions
/// (staging-e2e-session D2). Only for staging.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TestingConfig {
    /// Whether `agentsd testing` may issue console sessions for test
    /// accounts, and whether the console accepts them.
    pub cli_sessions: bool,
    /// Lifetime of an issued test session, in seconds.
    pub session_ttl_secs: u64,
}

/// Longest allowed `[testing] session_ttl_secs` (one day).
pub const MAX_TEST_SESSION_TTL_SECS: u64 = 86_400;

impl Default for TestingConfig {
    fn default() -> Self {
        Self {
            cli_sessions: false,
            session_ttl_secs: 3_600,
        }
    }
}

impl TestingConfig {
    pub fn session_ttl(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.session_ttl_secs)
    }
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: 90,
        }
    }
}

impl TraceConfig {
    pub fn retention(&self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::from(self.retention_days) * 86_400)
    }
}

/// RFC 7230 token check for a header name (core does not depend on http).
fn header_name_invalid(name: &str) -> bool {
    name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn default_listen() -> String {
    "127.0.0.1:8080".into()
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeImageConfig {
    /// Image reference including a pinned tag, e.g. `ghcr.io/org/agents-tools:0.1.0`.
    pub image: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LimitsConfig {
    pub max_concurrent_runs: usize,
    pub run_timeout_secs: u64,
    pub schedule_min_interval_secs: u64,
    pub schedule_catch_up_secs: u64,
    pub resources: ResourceLimits,
    /// Maximum number of model calls in one run of the agent tool loop.
    pub max_model_calls: u32,
    /// Tool results larger than this are truncated before being sent to the model.
    pub tool_result_max_bytes: usize,
    /// Messages of one Discord user (per tenant) accepted for a run within
    /// `user_message_window_secs`; 0 disables the limit (security-hardening D9).
    pub user_messages_per_window: u32,
    pub user_message_window_secs: u64,
    /// Images of one message sent to the model; further ones are noted as
    /// not shown. 0 sends no images (agent-image-input).
    pub images_per_message: usize,
    /// Images expanded per model request, newest first; older ones are
    /// replaced by a text placeholder. 0 expands none.
    pub image_history_max: usize,
    /// Longest message a member may send on the console's Chat page, in
    /// characters (console-webchat).
    pub console_message_max_chars: usize,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_concurrent_runs: 2,
            run_timeout_secs: 600,
            schedule_min_interval_secs: 300,
            schedule_catch_up_secs: 3600,
            resources: ResourceLimits::default(),
            max_model_calls: 50,
            tool_result_max_bytes: 102_400,
            user_messages_per_window: 20,
            user_message_window_secs: 600,
            images_per_message: 5,
            image_history_max: 10,
            console_message_max_chars: 8_000,
        }
    }
}

/// Which model API the platform calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// Anthropic API (`ANTHROPIC_API_KEY`).
    #[default]
    Anthropic,
    /// Amazon Bedrock (`region` required).
    Bedrock,
    /// OpenAI API. Never a platform provider (platform-fixed-model D3):
    /// only tenant keys use it. Mirrors
    /// `agents_model::ProviderKind` (core does not depend on agents-model).
    #[serde(rename = "openai")]
    OpenAi,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Bedrock => "bedrock",
            Self::OpenAi => "openai",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How requests to Bedrock are authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BedrockAuth {
    /// AWS SigV4 with credentials from the standard AWS credential chain.
    #[default]
    Sigv4,
    /// Bedrock API key from `AWS_BEARER_TOKEN_BEDROCK`.
    Bearer,
}

/// `[model_provider]` table.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelProviderConfig {
    pub kind: ProviderKind,
    /// AWS region; required for `bedrock`, not allowed for `anthropic`.
    #[serde(default)]
    pub region: Option<String>,
    /// Only meaningful for `bedrock`.
    #[serde(default)]
    pub auth: BedrockAuth,
    /// The one model runs on platform credentials use (platform-fixed-model
    /// D1); must be a catalog model the provider serves (checked at startup,
    /// where the catalog is known).
    pub model: String,
    /// The effort runs on platform credentials use.
    #[serde(default)]
    pub effort: Effort,
    /// `[model_provider.price]`: the platform model's price, the only price
    /// the platform meters with.
    pub price: PlatformPrice,
    /// Optional `[model_provider.openai]`: the OpenAI API endpoint override
    /// for tenant OpenAI keys. It does not enable platform OpenAI
    /// credentials (platform-fixed-model D3).
    #[serde(default)]
    pub openai: Option<OpenAiProviderConfig>,
    /// Optional `[model_provider.context_editing]` (context-editing D1);
    /// every field has a default, so the table may be omitted.
    #[serde(default)]
    pub context_editing: ContextEditingConfig,
    /// Optional `[model_provider.compaction]` (conversation-compaction D8);
    /// every field has a default, so the table may be omitted.
    #[serde(default)]
    pub compaction: CompactionConfig,
}

/// `[model_provider.compaction]` table (conversation-compaction D8,
/// compaction-platform-summary D2): background compaction of long
/// conversations into a platform-generated text summary. The stored
/// messages are never modified.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CompactionConfig {
    /// `false`: no new compactions, and stored ones are not used (the full
    /// history is sent).
    pub enabled: bool,
    /// Prompt size (input + cache read + cache creation) of a run's last
    /// model call at or above which a compaction starts (>= 1).
    pub trigger_prompt_tokens: u64,
    /// Most recent runs kept verbatim (>= 0).
    pub keep_recent_runs: u64,
    /// `max_tokens` of the summary call, thinking included (>= 1024).
    pub max_tokens: u64,
    /// Optional summary model (first-party id). `None` (the default): the
    /// run's own model summarizes, i.e. the platform model on platform
    /// credentials. When set it must be a catalog Claude model the
    /// provider serves (checked at startup, where the catalog is known)
    /// and `price` is required.
    pub model: Option<String>,
    /// `[model_provider.compaction.price]`: the price of `model`, used to
    /// meter summary calls made with it. Only allowed together with
    /// `model`.
    pub price: Option<PlatformPrice>,
    /// Idle pre-compaction (idle-warm-compaction D3/D5): after a run, a
    /// conversation that stays quiet is summarized in the background before
    /// the provider cache expires. `false` turns off only the idle kind;
    /// `enabled = false` turns off both.
    pub idle_enabled: bool,
    /// Seconds after the start of a run's last model call at which the idle
    /// compaction starts (60..=280; the cache TTL is 300).
    pub idle_after_secs: u64,
    /// Seconds after the idle summary request started before an idle
    /// summary is used (>= 300, the cache TTL); earlier, the full history
    /// still reads the cache.
    pub idle_apply_after_secs: u64,
    /// Minimum prompt size of a run's last model call for an idle
    /// compaction (compaction-summary-size D4: 40,000 by default).
    pub idle_min_prompt_tokens: u64,
    /// Estimated tokens of the messages a compaction would summarize below
    /// which no summary call is made (compaction-summary-size D2); `0`
    /// turns the check off.
    pub min_summarized_tokens: u64,
    /// compaction-clear-kept-tool-results D1/D3: a new summary records the
    /// kept runs' range and [`Self::kept_tool_result_max_chars`], and the
    /// requests that use it cut longer tool results in that range. `false`:
    /// new summaries record nothing (already recorded ones still cut).
    pub clear_kept_tool_results: bool,
    /// Characters of a kept tool result's text sent when it is cut (>= 1).
    pub kept_tool_result_max_chars: u64,
}

/// Bounds of `[model_provider.compaction] idle_after_secs` (D5): at least a
/// minute, and early enough to start before the 300 s cache TTL ends.
pub const IDLE_AFTER_SECS_RANGE: std::ops::RangeInclusive<u64> = 60..=280;

/// Minimum `[model_provider.compaction] idle_apply_after_secs`: the provider
/// cache TTL (D4/D5).
pub const IDLE_APPLY_AFTER_MIN_SECS: u64 = 300;

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            trigger_prompt_tokens: 50_000,
            keep_recent_runs: 1,
            max_tokens: 32_000,
            model: None,
            price: None,
            idle_enabled: true,
            idle_after_secs: 240,
            idle_apply_after_secs: 300,
            idle_min_prompt_tokens: 40_000,
            min_summarized_tokens: 10_000,
            clear_kept_tool_results: true,
            kept_tool_result_max_chars: 2_000,
        }
    }
}

/// `[model_provider.context_editing]` table (context-editing D1): when the
/// Claude providers clear old tool results and thinking blocks from the
/// prompt. The stored conversation is never modified.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ContextEditingConfig {
    /// `false`: requests carry no `context_management` and no beta header.
    pub enabled: bool,
    /// Prompt input tokens above which tool uses are cleared (>= 1).
    pub trigger_input_tokens: u64,
    /// Most recent tool use/result pairs kept.
    pub keep_tool_uses: u64,
    /// Minimum input tokens each clearing must free.
    pub clear_at_least_input_tokens: u64,
    /// Also clear tool call inputs, not only results.
    pub clear_tool_inputs: bool,
    /// Most recent turns whose thinking blocks are kept (>= 1). Unset (the
    /// default): all thinking blocks are kept (idle-warm-compaction D7), so
    /// a new user turn does not invalidate the cached prefix.
    pub keep_thinking_turns: Option<u64>,
}

impl Default for ContextEditingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            trigger_input_tokens: 60_000,
            keep_tool_uses: 5,
            clear_at_least_input_tokens: 20_000,
            clear_tool_inputs: true,
            keep_thinking_turns: None,
        }
    }
}

/// `[model_provider.openai]` table: where tenant OpenAI keys are sent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenAiProviderConfig {
    /// API base URL override (http/https only); intended for tests.
    #[serde(default)]
    pub base_url: Option<String>,
}

/// `[model_provider.price]`: the platform model's prices in micro-USD per
/// million tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformPrice {
    pub input_per_mtok_micros: u64,
    pub output_per_mtok_micros: u64,
    pub cache_write_per_mtok_micros: u64,
    pub cache_read_per_mtok_micros: u64,
}

/// One price-table entry used for metering: prices in micro-USD per
/// million tokens. The platform's table holds one entry, the platform
/// model's ([`Config::platform_pricing`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PricingEntry {
    pub provider: ProviderKind,
    pub model: String,
    pub input_per_mtok_micros: u64,
    pub output_per_mtok_micros: u64,
    pub cache_write_per_mtok_micros: u64,
    pub cache_read_per_mtok_micros: u64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoogleConfig {
    pub client_id: String,
    /// Browser API key used by the Picker.
    pub api_key: String,
    /// Google Cloud project number, passed to `Picker.setAppId`.
    pub project_number: String,
    /// Enables the Google Calendar connector (`/calendar`).
    #[serde(default)]
    pub calendar: bool,
    /// IANA time zone used for the agent calendar and event times.
    #[serde(default)]
    pub calendar_time_zone: Option<String>,
}

impl GoogleConfig {
    /// Effective calendar time zone: `calendar_time_zone`, else `"UTC"`.
    pub fn calendar_time_zone(&self) -> &str {
        self.calendar_time_zone.as_deref().unwrap_or("UTC")
    }
}

/// The platform's GitHub App (github-connector D1, D8). Its secrets (App
/// private key, client secret) come from the environment, see
/// [`GithubSecrets`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubConfig {
    /// Numeric App ID.
    pub app_id: u64,
    /// OAuth client id of the App (also the JWT issuer).
    pub client_id: String,
    /// App slug, as in `https://github.com/apps/<slug>`.
    pub slug: String,
}

impl GithubConfig {
    fn validate_into(&self, problems: &mut Vec<String>) {
        if self.app_id == 0 {
            problems.push("[github]: `app_id` must be the GitHub App's numeric ID".to_owned());
        }
        if self.client_id.trim().is_empty() || self.client_id.trim() != self.client_id {
            problems.push(
                "[github]: `client_id` must not be empty or have surrounding spaces".to_owned(),
            );
        }
        let slug_ok = !self.slug.is_empty()
            && self
                .slug
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !slug_ok {
            problems.push(
                "[github]: `slug` must be the App's slug from https://github.com/apps/<slug> \
                 (lowercase letters, digits and '-')"
                    .to_owned(),
            );
        }
    }
}

/// Top-level blocks of earlier versions that now live in the web console.
const CONSOLE_MANAGED_BLOCKS: &[(&str, &str)] = &[
    (
        "agent",
        "[[agent]]: agents are now managed per workspace in the web console",
    ),
    (
        "discord",
        "[discord]: Discord bots, allowed servers and admins are now managed per workspace in \
         the web console",
    ),
];

impl Config {
    /// Read and parse a config file. A relative `data_dir` is resolved
    /// against the config file's directory.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        let mut cfg = Self::parse(&text).map_err(|message| ConfigError::Parse {
            path: path.to_owned(),
            message,
        })?;
        let base = path.parent().unwrap_or(Path::new("."));
        cfg.resolve_relative_paths(base);
        Ok(cfg)
    }

    /// Parse config text; the error message names the offending key (never
    /// a value). The removed `[[agent]]` and `[discord]` blocks are rejected
    /// with a pointer to the web console.
    pub fn parse(text: &str) -> Result<Self, String> {
        reject_console_managed_blocks(text)?;
        let cfg: Self = toml::from_str(text).map_err(|e| toml_error_without_source(text, &e))?;
        cfg.check_structure()?;
        Ok(cfg)
    }

    /// Cross-field checks that serde cannot express; all problems at once.
    fn check_structure(&self) -> Result<(), String> {
        let mut problems = Vec::new();
        let mp = &self.model_provider;
        match (mp.kind, &mp.region) {
            (ProviderKind::Bedrock, None) => problems
                .push("[model_provider]: `region` is required when kind = \"bedrock\"".to_owned()),
            (ProviderKind::Bedrock, Some(r)) if r.trim().is_empty() => {
                problems.push("[model_provider]: `region` must not be empty".to_owned())
            }
            (ProviderKind::Anthropic, Some(_)) => problems.push(
                "[model_provider]: `region` is only allowed when kind = \"bedrock\"".to_owned(),
            ),
            _ => {}
        }
        if mp.kind == ProviderKind::OpenAi {
            // `[model_provider]` is the platform's Claude provider; OpenAI
            // models are served with tenant keys only (platform-fixed-model D3).
            problems.push(
                "[model_provider]: `kind` must be \"anthropic\" or \"bedrock\" \
                 (OpenAI models are only available with a workspace's own key)"
                    .to_owned(),
            );
        }
        if let Some(url) = mp.openai.as_ref().and_then(|o| o.base_url.as_deref())
            && !(url.starts_with("https://") || url.starts_with("http://"))
        {
            problems.push(
                "[model_provider.openai]: `base_url` must start with https:// or http://"
                    .to_owned(),
            );
        }
        let ce = &mp.context_editing;
        if ce.trigger_input_tokens == 0 {
            problems.push(
                "[model_provider.context_editing]: `trigger_input_tokens` must be at least 1"
                    .to_owned(),
            );
        }
        if ce.keep_thinking_turns == Some(0) {
            problems.push(
                "[model_provider.context_editing]: `keep_thinking_turns` must be at least 1"
                    .to_owned(),
            );
        }
        let cp = &mp.compaction;
        if cp.trigger_prompt_tokens == 0 {
            problems.push(
                "[model_provider.compaction]: `trigger_prompt_tokens` must be at least 1"
                    .to_owned(),
            );
        }
        if cp.max_tokens < 1024 {
            problems
                .push("[model_provider.compaction]: `max_tokens` must be at least 1024".to_owned());
        }
        if !IDLE_AFTER_SECS_RANGE.contains(&cp.idle_after_secs) {
            problems.push(format!(
                "[model_provider.compaction]: `idle_after_secs` must be between {} and {}",
                IDLE_AFTER_SECS_RANGE.start(),
                IDLE_AFTER_SECS_RANGE.end()
            ));
        }
        if cp.kept_tool_result_max_chars == 0 {
            problems.push(
                "[model_provider.compaction]: `kept_tool_result_max_chars` must be at least 1"
                    .to_owned(),
            );
        }
        if cp.idle_apply_after_secs < IDLE_APPLY_AFTER_MIN_SECS {
            problems.push(format!(
                "[model_provider.compaction]: `idle_apply_after_secs` must be at least \
                 {IDLE_APPLY_AFTER_MIN_SECS}"
            ));
        }
        // compaction-platform-summary D2: a separate summary model needs its
        // own price, and a price without a model would never be used.
        match (cp.model.as_deref(), cp.price.is_some()) {
            (Some(m), _) if m.trim().is_empty() => {
                problems.push("[model_provider.compaction]: `model` must not be empty".to_owned())
            }
            (Some(_), false) => problems.push(
                "[model_provider.compaction]: `model` requires [model_provider.compaction.price] \
                 (the summary model's price)"
                    .to_owned(),
            ),
            (None, true) => problems.push(
                "[model_provider.compaction.price] is only allowed together with \
                 [model_provider.compaction] `model`"
                    .to_owned(),
            ),
            _ => {}
        }
        if let Some(ig) = &self.image_generation {
            ig.validate_into(&mut problems);
        }
        if let Some(c) = &self.console
            && c.client_id.trim().is_empty()
        {
            problems.push("[console]: `client_id` must not be empty".to_owned());
        }
        if let Some(url) = self.console.as_ref().and_then(|c| c.support_url.as_deref())
            && !(url.starts_with("https://")
                || url.starts_with("http://")
                || url.starts_with("mailto:"))
        {
            problems.push(
                "[console]: `support_url` must start with https://, http:// or mailto:".to_owned(),
            );
        }
        if let Some(sb) = &self.shared_bot
            && sb.max_guilds < 1
        {
            problems.push("[shared_bot]: `max_guilds` must be >= 1".to_owned());
        }
        if let Some(line) = &self.line {
            if line.max_groups < 1 {
                problems.push("[line]: `max_groups` must be >= 1".to_owned());
            }
            if line.max_groups_per_tenant < 1 {
                problems.push("[line]: `max_groups_per_tenant` must be >= 1".to_owned());
            }
            if !(1..=55).contains(&line.reply_window_secs) {
                problems.push("[line]: `reply_window_secs` must be between 1 and 55".to_owned());
            }
            if line.replay_max_age_secs < 60 {
                problems.push("[line]: `replay_max_age_secs` must be >= 60".to_owned());
            }
            if line.event_retention_days < 1 {
                problems.push("[line]: `event_retention_days` must be >= 1".to_owned());
            }
        }
        self.ingress.validate_into(&mut problems);
        if let Some(ll) = &self.line_login {
            let id = ll.channel_id.trim();
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
                problems.push("[line_login]: `channel_id` must be the channel's digits".to_owned());
            }
        }
        let t = &self.tenants;
        if let Err(e) = usd_to_micros(t.default_monthly_quota_usd) {
            problems.push(format!("[tenants]: `default_monthly_quota_usd`: {e}"));
        }
        if t.default_max_concurrent_runs < 1 {
            problems.push("[tenants]: `default_max_concurrent_runs` must be >= 1".to_owned());
        }
        let max = &t.max_resources;
        if !max.cpus.is_finite() || max.cpus <= 0.0 {
            problems.push("[tenants.max_resources]: `cpus` must be > 0".to_owned());
        }
        if max.memory_mb == 0 {
            problems.push("[tenants.max_resources]: `memory_mb` must be > 0".to_owned());
        }
        if max.pids < 1 {
            problems.push("[tenants.max_resources]: `pids` must be >= 1".to_owned());
        }
        let def = &self.limits.resources;
        if def.cpus > max.cpus {
            problems.push(format!(
                "[limits.resources]: `cpus` ({}) exceeds [tenants.max_resources] `cpus` ({})",
                def.cpus, max.cpus
            ));
        }
        if def.memory_mb > max.memory_mb {
            problems.push(format!(
                "[limits.resources]: `memory_mb` ({}) exceeds [tenants.max_resources] \
                 `memory_mb` ({})",
                def.memory_mb, max.memory_mb
            ));
        }
        if def.pids > max.pids {
            problems.push(format!(
                "[limits.resources]: `pids` ({}) exceeds [tenants.max_resources] `pids` ({})",
                def.pids, max.pids
            ));
        }
        let srv = &self.server;
        if srv.header_read_timeout_secs == 0 {
            problems.push("[server]: `header_read_timeout_secs` must be >= 1".to_owned());
        }
        if srv.request_timeout_secs == 0 {
            problems.push("[server]: `request_timeout_secs` must be >= 1".to_owned());
        }
        if srv.max_body_bytes < 64 * 1024 {
            problems.push("[server]: `max_body_bytes` must be >= 65536".to_owned());
        }
        if let Some(h) = &srv.client_ip_header
            && header_name_invalid(h)
        {
            problems.push(format!(
                "[server]: `client_ip_header` {h:?} is not a valid HTTP header name"
            ));
        }
        let rl = &self.rate_limits;
        for (name, v) in [
            ("unauth_per_minute", rl.unauth_per_minute),
            ("unauth_burst", rl.unauth_burst),
            ("console_write_per_minute", rl.console_write_per_minute),
            ("console_write_burst", rl.console_write_burst),
        ] {
            if v == 0 {
                problems.push(format!("[rate_limits]: `{name}` must be >= 1"));
            }
        }
        if rl.max_keys < 1000 {
            problems.push("[rate_limits]: `max_keys` must be >= 1000".to_owned());
        }
        if self.limits.user_messages_per_window > 0 && self.limits.user_message_window_secs == 0 {
            problems.push(
                "[limits]: `user_message_window_secs` must be >= 1 when \
                 `user_messages_per_window` is set"
                    .to_owned(),
            );
        }
        if self.security.audit_retention_days < MIN_AUDIT_RETENTION_DAYS {
            problems.push(format!(
                "[security]: `audit_retention_days` must be >= {MIN_AUDIT_RETENTION_DAYS}"
            ));
        }
        if !(1..=MAX_TEST_SESSION_TTL_SECS).contains(&self.testing.session_ttl_secs) {
            problems.push(format!(
                "[testing]: `session_ttl_secs` must be between 1 and {MAX_TEST_SESSION_TTL_SECS}"
            ));
        }
        if self.trace.retention_days < MIN_TRACE_RETENTION_DAYS {
            problems.push(format!(
                "[trace]: `retention_days` must be >= {MIN_TRACE_RETENTION_DAYS}"
            ));
        }
        if !ORPHAN_SWEEP_SECS_RANGE.contains(&self.sandbox.orphan_sweep_secs) {
            problems.push(format!(
                "[sandbox]: `orphan_sweep_secs` must be between {} and {}",
                ORPHAN_SWEEP_SECS_RANGE.start(),
                ORPHAN_SWEEP_SECS_RANGE.end()
            ));
        }
        match crate::host_fs::HostIdentity::parse(&self.sandbox.container_user) {
            Some(id) if id.uid != 0 && id.gid != 0 => {}
            Some(_) => problems.push(
                "[sandbox]: `container_user` must not be root (uid and gid must not be 0)"
                    .to_owned(),
            ),
            None => problems.push(
                "[sandbox]: `container_user` must be a numeric \"uid:gid\", e.g. \"1000:1000\""
                    .to_owned(),
            ),
        }
        if let Some(g) = &self.google {
            let tz = g.calendar_time_zone();
            if tz.parse::<chrono_tz::Tz>().is_err() {
                problems.push(format!(
                    "[google]: `calendar_time_zone` \"{tz}\" is not a valid IANA time zone \
                     (e.g. \"Asia/Taipei\")"
                ));
            }
        }
        if let Some(g) = &self.github {
            g.validate_into(&mut problems);
        }
        if mp.model.trim().is_empty() {
            problems.push("[model_provider]: `model` must not be empty".to_owned());
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// The platform model and effort (platform-fixed-model D1).
    pub fn platform_model(&self) -> PlatformModel {
        PlatformModel {
            model: self.model_provider.model.clone(),
            effort: self.model_provider.effort,
        }
    }

    /// The price table used for metering: the platform model's entry only.
    pub fn platform_pricing(&self) -> Vec<PricingEntry> {
        let mp = &self.model_provider;
        vec![PricingEntry {
            provider: mp.kind,
            model: mp.model.clone(),
            input_per_mtok_micros: mp.price.input_per_mtok_micros,
            output_per_mtok_micros: mp.price.output_per_mtok_micros,
            cache_write_per_mtok_micros: mp.price.cache_write_per_mtok_micros,
            cache_read_per_mtok_micros: mp.price.cache_read_per_mtok_micros,
        }]
    }

    /// The price entry of a separately configured summary model
    /// (`[model_provider.compaction] model` + `price`,
    /// compaction-platform-summary D2); `None` when summaries use the run's
    /// model. Not part of [`Config::platform_pricing`], so it never makes
    /// the summary model look like a platform model.
    pub fn compaction_pricing(&self) -> Option<PricingEntry> {
        let mp = &self.model_provider;
        let cp = &mp.compaction;
        let (model, price) = (cp.model.as_ref()?, cp.price.as_ref()?);
        Some(PricingEntry {
            provider: mp.kind,
            model: model.clone(),
            input_per_mtok_micros: price.input_per_mtok_micros,
            output_per_mtok_micros: price.output_per_mtok_micros,
            cache_write_per_mtok_micros: price.cache_write_per_mtok_micros,
            cache_read_per_mtok_micros: price.cache_read_per_mtok_micros,
        })
    }

    fn resolve_relative_paths(&mut self, base: &Path) {
        if self.data_dir.is_relative() {
            self.data_dir = base.join(&self.data_dir);
        }
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("agents.db")
    }

    /// Whether the web console is enabled (`[console]` is present).
    pub fn console_enabled(&self) -> bool {
        self.console.is_some()
    }
}

/// Fails if `text` contains a top-level block that moved to the web
/// console. Only block names appear in the error, never values. Syntax
/// errors are left to the typed parse, which reports them precisely.
fn reject_console_managed_blocks(text: &str) -> Result<(), String> {
    let Ok(table) = toml::from_str::<toml::Table>(text) else {
        return Ok(());
    };
    let mut problems: Vec<String> = CONSOLE_MANAGED_BLOCKS
        .iter()
        .filter(|(key, _)| table.contains_key(*key))
        .map(|(_, message)| format!("{message}; remove this block from the configuration file"))
        .collect();
    if table.contains_key("pricing") {
        // platform-fixed-model D1: one platform model, one price.
        problems.push(
            "[[pricing]] was replaced by [model_provider.price]: set `model` (and optionally \
             `effort`) in [model_provider] and give only that model's price in \
             [model_provider.price] (see docs/configuration.md)"
                .to_owned(),
        );
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

/// Secrets read from the environment. `Debug` never prints values.
#[derive(Clone)]
pub struct Secrets {
    /// Discord OAuth client secret of the web console; required only when
    /// `[console]` is configured.
    pub discord_client_secret: Option<String>,
    /// Required only when `[google]` is configured.
    pub google_client_secret: Option<String>,
    /// Base64-encoded 32-byte key used to encrypt stored credentials.
    pub master_key: String,
    /// Key used to sign time-limited links.
    pub link_signing_key: String,
}

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Secrets")
            .field(
                "discord_client_secret",
                &self.discord_client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "google_client_secret",
                &self.google_client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("master_key", &"<redacted>")
            .field("link_signing_key", &"<redacted>")
            .finish()
    }
}

impl Secrets {
    pub const DISCORD_CLIENT_SECRET: &'static str = ConsoleSecrets::DISCORD_CLIENT_SECRET;
    pub const GOOGLE_CLIENT_SECRET: &'static str = "GOOGLE_CLIENT_SECRET";
    pub const MASTER_KEY: &'static str = "AGENTS_MASTER_KEY";
    pub const LINK_SIGNING_KEY: &'static str = "AGENTS_LINK_SIGNING_KEY";

    pub fn from_env(config: &Config) -> Result<Self, ConfigError> {
        let vars: HashMap<String, String> = std::env::vars().collect();
        Self::from_map(config, &vars)
    }

    /// Testable variant of [`Secrets::from_env`]. Empty values count as
    /// missing; errors name the variable only.
    pub fn from_map(config: &Config, vars: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let get = |k: &'static str| vars.get(k).filter(|v| !v.is_empty()).cloned();
        let req = |k: &'static str| get(k).ok_or(ConfigError::MissingEnv(k));
        Ok(Self {
            discord_client_secret: match config.console {
                Some(_) => Some(req(Self::DISCORD_CLIENT_SECRET)?),
                None => None,
            },
            google_client_secret: match config.google {
                Some(_) => Some(req(Self::GOOGLE_CLIENT_SECRET)?),
                None => None,
            },
            master_key: req(Self::MASTER_KEY)?,
            link_signing_key: req(Self::LINK_SIGNING_KEY)?,
        })
    }
}

/// Model provider credentials read from the environment. `Debug` never
/// prints values. For Bedrock with SigV4 nothing is read here: the AWS
/// credential chain is resolved by the model crate.
#[derive(Clone, PartialEq, Eq)]
pub enum ProviderSecrets {
    /// Anthropic API key (`ANTHROPIC_API_KEY`).
    AnthropicApiKey(String),
    /// Bedrock API key (`AWS_BEARER_TOKEN_BEDROCK`).
    BedrockBearerToken(String),
    /// Bedrock with SigV4; credentials come from the AWS credential chain.
    BedrockSigv4,
}

impl fmt::Debug for ProviderSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AnthropicApiKey(_) => f.write_str("AnthropicApiKey(<redacted>)"),
            Self::BedrockBearerToken(_) => f.write_str("BedrockBearerToken(<redacted>)"),
            Self::BedrockSigv4 => f.write_str("BedrockSigv4"),
        }
    }
}

impl ProviderSecrets {
    pub const ANTHROPIC_API_KEY: &'static str = "ANTHROPIC_API_KEY";
    pub const AWS_BEARER_TOKEN_BEDROCK: &'static str = "AWS_BEARER_TOKEN_BEDROCK";

    pub fn from_env(kind: ProviderKind, auth: BedrockAuth) -> Result<Self, ConfigError> {
        let vars: HashMap<String, String> = std::env::vars().collect();
        Self::from_map(kind, auth, &vars)
    }

    /// Testable variant of [`ProviderSecrets::from_env`]. Empty values count
    /// as missing.
    pub fn from_map(
        kind: ProviderKind,
        auth: BedrockAuth,
        vars: &HashMap<String, String>,
    ) -> Result<Self, ConfigError> {
        let req = |k: &'static str| {
            vars.get(k)
                .filter(|v| !v.is_empty())
                .cloned()
                .ok_or(ConfigError::MissingEnv(k))
        };
        match (kind, auth) {
            (ProviderKind::Anthropic, _) => req(Self::ANTHROPIC_API_KEY).map(Self::AnthropicApiKey),
            (ProviderKind::Bedrock, BedrockAuth::Bearer) => {
                req(Self::AWS_BEARER_TOKEN_BEDROCK).map(Self::BedrockBearerToken)
            }
            (ProviderKind::Bedrock, BedrockAuth::Sigv4) => Ok(Self::BedrockSigv4),
            // Rejected by `Config::parse`; `[model_provider]` is the Claude
            // provider.
            (ProviderKind::OpenAi, _) => Err(ConfigError::Invalid(
                "[model_provider]: `kind` must be \"anthropic\" or \"bedrock\"".to_owned(),
            )),
        }
    }
}

/// Secrets for the web console, read from the environment. `Debug` never
/// prints values. Only required when `[console]` is configured.
#[derive(Clone, PartialEq, Eq)]
pub struct ConsoleSecrets {
    /// Discord OAuth client secret.
    pub discord_client_secret: String,
}

impl fmt::Debug for ConsoleSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsoleSecrets")
            .field("discord_client_secret", &"<redacted>")
            .finish()
    }
}

impl ConsoleSecrets {
    pub const DISCORD_CLIENT_SECRET: &'static str = "DISCORD_CLIENT_SECRET";

    pub fn from_env() -> Result<Self, ConfigError> {
        let vars: HashMap<String, String> = std::env::vars().collect();
        Self::from_map(&vars)
    }

    /// Testable variant of [`ConsoleSecrets::from_env`]. Empty counts as missing.
    pub fn from_map(vars: &HashMap<String, String>) -> Result<Self, ConfigError> {
        vars.get(Self::DISCORD_CLIENT_SECRET)
            .filter(|v| !v.is_empty())
            .cloned()
            .map(|discord_client_secret| Self {
                discord_client_secret,
            })
            .ok_or(ConfigError::MissingEnv(Self::DISCORD_CLIENT_SECRET))
    }
}

/// Secrets of the platform's GitHub App (github-connector D8), read from the
/// environment. `Debug` never prints values. Only read when `[github]` is
/// configured. The private key PEM is checked for shape here and parsed by
/// the GitHub connector at startup.
#[derive(Clone, PartialEq, Eq)]
pub struct GithubSecrets {
    /// PEM of the App's private key (signs the App JWT).
    pub app_private_key_pem: String,
    /// OAuth client secret of the App (user token exchange and refresh).
    pub client_secret: String,
}

impl fmt::Debug for GithubSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubSecrets")
            .field("app_private_key_pem", &"<redacted>")
            .field("client_secret", &"<redacted>")
            .finish()
    }
}

impl GithubSecrets {
    pub const APP_PRIVATE_KEY: &'static str = "GITHUB_APP_PRIVATE_KEY";
    pub const APP_PRIVATE_KEY_FILE: &'static str = "GITHUB_APP_PRIVATE_KEY_FILE";
    pub const CLIENT_SECRET: &'static str = "GITHUB_CLIENT_SECRET";

    /// `None` when `[github]` is not configured.
    pub fn from_env(config: &Config) -> Result<Option<Self>, ConfigError> {
        let vars: HashMap<String, String> = std::env::vars().collect();
        Self::from_map(config, &vars)
    }

    /// Testable variant of [`GithubSecrets::from_env`]. Empty values count
    /// as missing. The key is taken from `GITHUB_APP_PRIVATE_KEY`, else read
    /// from the file named by `GITHUB_APP_PRIVATE_KEY_FILE`; errors name the
    /// variable or the file, never its contents.
    pub fn from_map(
        config: &Config,
        vars: &HashMap<String, String>,
    ) -> Result<Option<Self>, ConfigError> {
        if config.github.is_none() {
            return Ok(None);
        }
        let get = |k: &'static str| vars.get(k).filter(|v| !v.is_empty()).cloned();
        let pem = match (get(Self::APP_PRIVATE_KEY), get(Self::APP_PRIVATE_KEY_FILE)) {
            (Some(pem), _) => pem,
            (None, Some(path)) => std::fs::read_to_string(&path).map_err(|e| {
                ConfigError::Invalid(format!(
                    "cannot read {} file {path}: {}",
                    Self::APP_PRIVATE_KEY_FILE,
                    e.kind()
                ))
            })?,
            (None, None) => return Err(ConfigError::MissingEnv(Self::APP_PRIVATE_KEY)),
        };
        if !pem.contains("-----BEGIN") || !pem.contains("PRIVATE KEY-----") {
            return Err(ConfigError::Invalid(format!(
                "the GitHub App private key ({} or {}) is not a PEM private key",
                Self::APP_PRIVATE_KEY,
                Self::APP_PRIVATE_KEY_FILE
            )));
        }
        let client_secret =
            get(Self::CLIENT_SECRET).ok_or(ConfigError::MissingEnv(Self::CLIENT_SECRET))?;
        Ok(Some(Self {
            app_private_key_pem: pem,
            client_secret,
        }))
    }
}

/// Render a TOML error as "message (line L, column C)" without the source
/// snippet that `toml::de::Error`'s `Display` includes: a mistyped key that
/// holds a secret must not be echoed back into errors or logs.
fn toml_error_without_source(text: &str, e: &toml::de::Error) -> String {
    let message = e.message().trim_end();
    match e.span() {
        Some(span) => {
            let before = &text[..span.start.min(text.len())];
            let line = before.matches('\n').count() + 1;
            let line_start = before.rfind('\n').map_or(0, |i| i + 1);
            let column = before[line_start..].chars().count() + 1;
            // Name the key (never the value) when the error is on a
            // `key = value` line, so messages still point at the field.
            let line_text = text[line_start..].lines().next().unwrap_or("");
            let key = line_text
                .split_once('=')
                .map(|(k, _)| k.trim())
                .filter(|k| !k.is_empty() && !k.starts_with('['));
            match key {
                Some(key) => format!("`{key}`: {message} (line {line}, column {column})"),
                None => format!("{message} (line {line}, column {column})"),
            }
        }
        None => message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
data_dir = "/var/lib/agents"
public_url = "https://agents.example.com"

[runtime_image]
image = "agents-tools:0.1.0"

[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
price.input_per_mtok_micros = 4000000
price.output_per_mtok_micros = 20000000
price.cache_write_per_mtok_micros = 5000000
price.cache_read_per_mtok_micros = 200000
"#;

    /// `MINIMAL` up to (not including) its `[model_provider]` table.
    fn without_provider() -> &'static str {
        MINIMAL.split("[model_provider]").next().unwrap()
    }

    /// The model + price keys of a valid `[model_provider]` table.
    const MODEL_AND_PRICE: &str = "model = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 1\n\
        price.output_per_mtok_micros = 2\nprice.cache_write_per_mtok_micros = 3\n\
        price.cache_read_per_mtok_micros = 4\n";

    fn with_extra(extra: &str) -> Result<Config, String> {
        Config::parse(&format!("{MINIMAL}\n{extra}\n"))
    }

    #[test]
    fn ingress_defaults_when_section_absent() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.ingress.mode, IngressMode::Embedded);
        assert_eq!(cfg.ingress.listen, "127.0.0.1:8081");
        assert_eq!(cfg.ingress.poll_interval_ms, 200);
        assert_eq!(cfg.ingress.dispatch_concurrency, 8);
        assert_eq!(cfg.inbound_replay_max_age_secs(), 1800);
        assert_eq!(cfg.inbound_event_retention_days(), 7);
        assert_eq!(cfg.interaction_replay_max_age_secs(), 840);
        assert!(!cfg.uses_deprecated_line_inbound_keys());
    }

    #[test]
    fn ingress_parses_external_mode() {
        let cfg =
            with_extra("[ingress]\nmode = \"external\"\nlisten = \"127.0.0.1:9000\"").unwrap();
        assert_eq!(cfg.ingress.mode, IngressMode::External);
        assert_eq!(cfg.ingress.listen, "127.0.0.1:9000");
        assert!(with_extra("[ingress]\nmode = \"sidecar\"").is_err());
    }

    #[test]
    fn ingress_rejects_out_of_range_values() {
        for bad in [
            "listen = \"not-an-address\"",
            "replay_max_age_secs = 59",
            "event_retention_days = 0",
            "poll_interval_ms = 49",
            "poll_interval_ms = 5001",
            "dispatch_concurrency = 0",
            "dispatch_concurrency = 65",
        ] {
            let err = with_extra(&format!("[ingress]\n{bad}")).unwrap_err();
            let key = bad.split(' ').next().unwrap();
            assert!(
                err.contains("[ingress]") && err.contains(key),
                "{bad}: {err}"
            );
        }
        let ok = with_extra(
            "[ingress]\nreplay_max_age_secs = 60\nevent_retention_days = 1\n\
             poll_interval_ms = 50\ndispatch_concurrency = 64",
        );
        assert!(ok.is_ok(), "{ok:?}");
        let ok = with_extra("[ingress]\npoll_interval_ms = 5000\ndispatch_concurrency = 1");
        assert!(ok.is_ok(), "{ok:?}");
    }

    #[test]
    fn ingress_rejects_unknown_key() {
        assert!(with_extra("[ingress]\nbogus = 1").is_err());
    }

    #[test]
    fn deprecated_line_keys_feed_inbound_values() {
        let cfg =
            with_extra("[line]\nreplay_max_age_secs = 900\nevent_retention_days = 3").unwrap();
        assert_eq!(cfg.inbound_replay_max_age_secs(), 900);
        assert_eq!(cfg.inbound_event_retention_days(), 3);
        assert!(cfg.uses_deprecated_line_inbound_keys());
    }

    #[test]
    fn ingress_keys_win_over_line_keys() {
        let cfg = with_extra(
            "[line]\nreplay_max_age_secs = 900\nevent_retention_days = 3\n\
             [ingress]\nreplay_max_age_secs = 600\nevent_retention_days = 5",
        )
        .unwrap();
        assert_eq!(cfg.inbound_replay_max_age_secs(), 600);
        assert_eq!(cfg.inbound_event_retention_days(), 5);
        assert!(!cfg.uses_deprecated_line_inbound_keys());
    }

    #[test]
    fn interaction_replay_age_is_capped() {
        let big = with_extra("[ingress]\nreplay_max_age_secs = 7200").unwrap();
        assert_eq!(big.inbound_replay_max_age_secs(), 7200);
        assert_eq!(big.interaction_replay_max_age_secs(), 840);
        let small = with_extra("[ingress]\nreplay_max_age_secs = 300").unwrap();
        assert_eq!(small.interaction_replay_max_age_secs(), 300);
    }

    #[test]
    fn parses_minimal_config_with_defaults() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.limits, LimitsConfig::default());
        assert_eq!(cfg.server.listen, "127.0.0.1:8080");
        assert!(cfg.google.is_none());
        assert!(cfg.console.is_none());
        assert!(!cfg.console_enabled());
        assert_eq!(cfg.tenants, TenantsConfig::default());
        assert_eq!(
            cfg.database_path(),
            PathBuf::from("/var/lib/agents/agents.db")
        );
    }

    #[test]
    fn security_hardening_defaults() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.server, ServerConfig::default());
        assert_eq!(cfg.server.client_ip_header, None);
        assert!(!cfg.server.allow_public_listen);
        assert_eq!(cfg.server.header_read_timeout_secs, 10);
        assert_eq!(cfg.server.request_timeout_secs, 30);
        assert_eq!(cfg.server.max_body_bytes, 1024 * 1024);
        assert_eq!(cfg.rate_limits, RateLimitsConfig::default());
        assert_eq!(cfg.rate_limits.unauth_per_minute, 30);
        assert_eq!(cfg.rate_limits.unauth_burst, 10);
        assert_eq!(cfg.rate_limits.console_write_per_minute, 60);
        assert_eq!(cfg.rate_limits.console_write_burst, 20);
        assert_eq!(cfg.limits.user_messages_per_window, 20);
        assert_eq!(cfg.limits.user_message_window_secs, 600);
        assert_eq!(cfg.security.audit_retention_days, 180);
    }

    #[test]
    fn security_hardening_fields_parse() {
        let text = format!(
            "{MINIMAL}\n[server]\nlisten = \"127.0.0.1:9000\"\nclient_ip_header = \"CF-Connecting-IP\"\n\
             allow_public_listen = true\nheader_read_timeout_secs = 5\nrequest_timeout_secs = 60\n\
             max_body_bytes = 2097152\n[rate_limits]\nunauth_per_minute = 5\nmax_keys = 5000\n\
             [security]\naudit_retention_days = 30\n"
        );
        let cfg = Config::parse(&text).unwrap();
        assert_eq!(cfg.server.listen, "127.0.0.1:9000");
        assert_eq!(
            cfg.server.client_ip_header.as_deref(),
            Some("CF-Connecting-IP")
        );
        assert!(cfg.server.allow_public_listen);
        assert_eq!(
            cfg.server.header_read_timeout(),
            std::time::Duration::from_secs(5)
        );
        assert_eq!(
            cfg.server.request_timeout(),
            std::time::Duration::from_secs(60)
        );
        assert_eq!(cfg.server.max_body_bytes, 2_097_152);
        assert_eq!(cfg.rate_limits.unauth_per_minute, 5);
        assert_eq!(cfg.rate_limits.unauth_burst, 10);
        assert_eq!(cfg.rate_limits.max_keys, 5000);
        assert_eq!(cfg.security.audit_retention_days, 30);
    }

    #[test]
    fn security_hardening_unknown_fields_are_rejected() {
        for (table, key) in [
            ("server", "colour"),
            ("rate_limits", "colour"),
            ("security", "colour"),
        ] {
            let err = Config::parse(&format!("{MINIMAL}\n[{table}]\n{key} = 1\n")).unwrap_err();
            assert!(err.contains(key), "{table}: {err}");
        }
    }

    #[test]
    fn line_login_section_validation_and_secret() {
        let cfg = Config::parse(&format!(
            "{MINIMAL}\n[line_login]\nchannel_id = \"2012705641\"\n"
        ))
        .unwrap();
        assert_eq!(cfg.line_login.as_ref().unwrap().channel_id, "2012705641");
        let vars = HashMap::from([(
            LineLoginSettings::LINE_LOGIN_CHANNEL_SECRET.to_owned(),
            "s3cret".to_owned(),
        )]);
        let ll = LineLoginSettings::resolve(&cfg, &vars).unwrap();
        assert_eq!(ll.channel_id, "2012705641");
        assert_eq!(ll.channel_secret(), "s3cret");
        assert!(!format!("{ll:?}").contains("s3cret"));
        // Missing or empty secret: disabled, not an error.
        assert_eq!(LineLoginSettings::resolve(&cfg, &HashMap::new()), None);
        let empty = HashMap::from([(
            LineLoginSettings::LINE_LOGIN_CHANNEL_SECRET.to_owned(),
            String::new(),
        )]);
        assert_eq!(LineLoginSettings::resolve(&cfg, &empty), None);
        // Absent section: disabled.
        let none = Config::parse(MINIMAL).unwrap();
        assert_eq!(LineLoginSettings::resolve(&none, &vars), None);
        // The id must be digits; secrets never come from the file.
        for bad in ["channel_id = \"\"", "channel_id = \"abc\""] {
            let err = Config::parse(&format!("{MINIMAL}\n[line_login]\n{bad}\n")).unwrap_err();
            assert!(err.to_string().contains("[line_login]"), "{bad}: {err}");
        }
        assert!(
            Config::parse(&format!(
                "{MINIMAL}\n[line_login]\nchannel_id = \"1\"\nchannel_secret = \"x\"\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn line_section_defaults_validation_and_secrets() {
        assert!(Config::parse(MINIMAL).unwrap().line.is_none());
        let cfg = Config::parse(&format!("{MINIMAL}\n[line]\nenabled = true\n")).unwrap();
        let line = cfg.line.clone().unwrap();
        assert_eq!(
            line,
            LineConfig {
                enabled: true,
                max_groups: 500,
                max_groups_per_tenant: 20,
                reply_window_secs: 50,
                replay_max_age_secs: 1800,
                event_retention_days: 7,
                history_runs: 10,
            }
        );
        let over = Config::parse(&format!(
            "{MINIMAL}\n[line]\nreplay_max_age_secs = 60\nevent_retention_days = 1\nhistory_runs = 0\n"
        ))
        .unwrap()
        .line
        .unwrap();
        assert_eq!(
            (
                over.replay_max_age_secs,
                over.event_retention_days,
                over.history_runs
            ),
            (60, 1, 0)
        );
        for bad in [
            "max_groups = 0",
            "max_groups_per_tenant = 0",
            "reply_window_secs = 0",
            "reply_window_secs = 56",
            "replay_max_age_secs = 59",
            "event_retention_days = 0",
        ] {
            let err = Config::parse(&format!("{MINIMAL}\n[line]\n{bad}\n")).unwrap_err();
            assert!(err.contains(bad.split(' ').next().unwrap()), "{bad}: {err}");
        }
        let err = Config::parse(&format!("{MINIMAL}\n[line]\ntoken = \"x\"\n")).unwrap_err();
        assert!(err.contains("token"), "{err}");

        // Missing secrets disable LINE instead of failing startup.
        let mut vars = HashMap::new();
        assert!(LineSettings::resolve(&cfg, &vars).is_none());
        vars.insert(
            LineSettings::LINE_CHANNEL_SECRET.to_owned(),
            "s3cret".to_owned(),
        );
        assert!(LineSettings::resolve(&cfg, &vars).is_none());
        vars.insert(
            LineSettings::LINE_CHANNEL_ACCESS_TOKEN.to_owned(),
            "t0ken".to_owned(),
        );
        let settings = LineSettings::resolve(&cfg, &vars).unwrap();
        assert_eq!(settings.channel_secret(), "s3cret");
        assert_eq!(settings.access_token(), "t0ken");
        let debug = format!("{settings:?}");
        assert!(
            !debug.contains("s3cret") && !debug.contains("t0ken"),
            "{debug}"
        );

        // Disabled: no settings even with secrets.
        let off = Config::parse(&format!("{MINIMAL}\n[line]\nenabled = false\n")).unwrap();
        assert!(LineSettings::resolve(&off, &vars).is_none());
    }

    #[test]
    fn shared_bot_section_defaults_and_validation() {
        assert!(Config::parse(MINIMAL).unwrap().shared_bot.is_none());
        let cfg = Config::parse(&format!("{MINIMAL}\n[shared_bot]\nenabled = true\n")).unwrap();
        assert_eq!(
            cfg.shared_bot,
            Some(SharedBotConfig {
                enabled: true,
                max_guilds: 90
            })
        );
        let err = Config::parse(&format!("{MINIMAL}\n[shared_bot]\nmax_guilds = 0\n")).unwrap_err();
        assert!(err.contains("max_guilds"), "{err}");
        let err = Config::parse(&format!("{MINIMAL}\n[shared_bot]\ntoken = \"x\"\n")).unwrap_err();
        assert!(err.contains("token"), "{err}");
    }

    #[test]
    fn shared_bot_without_token_is_disabled_not_fatal() {
        let cfg = Config::parse(&format!(
            "{MINIMAL}\n[shared_bot]\nenabled = true\nmax_guilds = 5\n"
        ))
        .unwrap();
        let mut vars = HashMap::new();
        assert!(SharedBotSettings::resolve(&cfg, &vars).is_none());
        vars.insert("DISCORD_BOT_TOKEN".to_owned(), String::new());
        assert!(SharedBotSettings::resolve(&cfg, &vars).is_none());
        vars.insert("DISCORD_BOT_TOKEN".to_owned(), "tok-secret".to_owned());
        let s = SharedBotSettings::resolve(&cfg, &vars).unwrap();
        assert_eq!(s.max_guilds, 5);
        assert_eq!(s.token(), "tok-secret");
        assert!(!format!("{s:?}").contains("tok-secret"));
        // Disabled or absent: never resolved, even with a token.
        let off = Config::parse(&format!("{MINIMAL}\n[shared_bot]\nenabled = false\n")).unwrap();
        assert!(SharedBotSettings::resolve(&off, &vars).is_none());
        let absent = Config::parse(MINIMAL).unwrap();
        assert!(SharedBotSettings::resolve(&absent, &vars).is_none());
    }

    #[test]
    fn security_hardening_invalid_values_are_rejected() {
        for (extra, needle) in [
            (
                "[server]\nheader_read_timeout_secs = 0",
                "header_read_timeout_secs",
            ),
            ("[server]\nrequest_timeout_secs = 0", "request_timeout_secs"),
            ("[server]\nmax_body_bytes = 1024", "max_body_bytes"),
            (
                "[server]\nclient_ip_header = \"Bad Header\"",
                "client_ip_header",
            ),
            ("[server]\nclient_ip_header = \"\"", "client_ip_header"),
            ("[rate_limits]\nunauth_per_minute = 0", "unauth_per_minute"),
            (
                "[rate_limits]\nconsole_write_burst = 0",
                "console_write_burst",
            ),
            ("[rate_limits]\nmax_keys = 10", "max_keys"),
            (
                "[limits]\nuser_message_window_secs = 0",
                "user_message_window_secs",
            ),
            (
                "[security]\naudit_retention_days = 6",
                "audit_retention_days",
            ),
        ] {
            let err = Config::parse(&format!("{MINIMAL}\n{extra}\n")).unwrap_err();
            assert!(err.contains(needle), "{extra}: {err}");
        }
        // 0 disables the per-user limit; any window is then fine.
        let cfg = Config::parse(&format!(
            "{MINIMAL}\n[limits]\nuser_messages_per_window = 0\nuser_message_window_secs = 0\n"
        ))
        .unwrap();
        assert_eq!(cfg.limits.user_messages_per_window, 0);
    }

    #[test]
    fn trace_defaults() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.trace, TraceConfig::default());
        assert!(cfg.trace.enabled);
        assert_eq!(cfg.trace.retention_days, 90);
        assert_eq!(
            cfg.trace.retention(),
            std::time::Duration::from_secs(90 * 86_400)
        );
    }

    #[test]
    fn trace_fields_parse() {
        let cfg = Config::parse(&format!(
            "{MINIMAL}\n[trace]\nenabled = false\nretention_days = 1\n"
        ))
        .unwrap();
        assert!(!cfg.trace.enabled);
        assert_eq!(cfg.trace.retention_days, 1);
    }

    #[test]
    fn testing_defaults_off_and_parses() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.testing, TestingConfig::default());
        assert!(!cfg.testing.cli_sessions);
        assert_eq!(cfg.testing.session_ttl_secs, 3_600);
        let cfg = Config::parse(&format!(
            "{MINIMAL}\n[testing]\ncli_sessions = true\nsession_ttl_secs = 600\n"
        ))
        .unwrap();
        assert!(cfg.testing.cli_sessions);
        assert_eq!(
            cfg.testing.session_ttl(),
            std::time::Duration::from_secs(600)
        );
        for bad in ["0", "86401"] {
            assert!(
                Config::parse(&format!("{MINIMAL}\n[testing]\nsession_ttl_secs = {bad}\n"))
                    .is_err(),
                "{bad}"
            );
        }
        assert!(Config::parse(&format!("{MINIMAL}\n[testing]\nunknown = 1\n")).is_err());
    }

    #[test]
    fn trace_invalid_values_are_rejected() {
        let err = Config::parse(&format!("{MINIMAL}\n[trace]\nretention_days = 0\n")).unwrap_err();
        assert!(
            err.contains("[trace]") && err.contains("retention_days"),
            "{err}"
        );
        let err = Config::parse(&format!("{MINIMAL}\n[trace]\nkeep = true\n")).unwrap_err();
        assert!(err.contains("keep"), "{err}");
    }

    #[test]
    fn missing_model_provider_is_rejected() {
        let text = without_provider().to_owned();
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("model_provider"), "{err}");
    }

    #[test]
    fn missing_section_error_names_the_section() {
        let text = MINIMAL.replace("[runtime_image]\nimage = \"agents-tools:0.1.0\"\n", "");
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("runtime_image"), "{err}");
    }

    #[test]
    fn unknown_field_is_rejected() {
        let text = MINIMAL.replace(
            "image = \"agents-tools:0.1.0\"",
            "image = \"agents-tools:0.1.0\"\ncolour = \"red\"",
        );
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("colour"), "{err}");
    }

    const OLD_AGENT: &str = "\n[[agent]]\nid = \"ops\"\nname = \"Ops\"\n\
                             instructions = \"SECRET-INSTRUCTIONS-9\"\n";
    const OLD_DISCORD: &str = "\n[discord]\nallowed_guilds = [\"SECRET-GUILD-8\"]\nadmin_user_ids = [\"SECRET-USER-7\"]\n";

    #[test]
    fn old_agent_block_points_to_the_console() {
        let err = Config::parse(&format!("{MINIMAL}{OLD_AGENT}")).unwrap_err();
        assert!(
            err.contains("[[agent]]") && err.contains("web console"),
            "{err}"
        );
        assert!(!err.contains("SECRET") && !err.contains("ops"), "{err}");
        assert!(!err.contains("[discord]"), "{err}");
    }

    #[test]
    fn old_discord_block_points_to_the_console() {
        let err = Config::parse(&format!("{MINIMAL}{OLD_DISCORD}")).unwrap_err();
        assert!(
            err.contains("[discord]") && err.contains("web console"),
            "{err}"
        );
        assert!(!err.contains("SECRET"), "{err}");
        // An empty table counts too.
        let err = Config::parse(&format!("{MINIMAL}\n[discord]\n")).unwrap_err();
        assert!(err.contains("[discord]"), "{err}");
    }

    #[test]
    fn both_old_blocks_are_reported_at_once() {
        let err = Config::parse(&format!("{MINIMAL}{OLD_DISCORD}{OLD_AGENT}")).unwrap_err();
        assert!(
            err.contains("[[agent]]") && err.contains("[discord]"),
            "{err}"
        );
        assert!(!err.contains("SECRET"), "{err}");
    }

    #[test]
    fn old_block_with_syntax_error_reports_the_syntax_error_without_values() {
        let text = format!("{MINIMAL}\n[discord]\nallowed_guilds = [\"SECRET-1\"\n");
        let err = Config::parse(&text).unwrap_err();
        assert!(!err.contains("SECRET"), "{err}");
    }

    #[test]
    fn load_resolves_relative_paths_and_reports_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.toml");
        std::fs::write(&path, MINIMAL.replace("/var/lib/agents", "data")).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.data_dir, dir.path().join("data"));

        let missing = dir.path().join("nope.toml");
        let err = Config::load(&missing).unwrap_err();
        assert!(err.to_string().contains("nope.toml"), "{err}");

        std::fs::write(&path, format!("{MINIMAL}{OLD_AGENT}")).unwrap();
        let err = Config::load(&path).unwrap_err().to_string();
        assert!(
            err.contains("[[agent]]") && err.contains("agents.toml"),
            "{err}"
        );
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../../agents.example.toml");
        let cfg = Config::parse(text).expect("agents.example.toml must parse");
        assert_eq!(cfg.model_provider.kind, ProviderKind::Anthropic);
        assert!(!cfg.platform_pricing().is_empty());
        let console = cfg.console.expect("the example enables the console");
        assert!(!console.client_id.is_empty());
        assert_eq!(cfg.tenants, TenantsConfig::default());
        assert_eq!(cfg.sandbox, SandboxSettings::default());
        assert!(
            text.contains("runtime = \"runc\""),
            "example explains runc for macOS"
        );
        assert!(!text.contains("[[agent]]\n") && !text.contains("\n[discord]"));
    }

    #[test]
    fn example_config_with_optional_blocks_uncommented_parses() {
        let text = include_str!("../../../agents.example.toml")
            .lines()
            .map(|l| {
                let t = l.trim_start_matches("# ");
                if t.starts_with("support_url")
                    || t.starts_with("[tenants]")
                    || t.starts_with("default_monthly_quota_usd")
                    || t.starts_with("default_max_concurrent_runs")
                    || t.starts_with("max_resources")
                    || t.starts_with("runtime")
                    || t.starts_with("orphan_sweep_secs")
                {
                    t
                } else {
                    l
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let cfg = Config::parse(&text).unwrap();
        assert!(cfg.console.unwrap().support_url.is_some());
        assert_eq!(cfg.tenants, TenantsConfig::default());
        assert_eq!(cfg.sandbox, SandboxSettings::default());
    }

    // ------------------------------------------------ provider and pricing

    fn with_provider(provider: &str) -> String {
        format!("{}{provider}", without_provider())
    }

    #[test]
    fn new_fields_default_values() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.model_provider.kind, ProviderKind::Anthropic);
        assert_eq!(cfg.model_provider.auth, BedrockAuth::Sigv4);
        assert_eq!(cfg.model_provider.model, "claude-opus-5-5");
        assert_eq!(cfg.model_provider.effort, Effort::default());
        assert_eq!(cfg.limits.max_model_calls, 50);
        assert_eq!(cfg.limits.tool_result_max_bytes, 102_400);
    }

    #[test]
    fn model_provider_bedrock_region_and_auth() {
        let mp = |body: &str| format!("[model_provider]\n{body}{MODEL_AND_PRICE}");
        let cfg = Config::parse(&with_provider(&mp(
            "kind = \"bedrock\"\nregion = \"eu-west-1\"\nauth = \"bearer\"\n",
        )))
        .unwrap();
        assert_eq!(cfg.model_provider.kind, ProviderKind::Bedrock);
        assert_eq!(cfg.model_provider.region.as_deref(), Some("eu-west-1"));
        assert_eq!(cfg.model_provider.auth, BedrockAuth::Bearer);

        for (bad, needle) in [
            ("kind = \"bedrock\"\n", "region"),
            ("kind = \"bedrock\"\nregion = \" \"\n", "region"),
            ("kind = \"anthropic\"\nregion = \"us-east-1\"\n", "region"),
            ("kind = \"openai\"\n", "kind"),
            ("region = \"us-east-1\"\n", "kind"),
            (
                "kind = \"bedrock\"\nregion = \"r\"\nauth = \"oauth\"\n",
                "auth",
            ),
            ("kind = \"anthropic\"\napi_key = \"x\"\n", "api_key"),
        ] {
            let err = Config::parse(&with_provider(&mp(bad))).unwrap_err();
            assert!(err.contains(needle), "{bad}: {err}");
        }
    }

    #[test]
    fn platform_model_effort_and_price_come_from_model_provider() {
        let cfg = Config::parse(MINIMAL).unwrap();
        let pm = cfg.platform_model();
        assert_eq!(pm.model, "claude-opus-5-5");
        assert_eq!(pm.effort, Effort::default());
        let pricing = cfg.platform_pricing();
        assert_eq!(pricing.len(), 1);
        assert_eq!(
            pricing[0],
            PricingEntry {
                provider: ProviderKind::Anthropic,
                model: "claude-opus-5-5".into(),
                input_per_mtok_micros: 4_000_000,
                output_per_mtok_micros: 20_000_000,
                cache_write_per_mtok_micros: 5_000_000,
                cache_read_per_mtok_micros: 200_000,
            }
        );
        let with_effort = MINIMAL.replace(
            "model = \"claude-opus-5-5\"\n",
            "model = \"claude-opus-5-5\"\neffort = \"high\"\n",
        );
        assert_eq!(
            Config::parse(&with_effort).unwrap().platform_model().effort,
            Effort::High
        );
    }

    #[test]
    fn model_and_price_are_required_and_pricing_array_is_rejected() {
        let no_model = MINIMAL.replace("model = \"claude-opus-5-5\"\n", "");
        assert!(Config::parse(&no_model).is_err());
        let no_price = without_provider().to_owned()
            + "[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\n";
        assert!(Config::parse(&no_price).is_err());
        let blank = MINIMAL.replace("model = \"claude-opus-5-5\"", "model = \" \"");
        assert!(Config::parse(&blank).unwrap_err().contains("model"));
        let neg = MINIMAL.replace("= 4000000", "= -1");
        assert!(Config::parse(&neg).is_err());

        let legacy = format!(
            "{MINIMAL}\n[[pricing]]\nprovider = \"anthropic\"\nmodel = \"m1\"\n\
             input_per_mtok_micros = 1\noutput_per_mtok_micros = 2\n\
             cache_write_per_mtok_micros = 3\ncache_read_per_mtok_micros = 4\n"
        );
        let err = Config::parse(&legacy).unwrap_err();
        assert!(err.contains("model_provider.price"), "{err}");
    }

    #[test]
    fn limits_new_fields_parse() {
        let t = format!("{MINIMAL}\n[limits]\nmax_model_calls = 5\ntool_result_max_bytes = 10\n");
        let cfg = Config::parse(&t).unwrap();
        assert_eq!(cfg.limits.max_model_calls, 5);
        assert_eq!(cfg.limits.tool_result_max_bytes, 10);
        assert_eq!(cfg.limits.max_concurrent_runs, 2);
    }

    #[test]
    fn image_limits_default_and_parse() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.limits.images_per_message, 5);
        assert_eq!(cfg.limits.image_history_max, 10);
        let d = LimitsConfig::default();
        assert_eq!((d.images_per_message, d.image_history_max), (5, 10));

        let t = format!("{MINIMAL}\n[limits]\nimages_per_message = 2\nimage_history_max = 3\n");
        let cfg = Config::parse(&t).unwrap();
        assert_eq!(cfg.limits.images_per_message, 2);
        assert_eq!(cfg.limits.image_history_max, 3);
        assert_eq!(cfg.limits.max_model_calls, 50);

        // 0 = send / expand no images.
        let t = format!("{MINIMAL}\n[limits]\nimages_per_message = 0\nimage_history_max = 0\n");
        let cfg = Config::parse(&t).unwrap();
        assert_eq!(cfg.limits.images_per_message, 0);
        assert_eq!(cfg.limits.image_history_max, 0);
        assert!(Config::parse(&format!("{MINIMAL}\n[limits]\nimages_per_message = -1\n")).is_err());
        assert_eq!(cfg.limits.console_message_max_chars, 8_000);
        let t = format!("{MINIMAL}\n[limits]\nconsole_message_max_chars = 100\n");
        assert_eq!(
            Config::parse(&t).unwrap().limits.console_message_max_chars,
            100
        );
    }

    const API_KEY: &str = "sk-ant-SECRET-API-5";
    const BEARER: &str = "SECRET-BEARER-6";

    #[test]
    fn provider_secrets_required_per_provider() {
        // spec model-provider「缺少 provider 憑證」
        use BedrockAuth::*;
        use ProviderKind::*;
        let all = env(&[
            ("ANTHROPIC_API_KEY", API_KEY),
            ("AWS_BEARER_TOKEN_BEDROCK", BEARER),
        ]);
        let none = HashMap::new();
        let empty = env(&[("ANTHROPIC_API_KEY", ""), ("AWS_BEARER_TOKEN_BEDROCK", "")]);

        assert_eq!(
            ProviderSecrets::from_map(Anthropic, Sigv4, &all).unwrap(),
            ProviderSecrets::AnthropicApiKey(API_KEY.into())
        );
        assert_eq!(
            ProviderSecrets::from_map(Bedrock, Bearer, &all).unwrap(),
            ProviderSecrets::BedrockBearerToken(BEARER.into())
        );
        assert_eq!(
            ProviderSecrets::from_map(Bedrock, Sigv4, &none).unwrap(),
            ProviderSecrets::BedrockSigv4
        );
        for vars in [&none, &empty] {
            let e = ProviderSecrets::from_map(Anthropic, Sigv4, vars).unwrap_err();
            assert!(e.to_string().contains("ANTHROPIC_API_KEY"), "{e}");
            let e = ProviderSecrets::from_map(Bedrock, Bearer, vars).unwrap_err();
            assert!(e.to_string().contains("AWS_BEARER_TOKEN_BEDROCK"), "{e}");
        }
    }

    #[test]
    fn provider_secrets_debug_is_redacted() {
        let all = env(&[
            ("ANTHROPIC_API_KEY", API_KEY),
            ("AWS_BEARER_TOKEN_BEDROCK", BEARER),
        ]);
        for (kind, auth) in [
            (ProviderKind::Anthropic, BedrockAuth::Sigv4),
            (ProviderKind::Bedrock, BedrockAuth::Bearer),
            (ProviderKind::Bedrock, BedrockAuth::Sigv4),
        ] {
            let s = ProviderSecrets::from_map(kind, auth, &all).unwrap();
            let dbg = format!("{s:?}");
            assert!(!dbg.contains("SECRET"), "{dbg}");
        }
    }

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    const ALL: &[(&str, &str)] = &[
        ("AGENTS_MASTER_KEY", "SECRET-MASTER-2"),
        ("AGENTS_LINK_SIGNING_KEY", "SECRET-LINK-3"),
        ("GOOGLE_CLIENT_SECRET", "SECRET-GOOGLE-4"),
        ("DISCORD_CLIENT_SECRET", "SECRET-CONSOLE-1"),
    ];

    #[test]
    fn secrets_missing_var_is_named() {
        let cfg = Config::parse(MINIMAL).unwrap();
        for (i, (name, _)) in ALL[..2].iter().enumerate() {
            let vars: Vec<_> = ALL
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, kv)| *kv)
                .collect();
            let err = Secrets::from_map(&cfg, &env(&vars))
                .unwrap_err()
                .to_string();
            assert!(err.contains(name), "{err}");
            assert!(!err.contains("SECRET"), "{err}");
        }
    }

    #[test]
    fn discord_bot_token_is_no_longer_read() {
        let cfg = Config::parse(MINIMAL).unwrap();
        let s = Secrets::from_map(&cfg, &env(&ALL[..2])).unwrap();
        assert!(s.discord_client_secret.is_none());
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("bot_token"), "{dbg}");
    }

    #[test]
    fn console_secret_required_only_with_console_section() {
        let cfg = Config::parse(&format!("{MINIMAL}\n[console]\nclient_id = \"1\"\n")).unwrap();
        let err = Secrets::from_map(&cfg, &env(&ALL[..2]))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "missing required environment variable DISCORD_CLIENT_SECRET"
        );
        let empty = env(&[ALL[0], ALL[1], ("DISCORD_CLIENT_SECRET", "")]);
        assert!(Secrets::from_map(&cfg, &empty).is_err());
        let s = Secrets::from_map(&cfg, &env(ALL)).unwrap();
        assert_eq!(s.discord_client_secret.as_deref(), Some("SECRET-CONSOLE-1"));
        assert!(!format!("{s:?}").contains("SECRET-CONSOLE-1"));
    }

    fn google_block(extra: &str) -> String {
        format!(
            "{MINIMAL}\n[google]\nclient_id = \"c\"\napi_key = \"k\"\nproject_number = \"1\"\n{extra}"
        )
    }

    #[test]
    fn google_calendar_defaults_and_old_file_loads() {
        let cfg = Config::parse(&google_block("")).unwrap();
        let g = cfg.google.unwrap();
        assert!(!g.calendar);
        assert_eq!(g.calendar_time_zone, None);
        assert_eq!(g.calendar_time_zone(), "UTC");
    }

    #[test]
    fn google_calendar_valid_zone() {
        let cfg = Config::parse(&google_block(
            "calendar = true\ncalendar_time_zone = \"Asia/Taipei\"\n",
        ))
        .unwrap();
        let g = cfg.google.unwrap();
        assert!(g.calendar);
        assert_eq!(g.calendar_time_zone(), "Asia/Taipei");
    }

    #[test]
    fn google_calendar_invalid_zone_rejected() {
        let err = Config::parse(&google_block("calendar_time_zone = \"Mars/Base\"\n")).unwrap_err();
        assert!(err.contains("calendar_time_zone"), "{err}");
        assert!(err.contains("Mars/Base"), "{err}");
    }

    #[test]
    fn google_secret_required_only_with_google_section() {
        let cfg = Config::parse(MINIMAL).unwrap();
        let s = Secrets::from_map(&cfg, &env(&ALL[..3])).unwrap();
        assert!(s.google_client_secret.is_none());

        let with_google = format!(
            "{MINIMAL}\n[google]\nclient_id = \"c\"\napi_key = \"k\"\nproject_number = \"1\"\n"
        );
        let cfg = Config::parse(&with_google).unwrap();
        let err = Secrets::from_map(&cfg, &env(&ALL[..2])).unwrap_err();
        assert!(err.to_string().contains("GOOGLE_CLIENT_SECRET"), "{err}");
        assert!(Secrets::from_map(&cfg, &env(ALL)).is_ok());
    }

    fn github_block(body: &str) -> String {
        format!("{MINIMAL}\n[github]\n{body}")
    }

    const GITHUB_OK: &str =
        "app_id = 6357693\nclient_id = \"Iv23liEXAMPLE\"\nslug = \"agents-hosting\"\n";
    const FAKE_PEM: &str =
        "-----BEGIN RSA PRIVATE KEY-----\nSECRET-PEM-BODY\n-----END RSA PRIVATE KEY-----\n";

    #[test]
    fn github_absent_by_default_and_needs_no_secrets() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert!(cfg.github.is_none());
        assert_eq!(GithubSecrets::from_map(&cfg, &env(&[])).unwrap(), None);
    }

    #[test]
    fn github_full_section_parses() {
        let cfg = Config::parse(&github_block(GITHUB_OK)).unwrap();
        let g = cfg.github.unwrap();
        assert_eq!(g.app_id, 6357693);
        assert_eq!(g.client_id, "Iv23liEXAMPLE");
        assert_eq!(g.slug, "agents-hosting");
    }

    #[test]
    fn github_invalid_fields_rejected() {
        assert!(Config::parse(&github_block("app_id = 1\nclient_id = \"c\"\n")).is_err());
        let err = Config::parse(&github_block(
            "app_id = 0\nclient_id = \" \"\nslug = \"Bad Slug\"\n",
        ))
        .unwrap_err();
        assert!(err.contains("app_id"), "{err}");
        assert!(err.contains("client_id"), "{err}");
        assert!(err.contains("slug"), "{err}");
        assert!(
            Config::parse(&github_block(&format!(
                "{GITHUB_OK}webhook_secret = \"x\"\n"
            )))
            .is_err()
        );
    }

    #[test]
    fn github_secrets_from_env_or_file() {
        let cfg = Config::parse(&github_block(GITHUB_OK)).unwrap();
        let s = GithubSecrets::from_map(
            &cfg,
            &env(&[
                ("GITHUB_APP_PRIVATE_KEY", FAKE_PEM),
                ("GITHUB_CLIENT_SECRET", "SECRET-GH-CS"),
            ]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(s.app_private_key_pem, FAKE_PEM);
        assert_eq!(s.client_secret, "SECRET-GH-CS");
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("SECRET"), "{dbg}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.pem");
        std::fs::write(&path, FAKE_PEM).unwrap();
        let s = GithubSecrets::from_map(
            &cfg,
            &env(&[
                ("GITHUB_APP_PRIVATE_KEY_FILE", path.to_str().unwrap()),
                ("GITHUB_CLIENT_SECRET", "SECRET-GH-CS"),
            ]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(s.app_private_key_pem, FAKE_PEM);
    }

    #[test]
    fn github_missing_or_bad_secrets_fail_without_echoing_them() {
        let cfg = Config::parse(&github_block(GITHUB_OK)).unwrap();
        let err = GithubSecrets::from_map(&cfg, &env(&[("GITHUB_CLIENT_SECRET", "SECRET-GH-CS")]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("GITHUB_APP_PRIVATE_KEY"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");

        let err = GithubSecrets::from_map(&cfg, &env(&[("GITHUB_APP_PRIVATE_KEY", FAKE_PEM)]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("GITHUB_CLIENT_SECRET"), "{err}");
        assert!(!err.contains("SECRET-PEM"), "{err}");

        let err = GithubSecrets::from_map(
            &cfg,
            &env(&[
                ("GITHUB_APP_PRIVATE_KEY", "SECRET-NOT-A-PEM"),
                ("GITHUB_CLIENT_SECRET", "SECRET-GH-CS"),
            ]),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not a PEM private key"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");

        let err = GithubSecrets::from_map(
            &cfg,
            &env(&[
                (
                    "GITHUB_APP_PRIVATE_KEY_FILE",
                    "/nonexistent/SECRET-path.pem",
                ),
                ("GITHUB_CLIENT_SECRET", "SECRET-GH-CS"),
            ]),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("GITHUB_APP_PRIVATE_KEY_FILE"), "{err}");
        assert!(!err.contains("SECRET-GH"), "{err}");
    }

    #[test]
    fn secrets_debug_is_redacted() {
        let cfg = Config::parse(MINIMAL).unwrap();
        let s = Secrets::from_map(&cfg, &env(ALL)).unwrap();
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("SECRET-"), "{dbg}");
    }

    // ------------------------------------------------ multi-tenancy platform config

    #[test]
    fn tenants_and_console_defaults() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert!(cfg.console.is_none());
        assert_eq!(cfg.tenants, TenantsConfig::default());
        assert_eq!(cfg.tenants.default_monthly_quota_micros(), 50_000_000);
        assert_eq!(cfg.tenants.default_max_concurrent_runs, 2);
        assert_eq!(cfg.tenants.max_resources, ResourceLimits::default());
    }

    #[test]
    fn tenants_and_console_parse() {
        let text = format!(
            "{MINIMAL}\n[console]\nclient_id = \"123\"\n\n[tenants]\n\
             default_monthly_quota_usd = 12.5\ndefault_max_concurrent_runs = 4\n\
             max_resources = {{ cpus = 2.0, memory_mb = 8192, pids = 1024 }}\n"
        );
        let cfg = Config::parse(&text).unwrap();
        let console = cfg.console.unwrap();
        assert_eq!(console.client_id, "123");
        assert_eq!(console.support_url, None);
        assert_eq!(cfg.tenants.default_monthly_quota_micros(), 12_500_000);
        assert_eq!(cfg.tenants.default_max_concurrent_runs, 4);
        assert_eq!(cfg.tenants.max_resources.memory_mb, 8192);
    }

    #[test]
    fn console_support_url() {
        let ok = format!(
            "{MINIMAL}\n[console]\nclient_id = \"1\"\nsupport_url = \"mailto:ops@example.com\"\n"
        );
        let cfg = Config::parse(&ok).unwrap();
        assert_eq!(
            cfg.console.unwrap().support_url.as_deref(),
            Some("mailto:ops@example.com")
        );
        let bad = format!(
            "{MINIMAL}\n[console]\nclient_id = \"1\"\nsupport_url = \"javascript:alert(1)\"\n"
        );
        let err = Config::parse(&bad).unwrap_err().to_string();
        assert!(err.contains("support_url"), "{err}");
    }

    #[test]
    fn integer_quota_is_accepted() {
        let text = format!("{MINIMAL}\n[tenants]\ndefault_monthly_quota_usd = 50\n");
        let cfg = Config::parse(&text).unwrap();
        assert_eq!(cfg.tenants.default_monthly_quota_micros(), 50_000_000);
    }

    #[test]
    fn quota_conversion_rounds_exactly() {
        assert_eq!(usd_to_micros(50.0), Ok(50_000_000));
        assert_eq!(usd_to_micros(0.000001), Ok(1));
        assert_eq!(usd_to_micros(0.0), Ok(0));
        assert_eq!(usd_to_micros(0.1 + 0.2), Ok(300_000));
        assert_eq!(usd_to_micros(0.0000004), Ok(0));
        assert_eq!(usd_to_micros(0.0000006), Ok(1));
        assert!(usd_to_micros(-0.01).is_err());
        assert!(usd_to_micros(f64::NAN).is_err());
        assert!(usd_to_micros(f64::INFINITY).is_err());
        assert!(usd_to_micros(1e30).is_err());
    }

    #[test]
    fn negative_quota_and_zero_concurrency_rejected() {
        let text = format!("{MINIMAL}\n[tenants]\ndefault_monthly_quota_usd = -1\n");
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("default_monthly_quota_usd"), "{err}");
        let text = format!("{MINIMAL}\n[tenants]\ndefault_max_concurrent_runs = 0\n");
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("default_max_concurrent_runs"), "{err}");
    }

    #[test]
    fn default_resources_must_not_exceed_max_resources() {
        let text = format!(
            "{MINIMAL}\n[tenants]\nmax_resources = {{ cpus = 0.5, memory_mb = 1024, pids = 100 }}\n"
        );
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("`cpus`"), "{err}");
        assert!(err.contains("`memory_mb`"), "{err}");
        assert!(err.contains("`pids`"), "{err}");
        let ok = format!(
            "{MINIMAL}\n[tenants]\nmax_resources = {{ cpus = 1.0, memory_mb = 2048, pids = 512 }}\n"
        );
        assert!(Config::parse(&ok).is_ok());
    }

    #[test]
    fn orphan_sweep_interval_default_and_range() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.sandbox.orphan_sweep_secs, 300);
        assert_eq!(
            cfg.sandbox.orphan_sweep_interval(),
            std::time::Duration::from_secs(300)
        );
        for ok in [60, 600] {
            let text = format!("{MINIMAL}\n[sandbox]\norphan_sweep_secs = {ok}\n");
            assert_eq!(Config::parse(&text).unwrap().sandbox.orphan_sweep_secs, ok);
        }
        for bad in [0, 59, 601] {
            let text = format!("{MINIMAL}\n[sandbox]\norphan_sweep_secs = {bad}\n");
            let err = Config::parse(&text).unwrap_err();
            assert!(err.contains("[sandbox]: `orphan_sweep_secs`"), "{err}");
            assert!(err.contains("60") && err.contains("600"), "{err}");
        }
    }

    #[test]
    fn empty_console_client_id_rejected() {
        let text = format!("{MINIMAL}\n[console]\nclient_id = \"  \"\n");
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("client_id"), "{err}");
    }

    #[test]
    fn console_secret_missing_names_variable_only() {
        let err = ConsoleSecrets::from_map(&env(&[])).unwrap_err();
        assert!(err.to_string().contains("DISCORD_CLIENT_SECRET"), "{err}");
        let err = ConsoleSecrets::from_map(&env(&[("DISCORD_CLIENT_SECRET", "")])).unwrap_err();
        assert!(err.to_string().contains("DISCORD_CLIENT_SECRET"), "{err}");
        let s = ConsoleSecrets::from_map(&env(&[("DISCORD_CLIENT_SECRET", "SECRET-X")])).unwrap();
        assert_eq!(s.discord_client_secret, "SECRET-X");
        assert!(!format!("{s:?}").contains("SECRET-X"));
    }

    // ------------------------------------------------------------ sandbox

    #[test]
    fn sandbox_defaults_to_runsc_and_five_minute_sweep() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.sandbox, SandboxSettings::default());
        assert_eq!(cfg.sandbox.runtime, ContainerRuntime::Runsc);
        assert_eq!(cfg.sandbox.orphan_sweep_secs, 300);
        // An empty table uses the defaults too.
        let cfg = Config::parse(&format!("{MINIMAL}\n[sandbox]\n")).unwrap();
        assert_eq!(cfg.sandbox, SandboxSettings::default());
    }

    #[test]
    fn sandbox_runtime_values() {
        for (value, expected) in [
            ("runsc", ContainerRuntime::Runsc),
            ("runc", ContainerRuntime::Runc),
        ] {
            let cfg =
                Config::parse(&format!("{MINIMAL}\n[sandbox]\nruntime = \"{value}\"\n")).unwrap();
            assert_eq!(cfg.sandbox.runtime, expected);
            assert_eq!(cfg.sandbox.runtime.as_str(), value);
            assert_eq!(cfg.sandbox.runtime.to_string(), value);
        }
        assert!(ContainerRuntime::Runsc.is_isolated());
        assert!(!ContainerRuntime::Runc.is_isolated());
    }

    #[test]
    fn unknown_sandbox_runtime_names_the_key_without_other_values() {
        // A secret elsewhere in the file must never show up in the error.
        let text = format!(
            "{MINIMAL}\n[console]\nclient_id = \"SECRET-CLIENT-5\"\n\
             \n[sandbox]\nruntime = \"kata\"\n"
        );
        let err = Config::parse(&text).unwrap_err();
        assert!(err.contains("runtime"), "{err}");
        assert!(err.contains("runsc") && err.contains("runc"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");
        // Wrong type.
        let err = Config::parse(&format!("{MINIMAL}\n[sandbox]\nruntime = 1\n")).unwrap_err();
        assert!(err.contains("runtime"), "{err}");
        // Case matters: only the registered names are accepted.
        assert!(Config::parse(&format!("{MINIMAL}\n[sandbox]\nruntime = \"RUNSC\"\n")).is_err());
    }

    #[test]
    fn unknown_sandbox_field_is_rejected() {
        let err = Config::parse(&format!("{MINIMAL}\n[sandbox]\nruntme = \"runc\"\n")).unwrap_err();
        assert!(err.contains("runtme"), "{err}");
    }

    #[test]
    fn orphan_sweep_secs_range() {
        for ok in [60, 300, 600] {
            let cfg = Config::parse(&format!("{MINIMAL}\n[sandbox]\norphan_sweep_secs = {ok}\n"))
                .unwrap();
            assert_eq!(cfg.sandbox.orphan_sweep_secs, ok);
            assert_eq!(cfg.sandbox.runtime, ContainerRuntime::Runsc);
        }
        for bad in [0, 59, 601, 3600] {
            let err = Config::parse(&format!(
                "{MINIMAL}\n[sandbox]\norphan_sweep_secs = {bad}\n"
            ))
            .unwrap_err();
            assert!(
                err.contains("[sandbox]") && err.contains("orphan_sweep_secs"),
                "{err}"
            );
            assert!(err.contains("60") && err.contains("600"), "{err}");
        }
        let err =
            Config::parse(&format!("{MINIMAL}\n[sandbox]\norphan_sweep_secs = -1\n")).unwrap_err();
        assert!(err.contains("orphan_sweep_secs"), "{err}");
    }

    #[test]
    fn container_user_default_valid_and_invalid() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.sandbox.container_user, "1000:1000");
        let cfg = Config::parse(&format!(
            "{MINIMAL}\n[sandbox]\ncontainer_user = \"2001:2002\"\n"
        ))
        .unwrap();
        assert_eq!(cfg.sandbox.container_user, "2001:2002");
        for root in ["0:0", "0:1000", "1000:0"] {
            let err = Config::parse(&format!(
                "{MINIMAL}\n[sandbox]\ncontainer_user = \"{root}\"\n"
            ))
            .unwrap_err();
            assert!(
                err.contains("container_user") && err.contains("root"),
                "{root}: {err}"
            );
        }
        for bad in ["agent", "1000", "", "1000:x", "-1:5"] {
            let err = Config::parse(&format!(
                "{MINIMAL}\n[sandbox]\ncontainer_user = \"{bad}\"\n"
            ))
            .unwrap_err();
            assert!(
                err.contains("container_user") && err.contains("numeric"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn sandbox_dns_servers() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert!(cfg.sandbox.dns.is_empty());
        let cfg = Config::parse(&format!(
            "{MINIMAL}\n[sandbox]\ndns = [\"1.1.1.1\", \"2606:4700:4700::1111\"]\n"
        ))
        .unwrap();
        assert_eq!(
            cfg.sandbox.dns,
            vec![
                "1.1.1.1".parse::<std::net::IpAddr>().unwrap(),
                "2606:4700:4700::1111".parse().unwrap()
            ]
        );
        let err = Config::parse(&format!(
            "{MINIMAL}\n[sandbox]\ndns = [\"dns.example.com\"]\n"
        ))
        .unwrap_err();
        assert!(err.contains("dns"), "{err}");
    }

    #[test]
    fn sandbox_egress_probe_targets() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert!(cfg.sandbox.egress_probe_targets.is_empty());
        let cfg = Config::parse(&format!(
            "{MINIMAL}\n[sandbox]\negress_probe_targets = [\"10.0.0.5:5432\"]\n"
        ))
        .unwrap();
        assert_eq!(
            cfg.sandbox.egress_probe_targets,
            vec!["10.0.0.5:5432".parse::<std::net::SocketAddr>().unwrap()]
        );
        let err = Config::parse(&format!(
            "{MINIMAL}\n[sandbox]\negress_probe_targets = [\"10.0.0.5\"]\n"
        ))
        .unwrap_err();
        assert!(err.contains("egress_probe_targets"), "{err}");
    }

    #[test]
    fn model_provider_openai_table() {
        let none = Config::parse(MINIMAL).unwrap();
        assert!(none.model_provider.openai.is_none());

        // The table only carries the endpoint override for tenant keys.
        let text = format!("{MINIMAL}\n[model_provider.openai]\n");
        let cfg = Config::parse(&text).unwrap();
        assert_eq!(
            cfg.model_provider.openai,
            Some(OpenAiProviderConfig::default())
        );

        let ok =
            format!("{MINIMAL}\n[model_provider.openai]\nbase_url = \"http://127.0.0.1:1/v1\"\n");
        assert!(Config::parse(&ok).is_ok());
        for bad in ["base_url = \"ftp://x\"", "nope = 1", "api_key = \"x\""] {
            let t = format!("{MINIMAL}\n[model_provider.openai]\n{bad}\n");
            assert!(Config::parse(&t).is_err(), "{bad}");
        }
    }

    #[test]
    fn model_provider_context_editing_defaults_and_overrides() {
        let cfg = Config::parse(MINIMAL).unwrap();
        let ce = &cfg.model_provider.context_editing;
        assert_eq!(*ce, ContextEditingConfig::default());
        assert!(ce.enabled);
        assert_eq!(ce.trigger_input_tokens, 60_000);
        assert_eq!(ce.keep_tool_uses, 5);
        assert_eq!(ce.clear_at_least_input_tokens, 20_000);
        assert!(ce.clear_tool_inputs);
        // Unset: all thinking blocks are kept (idle-warm-compaction D7).
        assert_eq!(ce.keep_thinking_turns, None);

        let text = format!(
            "{MINIMAL}\n[model_provider.context_editing]\nenabled = false\n\
             trigger_input_tokens = 100000\nkeep_tool_uses = 0\n\
             clear_at_least_input_tokens = 5000\nclear_tool_inputs = false\n\
             keep_thinking_turns = 4\n"
        );
        let ce = Config::parse(&text).unwrap().model_provider.context_editing;
        assert!(!ce.enabled);
        assert_eq!(ce.trigger_input_tokens, 100_000);
        assert_eq!(ce.keep_tool_uses, 0);
        assert_eq!(ce.clear_at_least_input_tokens, 5_000);
        assert!(!ce.clear_tool_inputs);
        assert_eq!(ce.keep_thinking_turns, Some(4));

        // A partial table keeps the other defaults.
        let text = format!("{MINIMAL}\n[model_provider.context_editing]\nkeep_tool_uses = 9\n");
        let ce = Config::parse(&text).unwrap().model_provider.context_editing;
        assert_eq!(ce.keep_tool_uses, 9);
        assert_eq!(ce.trigger_input_tokens, 60_000);
        assert_eq!(ce.keep_thinking_turns, None);
    }

    #[test]
    fn model_provider_compaction_defaults_and_overrides() {
        let cfg = Config::parse(MINIMAL).unwrap();
        let cp = &cfg.model_provider.compaction;
        assert_eq!(*cp, CompactionConfig::default());
        assert!(cp.enabled);
        assert_eq!(cp.trigger_prompt_tokens, 50_000);
        assert_eq!(cp.keep_recent_runs, 1);
        assert_eq!(cp.max_tokens, 32_000);
        // Default: no separate summary model or price (the run's model and
        // the platform price are used).
        assert_eq!(cp.model, None);
        assert_eq!(cp.price, None);
        assert_eq!(cfg.compaction_pricing(), None);
        // Idle pre-compaction (idle-warm-compaction D5).
        assert!(cp.idle_enabled);
        assert_eq!(cp.idle_after_secs, 240);
        assert_eq!(cp.idle_apply_after_secs, 300);
        assert_eq!(cp.idle_min_prompt_tokens, 40_000);
        // Benefit gate (compaction-summary-size D2).
        assert_eq!(cp.min_summarized_tokens, 10_000);
        // Kept tool results (compaction-clear-kept-tool-results D3).
        assert!(cp.clear_kept_tool_results);
        assert_eq!(cp.kept_tool_result_max_chars, 2_000);

        let text = format!(
            "{MINIMAL}\n[model_provider.compaction]\nenabled = false\n\
             trigger_prompt_tokens = 100000\nkeep_recent_runs = 0\nmax_tokens = 1024\n"
        );
        let cp = Config::parse(&text).unwrap().model_provider.compaction;
        assert!(!cp.enabled);
        assert_eq!(cp.trigger_prompt_tokens, 100_000);
        assert_eq!(cp.keep_recent_runs, 0);
        assert_eq!(cp.max_tokens, 1024);

        // A partial table keeps the other defaults.
        let text = format!("{MINIMAL}\n[model_provider.compaction]\nkeep_recent_runs = 3\n");
        let cp = Config::parse(&text).unwrap().model_provider.compaction;
        assert_eq!(cp.keep_recent_runs, 3);
        assert_eq!(cp.trigger_prompt_tokens, 50_000);
        assert_eq!(cp.max_tokens, 32_000);
        assert_eq!(cp.model, None);
        assert!(cp.idle_enabled);

        // The idle settings are adjustable, at their bounds too.
        let text = format!(
            "{MINIMAL}\n[model_provider.compaction]\nidle_enabled = false\n\
             idle_after_secs = 60\nidle_apply_after_secs = 300\nidle_min_prompt_tokens = 0\n"
        );
        let cp = Config::parse(&text).unwrap().model_provider.compaction;
        assert!(!cp.idle_enabled);
        assert!(cp.enabled, "only the idle kind is off");
        assert_eq!(cp.idle_after_secs, 60);
        assert_eq!(cp.idle_apply_after_secs, 300);
        assert_eq!(cp.idle_min_prompt_tokens, 0);
        let text = format!(
            "{MINIMAL}\n[model_provider.compaction]\nidle_after_secs = 280\n\
             idle_apply_after_secs = 3600\nidle_min_prompt_tokens = 80000\n"
        );
        let cp = Config::parse(&text).unwrap().model_provider.compaction;
        assert_eq!(cp.idle_after_secs, 280);
        assert_eq!(cp.idle_apply_after_secs, 3600);
        assert_eq!(cp.idle_min_prompt_tokens, 80_000);

        // The benefit gate is adjustable, and 0 turns it off.
        for (value, want) in [("0", 0), ("25000", 25_000)] {
            let text = format!(
                "{MINIMAL}\n[model_provider.compaction]\nmin_summarized_tokens = {value}\n"
            );
            let cp = Config::parse(&text).unwrap().model_provider.compaction;
            assert_eq!(cp.min_summarized_tokens, want);
        }

        // The kept tool result settings are adjustable.
        let text = format!(
            "{MINIMAL}\n[model_provider.compaction]\nclear_kept_tool_results = false\n\
             kept_tool_result_max_chars = 1\n"
        );
        let cp = Config::parse(&text).unwrap().model_provider.compaction;
        assert!(!cp.clear_kept_tool_results);
        assert_eq!(cp.kept_tool_result_max_chars, 1);
    }

    const HAIKU_PRICE: &str = "[model_provider.compaction.price]\n\
        input_per_mtok_micros = 1000000\noutput_per_mtok_micros = 5000000\n\
        cache_write_per_mtok_micros = 1250000\ncache_read_per_mtok_micros = 100000\n";

    #[test]
    fn compaction_summary_model_with_price_parses() {
        let text = format!(
            "{MINIMAL}\n[model_provider.compaction]\nmodel = \"claude-haiku-4-5\"\n{HAIKU_PRICE}"
        );
        let cfg = Config::parse(&text).unwrap();
        let cp = &cfg.model_provider.compaction;
        assert_eq!(cp.model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(
            cp.price,
            Some(PlatformPrice {
                input_per_mtok_micros: 1_000_000,
                output_per_mtok_micros: 5_000_000,
                cache_write_per_mtok_micros: 1_250_000,
                cache_read_per_mtok_micros: 100_000,
            })
        );
        assert_eq!(
            cfg.compaction_pricing(),
            Some(PricingEntry {
                provider: ProviderKind::Anthropic,
                model: "claude-haiku-4-5".into(),
                input_per_mtok_micros: 1_000_000,
                output_per_mtok_micros: 5_000_000,
                cache_write_per_mtok_micros: 1_250_000,
                cache_read_per_mtok_micros: 100_000,
            })
        );
        // The platform price table still holds only the platform model.
        let pricing = cfg.platform_pricing();
        assert_eq!(pricing.len(), 1);
        assert_eq!(pricing[0].model, "claude-opus-5-5");
        // Other compaction settings keep their defaults.
        assert_eq!(cp.max_tokens, 32_000);
        assert!(cp.enabled);
    }

    #[test]
    fn compaction_model_and_price_must_come_together() {
        // A model without its price.
        let t = format!("{MINIMAL}\n[model_provider.compaction]\nmodel = \"claude-haiku-4-5\"\n");
        let err = Config::parse(&t).unwrap_err();
        assert!(err.contains("model_provider.compaction.price"), "{err}");
        // A price without a model (also as the only compaction setting).
        for t in [
            format!("{MINIMAL}\n[model_provider.compaction]\nenabled = true\n{HAIKU_PRICE}"),
            format!("{MINIMAL}\n{HAIKU_PRICE}"),
        ] {
            let err = Config::parse(&t).unwrap_err();
            assert!(err.contains("only allowed together"), "{err}");
        }
        // A blank model.
        let t = format!("{MINIMAL}\n[model_provider.compaction]\nmodel = \" \"\n{HAIKU_PRICE}");
        let err = Config::parse(&t).unwrap_err();
        assert!(err.contains("`model` must not be empty"), "{err}");
        // An incomplete or unknown price field.
        let partial = HAIKU_PRICE.replace("cache_read_per_mtok_micros = 100000\n", "");
        let t = format!(
            "{MINIMAL}\n[model_provider.compaction]\nmodel = \"claude-haiku-4-5\"\n{partial}"
        );
        assert!(Config::parse(&t).is_err());
        let t = format!(
            "{MINIMAL}\n[model_provider.compaction]\nmodel = \"claude-haiku-4-5\"\n\
             {HAIKU_PRICE}nope = 1\n"
        );
        assert!(Config::parse(&t).unwrap_err().contains("nope"));
    }

    const IMG_PRICE: &str = "[image_generation.price]\ntext_input_per_mtok_micros = 5000000\n\
        image_input_per_mtok_micros = 8000000\nimage_output_per_mtok_micros = 30000000\n";

    #[test]
    fn image_generation_absent_by_default() {
        assert!(Config::parse(MINIMAL).unwrap().image_generation.is_none());
    }

    #[test]
    fn image_generation_tenant_only_section() {
        let t = format!("{MINIMAL}\n[image_generation]\ntimeout_secs = 60\n");
        let ig = Config::parse(&t).unwrap().image_generation.unwrap();
        assert!(!ig.platform && ig.price.is_none());
        assert_eq!(ig.timeout_secs, 60);
        assert_eq!(ig.model, crate::image::DEFAULT_IMAGE_MODEL);
        assert_eq!(ig.max_input_images, 4);
    }

    #[test]
    fn image_generation_full_platform_section() {
        let t = format!(
            "{MINIMAL}\n[image_generation]\nmodel = \"m\"\nplatform = true\nmax_input_images = 16\n{IMG_PRICE}"
        );
        let ig = Config::parse(&t).unwrap().image_generation.unwrap();
        assert!(ig.platform);
        let p = ig.price.unwrap();
        assert_eq!(p.image_output_per_mtok_micros, 30_000_000);
        assert_eq!(p.text_cached_input_per_mtok_micros, 0);
    }

    #[test]
    fn image_generation_platform_requires_price() {
        let t = format!("{MINIMAL}\n[image_generation]\nplatform = true\n");
        let err = Config::parse(&t).unwrap_err();
        assert!(err.contains("image_generation.price"), "{err}");
    }

    #[test]
    fn image_generation_rejects_bad_values() {
        for (bad, key) in [
            ("model = \" \"", "model"),
            ("timeout_secs = 0", "timeout_secs"),
            ("max_input_images = 0", "max_input_images"),
            ("max_input_images = 17", "max_input_images"),
            ("max_input_image_bytes = 0", "max_input_image_bytes"),
        ] {
            let t = format!("{MINIMAL}\n[image_generation]\n{bad}\n");
            let err = Config::parse(&t).unwrap_err();
            assert!(err.contains(key), "{bad}: {err}");
        }
    }

    #[test]
    fn image_platform_key_helper() {
        let on = ImageGenerationConfig {
            platform: true,
            ..Default::default()
        };
        let var = crate::image::PLATFORM_IMAGE_KEY_ENV;
        let err = on.platform_key_with(|_| None).unwrap_err();
        assert!(err.contains(var), "{err}");
        assert!(on.platform_key_with(|_| Some("  ".into())).is_err());
        // OPENAI_API_KEY alone does not enable it.
        let only_openai = |n: &str| (n == "OPENAI_API_KEY").then(|| "sk-x".to_owned());
        assert!(on.platform_key_with(only_openai).is_err());
        let ok = on.platform_key_with(|n| (n == var).then(|| "sk-y".to_owned()));
        assert_eq!(ok.unwrap().as_deref(), Some("sk-y"));
        // platform = false ignores the variable.
        let off = ImageGenerationConfig::default();
        assert_eq!(off.platform_key_with(|_| Some("sk-z".into())), Ok(None));
    }

    #[test]
    fn model_provider_compaction_rejects_bad_values() {
        for (bad, key) in [
            ("trigger_prompt_tokens = 0", "trigger_prompt_tokens"),
            ("max_tokens = 1023", "max_tokens"),
            ("max_tokens = 0", "max_tokens"),
            ("keep_recent_runs = -1", "keep_recent_runs"),
            ("idle_after_secs = 59", "idle_after_secs"),
            ("idle_after_secs = 281", "idle_after_secs"),
            ("idle_after_secs = 300", "idle_after_secs"),
            ("idle_after_secs = 0", "idle_after_secs"),
            ("idle_apply_after_secs = 299", "idle_apply_after_secs"),
            ("idle_apply_after_secs = 0", "idle_apply_after_secs"),
            ("idle_min_prompt_tokens = -1", "idle_min_prompt_tokens"),
            ("min_summarized_tokens = -1", "min_summarized_tokens"),
            ("idle_enabled = \"no\"", "idle_enabled"),
            (
                "kept_tool_result_max_chars = 0",
                "kept_tool_result_max_chars",
            ),
            (
                "kept_tool_result_max_chars = -1",
                "kept_tool_result_max_chars",
            ),
            ("clear_kept_tool_results = 1", "clear_kept_tool_results"),
            ("trigger_prompt_tokens = \"many\"", "trigger_prompt_tokens"),
            ("enabled = \"yes\"", "enabled"),
            ("nope = 1", "nope"),
        ] {
            let t = format!("{MINIMAL}\n[model_provider.compaction]\n{bad}\n");
            let err = Config::parse(&t).unwrap_err();
            assert!(err.contains(key), "{bad}: {err}");
        }
    }

    #[test]
    fn model_provider_context_editing_rejects_bad_values() {
        for (bad, key) in [
            ("keep_thinking_turns = 0", "keep_thinking_turns"),
            ("keep_thinking_turns = -1", "keep_thinking_turns"),
            ("keep_thinking_turns = \"all\"", "keep_thinking_turns"),
            ("trigger_input_tokens = 0", "trigger_input_tokens"),
            ("keep_tool_uses = -1", "keep_tool_uses"),
            ("trigger_input_tokens = \"many\"", "trigger_input_tokens"),
            ("enabled = \"yes\"", "enabled"),
            ("nope = 1", "nope"),
        ] {
            let t = format!("{MINIMAL}\n[model_provider.context_editing]\n{bad}\n");
            let err = Config::parse(&t).unwrap_err();
            assert!(err.contains(key), "{bad}: {err}");
        }
    }
}
