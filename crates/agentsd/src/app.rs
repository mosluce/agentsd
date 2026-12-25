//! `agentsd run`: validates the configuration, assembles all components
//! from the database, runs them, and shuts down gracefully.
//!
//! The platform is multi-tenant (multi-tenancy design D5, D6, D8, D10):
//! agents, bots, allowed servers and admins live in the database and are
//! managed in the web console; nothing tenant-specific is read from the
//! configuration file.
//!
//! Startup order:
//!
//! 1. configuration: structure, secrets from the environment (the console's
//!    `DISCORD_CLIENT_SECRET` when `[console]` is configured, the master
//!    key, the link signing key, Google's client secret with `[google]`) and
//!    the model provider's credentials (for Bedrock SigV4 the AWS credential
//!    chain is resolved once). The platform provider is built here: the
//!    Claude provider; OpenAI models are only served with tenant keys
//!    (platform-fixed-model D3). The platform model must be a catalog model
//!    of that provider (platform-fixed-model D1). Any problem stops the start
//!    before anything is created, and errors only name what is missing.
//!    Tenant keys are resolved when a run starts;
//! 2. data directory (`0700`) and the store (migrations);
//! 3. the Docker tool sandbox: the configured `[sandbox] runtime` must be
//!    registered in the engine (`runsc` by default; a missing runtime stops
//!    the start, `runc` logs a warning), then the health check, removal of
//!    containers left behind by an earlier process, the egress network and
//!    the egress probe (gvisor-sandbox D7: when a sandbox on that network
//!    can reach the host, the metadata service or a private address, agents
//!    with internet access run without network and an ERROR is logged).
//!    An unreachable engine and the other failures are warnings; runs then
//!    report "execution environment unavailable";
//! 4. the Google Drive connector (if configured), and the shared LINE
//!    official account when `[line]` is enabled (its access token is
//!    checked with LINE; on failure LINE stays disabled and an error is
//!    logged, see [`crate::line::start_line`]);
//! 5. [`assemble`]: the shared agent directory (loaded from the database),
//!    quota tracker and run limiter, the agent runner (whose loop resolves
//!    each run's provider: the tenant's own key for the model's family, else
//!    the platform provider, see [`TenantKeyResolver`]), the chat handler and
//!    the scheduler; workspace deletions interrupted by a crash are finished.
//!    Discord is reached over REST only ([`DiscordApis`], no gateway,
//!    inbound-ingress-split D9). The [`TenantEventHub`] logs console changes
//!    to `tenant_events` and applies tenant changes to the runner and the
//!    outbound caches;
//! 6. inbound events (inbound-ingress-split D1, D5): the
//!    [`InboundConsumer`] claims saved events from `inbound_events` and
//!    hands them to the Discord dispatcher ([`DiscordDispatch`]) or the LINE
//!    service. Who saves them depends on `[ingress] mode`:
//!    - `embedded` (default): this process also runs the ingress pieces of
//!      `agentsd ingress` ([`crate::ingress::start_bots`]: the
//!      [`BotSupervisor`] with every active tenant's bot and the shared bot,
//!      [`IngressEvents`] with the five-minute reconcile) and serves
//!      `POST /webhooks/line` while LINE runs; both wake the consumer;
//!    - `external`: `agentsd ingress` does; this process starts no gateway
//!      connection and serves no LINE webhook (404). The consumer polls.
//! 7. the web server: the console (with `[console]`, bot states read from
//!    `discord_connections`, [`StoreBotStatus`]), the Drive routes and, in
//!    embedded mode while LINE runs, the LINE webhook;
//! 8. the scheduler loop, the `tenant_events` poller and the periodic
//!    orphan sweep (every `[sandbox] orphan_sweep_secs`, see [`crate::sweep`]).
//!
//! Steps 1–3 without the orphan cleanup and the egress probe are shared
//! with `agentsd preflight` ([`crate::preflight`]): [`check_config`],
//! [`check_model_credentials`], [`open_store`], [`sandbox_runtime_status`]
//! and [`check_sandbox_ready`]. Everything else here is `run` only.
//!
//! Shutdown (SIGINT / SIGTERM, inbound-ingress-split 6.6): the consumer
//! stops claiming first and the dispatches it claimed finish; events saved
//! from then on stay pending in `inbound_events` (nothing is sent for them)
//! and the next start handles them. The chat handler then stops accepting
//! (a message still reaching it is logged and dropped, without a reply), the
//! scheduler stops starting runs, in-flight runs may finish within the run
//! timeout (a second signal skips the wait), remaining runs are cancelled
//! and their containers removed. In embedded mode the bots keep saving
//! events until then and are disconnected after the drain. Finally the
//! listeners close.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::{
    AgentLoop, LoopLimits, PlatformResolver, Pricing, ProviderResolver, TenantKeyResolver,
};
use agents_channel_discord::{
    BotConnector, BotRegistrar, BotRegistry, BotSupervisor, ConnectionReport, DiscordApis,
    DiscordDispatch, DiscordRest, InboundQueue, SharedBot, SharedRestBot, StoreBotRegistry,
    StoreConnectionStates, StoreResolver, StoreSharedClaims, SupervisorOptions, TenantResolver,
    TenantServicesFactory, WebhookReplies,
};
use agents_channel_line::LineService;
use agents_connector_gcal::{CalendarService, Gcal, GcalSettings};
use agents_connector_gdrive::{DriveService, Gdrive, GdriveConnector, GdriveSettings};
use agents_connector_github::{Github, GithubSettings, HostGitConfig};
use agents_core::channel::TenantChannels;
use agents_core::config::{
    BedrockAuth, Config, ContainerRuntime, ImageGenerationConfig, IngressMode, LimitsConfig,
    PricingEntry, ProviderKind, ProviderSecrets, Secrets, TenantsConfig,
};
use agents_core::inbound::InboundDispatch;
use agents_core::sandbox::{
    EgressStatusSource, FixedEgressStatus, NetworkMode, SandboxError, SandboxSession, ToolSandbox,
};
use agents_core::tool::Tool;
use agents_core::{AgentSpec, PlatformModel, RunId, TenantStatus};
use agents_model::{AnthropicProvider, BedrockProvider, ModelProvider, ProviderSet};
use agents_sandbox::{DockerToolSandbox, SandboxConfig};
use agents_scheduler::{Clock, Scheduler, SchedulerDeps, SchedulerSettings, SystemClock};
use agents_store::{InboundSource, MasterKey, SecretString, Store, StoreError};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agents_tool_image::{ImageGeneration, ImageGenerationDeps, ImageSettings};
use agents_web::console::{
    ConsoleDeps, DiscordOAuth, KeyValidation, ModelFamily as WebFamily, ModelKeyValidator,
    ModelOption, SharedGuildLeaver, StoreBotStatus, available_models,
};
use agents_web::{PublicRouter, WebServer, WebSettings};
use anyhow::Context;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::chat::{ChatDeps, ChatHandler};
use crate::events::{OutboundCaches, TenantEventHub};
use crate::inbound::{ConsumerSettings, InboundConsumer};
use crate::ingress_events::IngressEvents;
use crate::platform::{BotChannels, DirectoryAgents, PlatformGate, PlatformServices};
use crate::proposals::ProposalCards;
use crate::runner::{AgentRunner, RunnerDeps};
use crate::schedule_tools::ScheduleTooling;
use crate::skill_notices::SkillNotifier;
use crate::sweep::{
    AuditPruneSettings, SweepSettings, TracePruneSettings, run_audit_prune, run_orphan_sweep,
    run_trace_prune,
};

/// Extra time allowed for cancelled runs to wind down.
const STOP_MARGIN: Duration = Duration::from_secs(30);
/// How long the web listeners may take to drain at the very end.
const WEB_DRAIN: Duration = Duration::from_secs(10);

/// Builds the model provider from `[model_provider]` and its credentials.
/// For Bedrock with SigV4 the AWS credential chain is resolved once, so
/// missing credentials stop the start. Errors name what is missing and never
/// contain credential values.
pub async fn build_provider(
    config: &Config,
    secrets: ProviderSecrets,
) -> anyhow::Result<Arc<dyn ModelProvider>> {
    let mp = &config.model_provider;
    let region = || {
        mp.region
            .clone()
            .context("[model_provider]: `region` is required when kind = \"bedrock\"")
    };
    Ok(match (mp.kind, secrets) {
        (ProviderKind::Anthropic, ProviderSecrets::AnthropicApiKey(key)) => {
            Arc::new(AnthropicProvider::new(key))
        }
        (ProviderKind::Bedrock, ProviderSecrets::BedrockBearerToken(token)) => {
            Arc::new(BedrockProvider::bearer(region()?, token))
        }
        (ProviderKind::Bedrock, ProviderSecrets::BedrockSigv4) => {
            let provider = BedrockProvider::sigv4_from_env(region()?)
                .await
                .map_err(|e| anyhow::anyhow!("Bedrock (auth = \"sigv4\"): {e}"))?;
            provider.check_credentials().await.map_err(|e| {
                anyhow::anyhow!(
                    "Bedrock (auth = \"sigv4\"): {e}. Provide AWS credentials (environment, \
                     ~/.aws profile or instance role), or use auth = \"bearer\" with {}",
                    ProviderSecrets::AWS_BEARER_TOKEN_BEDROCK
                )
            })?;
            Arc::new(provider)
        }
        (kind, _) => anyhow::bail!("credentials do not match [model_provider] kind = \"{kind}\""),
    })
}

/// Builds the platform providers: the Claude provider of `[model_provider]`
/// only; OpenAI models are served with tenant keys (platform-fixed-model D3).
pub async fn build_platform_providers(
    config: &Config,
    secrets: ProviderSecrets,
) -> anyhow::Result<ProviderSet> {
    Ok(ProviderSet::single(build_provider(config, secrets).await?))
}

/// Checks `[model_provider] model` against the catalog: a known model of
/// the Claude family that the configured provider serves
/// (platform-fixed-model D1). Its price is required by the configuration.
pub fn check_platform_model(config: &Config) -> anyhow::Result<()> {
    let mp = &config.model_provider;
    let model = mp.model.as_str();
    let Some(family) = agents_model::model_family(model) else {
        anyhow::bail!(
            "[model_provider]: `model` \"{model}\" is not a model the platform knows \
             (known models: {})",
            agents_model::KNOWN_MODELS.join(", ")
        );
    };
    if family != agents_model::ModelFamily::Claude {
        anyhow::bail!(
            "[model_provider]: `model` \"{model}\" is not served by kind = \"{}\" \
             (the platform model must be a Claude model)",
            mp.kind
        );
    }
    let kind = match mp.kind {
        ProviderKind::Anthropic => agents_model::ProviderKind::Anthropic,
        ProviderKind::Bedrock => agents_model::ProviderKind::Bedrock,
        ProviderKind::OpenAi => agents_model::ProviderKind::OpenAi,
    };
    if agents_model::provider_model_id(kind, model).is_none() {
        anyhow::bail!(
            "[model_provider]: `model` \"{model}\" is not available with kind = \"{}\"",
            mp.kind
        );
    }
    check_compaction_model(config)
}

/// Checks `[model_provider.compaction] model`, when set, against the
/// catalog: a known Claude model the configured provider serves
/// (compaction-platform-summary D2). That it comes with a price is checked
/// by the configuration itself.
pub fn check_compaction_model(config: &Config) -> anyhow::Result<()> {
    let mp = &config.model_provider;
    let Some(model) = mp.compaction.model.as_deref() else {
        return Ok(());
    };
    let Some(family) = agents_model::model_family(model) else {
        anyhow::bail!(
            "[model_provider.compaction]: `model` \"{model}\" is not a model the platform knows \
             (known models: {})",
            agents_model::KNOWN_MODELS.join(", ")
        );
    };
    if family != agents_model::ModelFamily::Claude {
        anyhow::bail!(
            "[model_provider.compaction]: `model` \"{model}\" is not a Claude model \
             (the summary model must be a Claude model)"
        );
    }
    let kind = match mp.kind {
        ProviderKind::Anthropic => agents_model::ProviderKind::Anthropic,
        ProviderKind::Bedrock => agents_model::ProviderKind::Bedrock,
        ProviderKind::OpenAi => agents_model::ProviderKind::OpenAi,
    };
    if agents_model::provider_model_id(kind, model).is_none() {
        anyhow::bail!(
            "[model_provider.compaction]: `model` \"{model}\" is not available with kind = \"{}\"",
            mp.kind
        );
    }
    Ok(())
}

/// A resolver that always uses `provider` (platform credentials only, no
/// tenant keys), e.g. for tests that assemble with a fake provider.
pub fn platform_resolver(provider: Arc<dyn ModelProvider>) -> Arc<dyn ProviderResolver> {
    Arc::new(PlatformResolver::new(ProviderSet::single(provider)))
}

/// The production resolver: the tenant's key for the model's family
/// (decrypted with `key`), else the platform provider of that family. Tenant
/// providers share one connection pool; the `[model_provider.openai]`
/// `base_url` override (meant for tests) applies to tenant OpenAI keys.
pub fn tenant_key_resolver(
    config: &Config,
    store: Store,
    key: MasterKey,
    platform: ProviderSet,
) -> Arc<dyn ProviderResolver> {
    let mut resolver =
        TenantKeyResolver::new(store, key, platform, agents_model::shared_http_client());
    if let Some(url) = config
        .model_provider
        .openai
        .as_ref()
        .and_then(|o| o.base_url.clone())
    {
        resolver = resolver.with_openai_base_url(url);
    }
    Arc::new(resolver)
}

/// What [`assemble`] needs to offer image generation (image-generation
/// D6); the runner's quota tracker and the store are added there.
pub struct ImageGenerationWiring {
    pub settings: ImageSettings,
    /// The platform image key, when `[image_generation] platform = true`.
    pub platform_key: Option<String>,
    /// The platform's Google Drive connector (results are saved there).
    pub gdrive: Arc<GdriveConnector>,
    /// Decrypts tenant OpenAI keys.
    pub master_key: MasterKey,
    pub http: reqwest::Client,
}

/// The platform image key (`OPENAI_IMAGE_API_KEY`) of `[image_generation]`:
/// `None` without the section or with `platform = false`; an error naming
/// the variable when `platform = true` and it is missing, so the platform
/// refuses to start.
pub fn image_platform_key(config: &Config) -> anyhow::Result<Option<String>> {
    image_platform_key_with(config, |name| std::env::var(name).ok())
}

/// [`image_platform_key`] with an injectable environment lookup.
pub fn image_platform_key_with(
    config: &Config,
    lookup: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<String>> {
    match &config.image_generation {
        Some(ig) => ig.platform_key_with(lookup).map_err(anyhow::Error::msg),
        None => Ok(None),
    }
}

/// [`ImageGenerationWiring`] from the configuration (image-generation D1,
/// D6): `None` without the platform's Google Drive connector (`gdrive`),
/// since images are saved to Drive. `[image_generation]` defaults apply
/// when the section is absent (then only tenant OpenAI keys can generate).
/// The `[model_provider.openai] base_url` override applies to image calls
/// too. `platform_key` comes from [`image_platform_key`].
pub fn image_generation_wiring(
    config: &Config,
    gdrive: Option<Arc<GdriveConnector>>,
    platform_key: Option<String>,
    master_key: MasterKey,
    http: reqwest::Client,
) -> Option<ImageGenerationWiring> {
    let gdrive = gdrive?;
    let ig = config.image_generation.clone().unwrap_or_default();
    let settings = image_settings(config, &ig, platform_key.is_some());
    Some(ImageGenerationWiring {
        settings,
        platform_key,
        gdrive,
        master_key,
        http,
    })
}

fn image_settings(config: &Config, ig: &ImageGenerationConfig, platform: bool) -> ImageSettings {
    ImageSettings {
        model: ig.model.clone(),
        timeout: Duration::from_secs(ig.timeout_secs),
        max_input_images: ig.max_input_images,
        max_input_image_bytes: ig.max_input_image_bytes,
        platform_prices: if platform { ig.price } else { None },
        openai_base_url: config
            .model_provider
            .openai
            .as_ref()
            .and_then(|o| o.base_url.clone()),
    }
}

/// The model provider's credentials from the environment.
pub fn provider_secrets(config: &Config) -> anyhow::Result<ProviderSecrets> {
    let mp = &config.model_provider;
    let auth = match mp.kind {
        ProviderKind::Anthropic | ProviderKind::OpenAi => BedrockAuth::default(),
        ProviderKind::Bedrock => mp.auth,
    };
    ProviderSecrets::from_env(mp.kind, auth).with_context(|| {
        format!(
            "missing credentials for [model_provider] kind = \"{}\"",
            mp.kind
        )
    })
}

/// Creates the data directory with mode `0700`, or warns when an existing
/// one is accessible by group or others (it holds the database).
pub fn prepare_data_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        match std::fs::metadata(dir) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(io::Error::other(format!(
                        "data_dir {} is not a directory",
                        dir.display()
                    )));
                }
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    tracing::warn!(
                        dir = %dir.display(),
                        mode = format!("{mode:o}"),
                        "WARNING: data_dir is accessible by other users on this host; run `chmod 700 {}`",
                        dir.display()
                    );
                }
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)?;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// Tightens the tenant directories an earlier version left `0777` / `0755`
/// to `0700` (gvisor-sandbox D3). Only directories owned by the platform's
/// user are touched and symlinks are never followed; problems are logged and
/// never stop the start.
pub fn converge_data_permissions(data_dir: &Path) {
    let owner = match agents_core::host_fs::process_identity(data_dir) {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(dir = %data_dir.display(), error = %e, "cannot determine the platform user; tenant directory modes not checked");
            return;
        }
    };
    let report = agents_tenancy::converge_tenant_permissions(data_dir, owner.uid);
    if report.changed > 0 {
        tracing::info!(
            count = report.changed,
            "tightened tenant directories to mode 0700"
        );
    }
    if report.foreign > 0 || report.errors > 0 {
        tracing::warn!(
            foreign = report.foreign,
            errors = report.errors,
            "some tenant directories could not be made private; see the warnings above"
        );
    }
}

/// Health check, orphan cleanup, the egress network and its probe
/// ([`DockerToolSandbox::check_egress`]). Never fails: if the engine or the
/// tool image cannot be used, the problem is logged as a warning and runs
/// report "execution environment unavailable" when they need the sandbox; a
/// failed egress probe is an ERROR and agents run without network.
pub async fn prepare_sandbox(sandbox: &DockerToolSandbox) {
    check_sandbox_ready(sandbox).await;
    match sandbox.cleanup_orphans().await {
        Ok(0) => {}
        Ok(n) => tracing::info!(
            count = n,
            "removed tool containers left by a previous process"
        ),
        Err(e) => tracing::warn!(error = %e, "cannot clean up leftover tool containers"),
    }
    // Creates the egress network and probes it (gvisor-sandbox D7); an
    // unavailable result is logged as an ERROR there, once.
    sandbox.check_egress().await;
}

/// What [`check_sandbox_ready`] found.
pub struct SandboxReadiness {
    /// The engine answers and the tool image is present.
    pub health: Result<(), SandboxError>,
    /// The identity tool containers run as.
    pub user: Result<agents_sandbox::ContainerUser, SandboxError>,
}

/// The read-only part of [`prepare_sandbox`] (shared with `agentsd
/// preflight`): the health check (engine reachable, tool image present) and
/// the tool container user (a probe file in `data_dir`, removed again).
/// Creates and removes no container and no network. Problems are logged as
/// warnings and returned.
pub async fn check_sandbox_ready(sandbox: &DockerToolSandbox) -> SandboxReadiness {
    let health = sandbox.health_check().await;
    if let Err(e) = &health {
        tracing::warn!(
            "WARNING: {e}. The platform keeps running, but agent runs that use tools will fail \
             with \"execution environment unavailable\" until this is fixed."
        );
    }
    let user = sandbox.container_user().await;
    match &user {
        Ok(user) if user.chown_workspace => {
            tracing::info!(
                user = %user.identity,
                "the platform runs as root: tool containers run as the configured non-root user, \
                 which is given each agent's workspace"
            );
            let passwd = Path::new(agents_sandbox::HOST_PASSWD);
            if let Some(warning) = agents_sandbox::host_account_warning(user, passwd) {
                tracing::warn!("{warning}");
            }
        }
        Ok(user) => {
            tracing::info!(user = %user.identity, "tool containers run as the platform's user")
        }
        Err(e) => {
            tracing::warn!(error = %e, "WARNING: cannot determine the tool container user; agent runs that use tools will fail")
        }
    }
    SandboxReadiness { health, user }
}

/// Stands in for the Docker sandbox when no engine client could even be
/// created (e.g. `DOCKER_HOST` names a socket that does not exist).
pub(crate) struct UnavailableSandbox {
    pub(crate) reason: String,
}

#[async_trait::async_trait]
impl ToolSandbox for UnavailableSandbox {
    async fn start(
        &self,
        _agent: &AgentSpec,
        _run_id: RunId,
        _network: NetworkMode,
    ) -> Result<Box<dyn SandboxSession>, SandboxError> {
        Err(SandboxError::Unavailable(self.reason.clone()))
    }

    async fn health_check(&self) -> Result<(), SandboxError> {
        Err(SandboxError::Unavailable(self.reason.clone()))
    }
}

/// Where the error for a missing runtime sends the operator.
pub const GVISOR_INSTALL_DOCS: &str = "docs/deployment.md, section \"安裝 gVisor\"";

/// Startup warning when the operator chose `[sandbox] runtime = "runc"`.
pub const UNISOLATED_RUNTIME_WARNING: &str = "WARNING: [sandbox] runtime = \"runc\": the tool \
     sandbox is not using gVisor and shares the host kernel's system call interface; this is \
     unsuitable for multi-tenant production. Use runtime = \"runsc\" outside development.";

/// Result of a successful [`check_runtime`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeCheck {
    /// gVisor is configured and registered.
    Isolated,
    /// The operator explicitly chose the ordinary runtime; the caller logs
    /// [`UNISOLATED_RUNTIME_WARNING`].
    Unisolated,
}

/// Checks the configured runtime against the runtimes the container engine
/// has registered (gvisor-sandbox design D1). A missing runtime is an error
/// naming the runtime and the installation docs: the platform never falls
/// back to another runtime by itself.
pub fn check_runtime(
    runtime: ContainerRuntime,
    registered: &[String],
) -> anyhow::Result<RuntimeCheck> {
    let name = runtime.as_str();
    if !registered.iter().any(|r| r == name) {
        let available = if registered.is_empty() {
            "none".to_owned()
        } else {
            registered.join(", ")
        };
        anyhow::bail!(
            "the container engine has no \"{name}\" runtime registered ([sandbox] runtime = \
             \"{name}\"; registered runtimes: {available}). Install gVisor and register it with \
             the engine as described in {GVISOR_INSTALL_DOCS}, then restart agentsd. The \
             platform does not fall back to another runtime."
        );
    }
    Ok(if runtime.is_isolated() {
        RuntimeCheck::Isolated
    } else {
        RuntimeCheck::Unisolated
    })
}

/// Verifies the configured runtime with the engine. Fails only when the
/// engine answers and does not have the runtime; an unreachable engine is a
/// warning like the other sandbox checks (container creation then fails
/// too, so nothing ever runs under a different runtime).
pub async fn verify_sandbox_runtime(
    sandbox: &DockerToolSandbox,
    runtime: ContainerRuntime,
) -> anyhow::Result<()> {
    match sandbox_runtime_status(sandbox, runtime).await {
        RuntimeStatus::Registered(_) => {
            tracing::info!(runtime = %runtime, "tool sandbox runtime registered");
            Ok(())
        }
        RuntimeStatus::Missing(e) => Err(e),
        RuntimeStatus::EngineUnavailable(e) => {
            tracing::warn!(
                runtime = %runtime,
                error = %e,
                "WARNING: cannot verify the tool sandbox runtime; it is checked again at the next start"
            );
            Ok(())
        }
    }
}

/// What the engine says about the configured runtime.
#[derive(Debug)]
pub enum RuntimeStatus {
    Registered(RuntimeCheck),
    /// The engine answered without the runtime ([`check_runtime`]'s error).
    Missing(anyhow::Error),
    /// The engine could not be asked.
    EngineUnavailable(SandboxError),
}

/// Asks the engine for its runtimes and checks `runtime` against them
/// (shared by [`verify_sandbox_runtime`] and `agentsd preflight`). Read-only.
pub async fn sandbox_runtime_status(
    sandbox: &DockerToolSandbox,
    runtime: ContainerRuntime,
) -> RuntimeStatus {
    match sandbox.registered_runtimes().await {
        Ok(registered) => match check_runtime(runtime, &registered) {
            Ok(check) => RuntimeStatus::Registered(check),
            Err(e) => RuntimeStatus::Missing(e),
        },
        Err(e) => RuntimeStatus::EngineUnavailable(e),
    }
}

/// Connects to the container engine, verifies the configured runtime
/// ([`verify_sandbox_runtime`]) and prepares it ([`prepare_sandbox`]).
/// Fails only when the engine lacks the configured runtime. Returns the
/// Docker sandbox (if any) and the sandbox runs use.
async fn connect_sandbox(
    config: &Config,
) -> anyhow::Result<(Option<Arc<DockerToolSandbox>>, Arc<dyn ToolSandbox>)> {
    let runtime = config.sandbox.runtime;
    if !runtime.is_isolated() {
        tracing::warn!("{UNISOLATED_RUNTIME_WARNING}");
    }
    Ok(
        match DockerToolSandbox::connect(SandboxConfig::from_platform(config)) {
            Ok(docker) => {
                let docker = Arc::new(docker);
                verify_sandbox_runtime(&docker, runtime).await?;
                prepare_sandbox(&docker).await;
                (Some(docker.clone()), docker)
            }
            Err(e) => {
                tracing::warn!(
                    "WARNING: {e}. The platform keeps running, but agent runs that use tools will \
                 fail with \"execution environment unavailable\" until the container engine is \
                 available and agentsd is restarted."
                );
                let reason = match e {
                    SandboxError::Unavailable(reason) | SandboxError::Other(reason) => reason,
                };
                (None, Arc::new(UnavailableSandbox { reason }))
            }
        },
    )
}

/// Builds the Discord connector from the per-tenant services.
pub type ConnectorBuilder =
    Box<dyn FnOnce(Arc<dyn TenantServicesFactory>) -> Arc<dyn BotConnector> + Send>;

/// An in-process bot supervisor wired straight to the chat path (each
/// connection hands its messages to its tenant's services): what tests use
/// to drive Discord with a fake client. `agentsd run` passes `None` and
/// runs the ingress pieces instead (see the module docs).
pub struct BotDeps {
    pub registry: Arc<dyn BotRegistry>,
    /// Builds the connector from the per-tenant services (each connection
    /// hands its inbound messages to its tenant's handler); tests plug in a
    /// fake client.
    pub connector: ConnectorBuilder,
    pub options: SupervisorOptions,
    /// The platform shared bot (`[shared_bot]`, shared-discord-bot D8);
    /// `None` runs tenant bots only. The connector must then support
    /// [`BotConnector::connect_shared`].
    pub shared: Option<SharedBot>,
}

/// Everything [`assemble`] wires together.
pub struct AssemblyDeps {
    pub store: Store,
    /// Picks each run's provider and credential source
    /// ([`tenant_key_resolver`] in production, [`platform_resolver`] for a
    /// single fixed provider).
    pub resolver: Arc<dyn ProviderResolver>,
    pub sandbox: Arc<dyn ToolSandbox>,
    /// Tools of the Google Drive connector (`None` without `[google]`).
    pub gdrive_tools: Option<Vec<Arc<dyn Tool>>>,
    /// The Drive service behind the console's Google services tab (`None`
    /// without `[google]`).
    pub drive: Option<DriveService>,
    /// Tools of the Google Calendar connector (`None` unless `[google]`
    /// has `calendar = true`).
    pub gcal_tools: Option<Vec<Arc<dyn Tool>>>,
    /// Tools of the GitHub connector (`None` without `[github]`).
    pub github_tools: Option<Vec<Arc<dyn Tool>>>,
    /// The Calendar service behind the console's Google services tab (`None`
    /// unless `[google]` has
    /// `calendar = true`).
    pub calendar: Option<CalendarService>,
    /// Image generation ([`image_generation_wiring`]); `None` without the
    /// platform's Google Drive connector: no agent gets `generate_image`.
    pub image_generation: Option<ImageGenerationWiring>,
    /// An in-process supervisor wired to the chat path (tests); `None` in
    /// production and in tests that drive the chat handler or the inbound
    /// queue directly.
    pub bots: Option<BotDeps>,
    /// Where replies and scheduled results are sent. `None`: through each
    /// tenant's own bot ([`BotChannels`]), as in production.
    pub channels: Option<Arc<dyn TenantChannels>>,
    pub limits: LimitsConfig,
    /// Tenant defaults (monthly quota, concurrency per tenant).
    pub tenants: TenantsConfig,
    /// Root of the tenants' agent workspaces.
    pub data_dir: PathBuf,
    pub pricing: Vec<PricingEntry>,
    /// The model and effort of runs without a tenant key
    /// (platform-fixed-model D2); `Some` in production. `None` (tests that
    /// predate it): platform runs keep the agent's model.
    pub platform_model: Option<PlatformModel>,
    /// Becomes `true` when runs in progress must be cancelled.
    pub cancel_runs: watch::Receiver<bool>,
    pub clock: Arc<dyn Clock>,
    pub http: reqwest::Client,
    /// The shared LINE official account ([`crate::line::start_line`]);
    /// `None`: LINE is off (`line` channels are not supported).
    pub line: Option<Arc<LineService>>,
    /// Context editing of Claude-family model calls
    /// (`[model_provider.context_editing]`, context-editing D1); `None`:
    /// off.
    pub context_editing: Option<agents_model::ContextEditing>,
    /// Background compaction of long conversations
    /// (`[model_provider.compaction]`, conversation-compaction D8); `None`
    /// or `enabled = false`: off (stored summaries are not used either).
    pub compaction: Option<agents_core::config::CompactionConfig>,
}

/// The assembled platform.
pub struct Assembly {
    /// The one agent directory shared by the runner, the scheduler, the
    /// Discord backends and the console.
    pub directory: Arc<AgentDirectory>,
    pub runner: Arc<AgentRunner>,
    pub chat: Arc<ChatHandler>,
    pub scheduler: Scheduler,
    /// Per-tenant services of the bot connections.
    pub services: Arc<PlatformServices>,
    /// One gateway connection per tenant (`None` without [`BotDeps`]).
    pub bots: Option<BotSupervisor>,
    pub bots_task: Option<JoinHandle<()>>,
    /// Dispatches console changes and polled `tenant_events`.
    pub events: Arc<TenantEventHub>,
    /// Schedule proposal cards: posts new proposals' cards and shows
    /// decisions from the console and expiry in Discord.
    pub proposal_cards: Arc<ProposalCards>,
    /// Skill change notices: a direct message to the tenant's other owners
    /// after a skill was changed in chat (skill-direct-apply D6).
    pub skill_notifier: Arc<SkillNotifier>,
    /// The console's "Google services" tab (`None` without Google Drive and
    /// Google Calendar; connectors-to-console D1).
    pub google: Option<Arc<dyn agents_web::console::GoogleConnectors>>,
    /// The shared LINE official account, when it runs.
    pub line: Option<Arc<LineService>>,
    /// The outbound channels of every tenant (Discord and LINE); the
    /// process attaches the gateway-free Discord clients with
    /// [`BotChannels::attach_apis`].
    pub bot_channels: Arc<BotChannels>,
    /// The console chat (console-webchat): the Chat page's runtime, whose
    /// live streams end when `console_streams` becomes `true`.
    pub console_chat: Arc<crate::console_chat::ConsoleRuntimeChat>,
    pub console_streams: watch::Sender<bool>,
}

impl Assembly {
    /// Sets the console's base URL (`public_url`) linked from chat and
    /// proposal notices (e.g. the LINE page of a workspace).
    pub fn set_console_url(&self, url: &str) {
        self.chat.set_console_url(url);
        self.proposal_cards.set_console_url(url);
        self.skill_notifier.set_console_url(url);
    }
}

/// Finishes workspace deletions a crash interrupted: a tenant left in
/// `deleting` (its data was not deleted after it was marked) is removed
/// from the directory (runs cancelled, files removed) and deleted from the
/// database. Failures are logged and retried at the next start. Only ids
/// are logged.
pub async fn finish_pending_deletions(store: &Store, directory: &AgentDirectory) {
    let tenants = match store.operator().list_tenants().await {
        Ok(tenants) => tenants,
        Err(e) => {
            tracing::warn!(error = %e, "cannot list tenants to finish pending deletions");
            return;
        }
    };
    for tenant in tenants
        .into_iter()
        .filter(|t| t.status == TenantStatus::Deleting)
    {
        directory.remove_tenant(tenant.id).await;
        match store.tenant(tenant.id).delete_tenant().await {
            Ok(_) | Err(StoreError::NotFound(_)) => {
                tracing::info!(tenant = %tenant.id, "finished an interrupted workspace deletion");
            }
            Err(e) => {
                tracing::warn!(tenant = %tenant.id, error = %e, "cannot finish an interrupted workspace deletion; retrying at the next start");
            }
        }
    }
}

/// Closes the run records a previous process left `running`: they are
/// marked `interrupted` (run-cost-trace D2). Called at startup, before any
/// run starts. Failures are logged.
pub async fn close_interrupted_runs(store: &Store) {
    match store.operator().mark_interrupted_runs().await {
        Ok(0) => {}
        Ok(n) => tracing::info!(
            runs = n,
            "marked runs left by the previous process as interrupted"
        ),
        Err(e) => tracing::warn!(error = %e, "cannot mark interrupted runs"),
    }
}

/// Wires the platform exactly as `agentsd run` does: the agent directory
/// loaded from the database, the quota tracker and run limiter, the agent
/// runner (provider, metering, loop, tools, sandbox), the chat handler, the
/// scheduler over all tenants' agents with the real gate, the bot
/// supervisor and the tenant event hub.
pub async fn assemble(deps: AssemblyDeps) -> anyhow::Result<Assembly> {
    // Read first: every event after this one is polled, so a change made
    // while the state below is loaded is never missed.
    let cursor = deps
        .store
        .operator()
        .latest_event_id()
        .await
        .context("cannot read the tenant event log")?;
    let directory = Arc::new(
        AgentDirectory::load(
            deps.store.clone(),
            DirectoryConfig {
                data_dir: deps.data_dir,
                default_resources: deps.limits.resources,
            },
        )
        .await
        .context("cannot load the agents")?,
    );
    let quota = Arc::new(QuotaTracker::new(
        deps.store.clone(),
        u64::try_from(deps.tenants.default_monthly_quota_micros()).unwrap_or(0),
    ));
    let limiter = Arc::new(RunLimiter::new(
        deps.store.clone(),
        deps.limits.max_concurrent_runs,
        deps.tenants.default_max_concurrent_runs as usize,
    ));
    let resolver = deps.resolver;
    let mut agent_loop = AgentLoop::with_resolver(
        resolver.clone(),
        deps.store.clone(),
        Pricing::new(deps.pricing),
        LoopLimits::from_config(&deps.limits),
    );
    if let Some(platform) = deps.platform_model {
        agent_loop = agent_loop.with_platform_model(platform);
    }
    let agent_loop = agent_loop
        // Agents without Drive learn that the platform offers it (`[google]`
        // configured: the Drive tools are wired) — drive-connector-onboarding D3.
        .with_platform_features(agents_agent_loop::PlatformFeatures {
            gdrive: deps.gdrive_tools.is_some(),
            // Likewise for Google Calendar (google-calendar-connector D8).
            gcal: deps.gcal_tools.is_some(),
            // Likewise for GitHub (github-connector).
            github: deps.github_tools.is_some(),
        })
        // Discord renders no Markdown tables (discord-markdown-tables D2);
        // LINE renders no Markdown at all (line-shared-oa D9).
        .with_channel_hints(
            agents_agent_loop::ChannelHints::new()
                .with(
                    agents_channel_discord::KIND,
                    agents_channel_discord::FORMAT_HINT,
                )
                .with(agents_channel_line::KIND, agents_channel_line::FORMAT_HINT)
                // The console renders Markdown (console-webchat D8).
                .with(
                    agents_channel_console::KIND,
                    agents_channel_console::FORMAT_HINT,
                ),
        )
        // The same settings for platform and tenant Claude keys (context-editing D1).
        .with_context_editing(deps.context_editing)
        // Likewise for compaction of long conversations (conversation-compaction D2).
        .with_compaction(deps.compaction);
    // LINE conversations send only their last runs, so more runs finish
    // within the free reply window (line-history-window D3).
    let agent_loop = match &deps.line {
        Some(line) => agent_loop.with_history_window(
            agents_channel_line::KIND,
            usize::try_from(line.history_runs()).unwrap_or(usize::MAX),
        ),
        None => agent_loop,
    };
    // Platform-key images count towards the same monthly quota as runs.
    let image_generation = deps.image_generation.map(|w| {
        Arc::new(ImageGeneration::new(ImageGenerationDeps {
            settings: w.settings,
            platform_key: w.platform_key,
            gdrive: w.gdrive,
            store: deps.store.clone(),
            master_key: w.master_key,
            quota: quota.clone(),
            http: w.http,
        }))
    });
    let runner = AgentRunner::new(RunnerDeps {
        agent_loop,
        store: deps.store.clone(),
        directory: directory.clone(),
        quota: quota.clone(),
        limiter,
        sandbox: deps.sandbox,
        gdrive_tools: deps.gdrive_tools,
        gcal_tools: deps.gcal_tools,
        github_tools: deps.github_tools,
        image_generation,
        sandbox_tools: agents_agent_loop::tools::sandbox_tools(),
        shutdown: deps.cancel_runs,
    });
    finish_pending_deletions(&deps.store, &directory).await;
    close_interrupted_runs(&deps.store).await;
    crate::console_chat::fail_interrupted_console_messages(&deps.store).await;
    if let Err(e) = quota.rebuild().await {
        // Not fatal: tenants' spend is loaded on first use instead.
        tracing::warn!(error = %e, "cannot load this month's spend per tenant");
    }

    let line = deps.line;
    let console_channels = agents_channel_console::ConsoleChannels::new(
        deps.store.clone(),
        Arc::new(agents_channel_console::ChatHub::new()),
    );
    let bot_channels = Arc::new(
        BotChannels::new(deps.store.clone())
            .with_line(line.clone())
            .with_console(console_channels.clone()),
    );
    let channels: Arc<dyn TenantChannels> = deps.channels.unwrap_or_else(|| bot_channels.clone());
    let chat = Arc::new(ChatHandler::new(ChatDeps {
        store: deps.store.clone(),
        runner: runner.clone(),
        channels: channels.clone(),
        http: deps.http,
        attachment_access: line.iter().map(|l| l.attachment_access()).collect(),
        max_attachment_bytes: ChatDeps::DEFAULT_MAX_ATTACHMENT_BYTES,
        images_per_message: deps.limits.images_per_message,
        user_throttle: crate::chat::UserThrottle::from_limits(&deps.limits),
    }));
    // LINE events wait in the service's queue until the handlers exist.
    if let Some(line) = &line {
        line.attach(Arc::new(crate::line::LineHandlers(chat.clone())));
    }
    let scheduler = Scheduler::new(SchedulerDeps {
        store: deps.store.clone(),
        runner: runner.clone(),
        channels: channels.clone(),
        agents: Arc::new(DirectoryAgents(directory.clone())),
        clock: deps.clock,
        gate: Arc::new(PlatformGate {
            store: deps.store.clone(),
            directory: directory.clone(),
            quota,
            resolver,
        }),
        settings: SchedulerSettings::from_limits(&deps.limits),
    });
    // A schedule into a LINE group that is no longer the tenant's is not
    // run (its delivery failure is recorded).
    scheduler.set_delivery_check(Arc::new(crate::line::LineDeliveryCheck {
        store: deps.store.clone(),
    }));
    let services = Arc::new(PlatformServices {
        store: deps.store.clone(),
        directory: directory.clone(),
        chat: chat.clone(),
        scheduler: scheduler.clone(),
    });
    let (bots, bots_task) = match deps.bots {
        Some(b) => {
            let connector = (b.connector)(services.clone());
            // Connection states for the console (inbound-ingress-split D8).
            let report =
                ConnectionReport::new(Arc::new(StoreConnectionStates::new(deps.store.clone())));
            let (supervisor, task) = BotSupervisor::spawn_reporting(
                b.registry,
                connector,
                b.options,
                b.shared,
                Some(report),
            );
            bot_channels.attach(supervisor.clone());
            (Some(supervisor), Some(task))
        }
        None => (None, None),
    };
    // Proposals made in LINE get a text notice instead of a card.
    let proposal_cards = Arc::new(
        ProposalCards::new(scheduler.clone(), directory.clone(), bot_channels.clone())
            .with_line(channels.clone(), deps.store.clone()),
    );
    // Chat runs get the schedule tools; a new proposal's card (with the
    // approve / reject buttons) is posted in its thread by the tenant's bot.
    runner.enable_schedule_tools(ScheduleTooling::new(
        scheduler.clone(),
        proposal_cards.clone(),
    ));
    // Skill changes made in chat are announced to the tenant's other
    // owners by direct message (skill-direct-apply D6).
    let skill_notifier = Arc::new(SkillNotifier::new(
        deps.store.clone(),
        directory.clone(),
        channels.clone(),
    ));
    runner.enable_skill_notices(skill_notifier.clone());
    let events = Arc::new(
        TenantEventHub::new(deps.store, runner.clone(), bots.clone(), cursor)
            .with_line(line.clone()),
    );
    let google: Option<Arc<dyn agents_web::console::GoogleConnectors>> =
        if deps.drive.is_some() || deps.calendar.is_some() {
            Some(Arc::new(crate::google_console::ConsoleGoogle::new(
                deps.drive,
                deps.calendar,
                directory.clone(),
            )))
        } else {
            None
        };
    let (console_streams, console_streams_rx) = watch::channel(false);
    let console_chat = Arc::new(crate::console_chat::ConsoleRuntimeChat::new(
        chat.clone(),
        &console_channels,
        console_streams_rx,
        deps.limits.console_message_max_chars,
    ));
    Ok(Assembly {
        directory,
        runner,
        chat,
        scheduler,
        services,
        bots,
        bots_task,
        events,
        proposal_cards,
        skill_notifier,
        google,
        line,
        bot_channels,
        console_chat,
        console_streams,
    })
}

/// Waits for in-flight chat and scheduled runs (up to `grace`, or until
/// `force` resolves), then cancels the rest, stops the sandbox, waits for the
/// cancelled runs to wind down and removes any container of this instance
/// that is left.
pub async fn drain(
    chat: Arc<ChatHandler>,
    scheduler: Scheduler,
    cancel_runs: &watch::Sender<bool>,
    sandbox: Option<Arc<DockerToolSandbox>>,
    grace: Duration,
    force: impl Future<Output = ()>,
) {
    chat.stop_accepting();
    let pending = chat.in_flight();
    if pending > 0 {
        tracing::info!(
            messages = pending,
            "waiting up to {}s for runs in progress",
            grace.as_secs()
        );
    }
    // A spawned task, so that giving up on the wait never drops the runs.
    let mut idle = tokio::spawn(async move {
        tokio::join!(chat.wait_idle(), scheduler.wait_idle());
    });
    let finished = tokio::select! {
        r = tokio::time::timeout(grace, &mut idle) => r.is_ok(),
        () = force => {
            tracing::warn!("second shutdown signal; not waiting for runs in progress");
            false
        }
    };
    if !finished {
        tracing::warn!("cancelling runs still in progress");
        cancel_runs.send_replace(true);
        if let Some(sandbox) = &sandbox {
            sandbox.shutdown();
        }
        let wait = sandbox
            .as_ref()
            .map_or(Duration::ZERO, |s| s.config().stop_grace)
            + STOP_MARGIN;
        if tokio::time::timeout(wait, &mut idle).await.is_err() {
            tracing::warn!("runs did not stop in time");
        }
    }
    let Some(sandbox) = sandbox else {
        return;
    };
    sandbox.shutdown();
    match sandbox.cleanup_orphans().await {
        Ok(0) => {}
        Ok(n) => tracing::warn!(count = n, "removed tool containers left at shutdown"),
        Err(e) => tracing::warn!(error = %e, "cannot remove tool containers at shutdown"),
    }
}

/// Resolves on SIGINT (Ctrl-C) or SIGTERM.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot listen for SIGTERM");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn wait_true(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

/// What the public listener's address means for security (D5 of
/// security-hardening).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenExposure {
    /// Every address is loopback; `shared_bucket` when no client IP header
    /// is configured, so clients behind a local proxy share one per-IP
    /// rate-limit bucket.
    Loopback { shared_bucket: bool },
    /// A non-loopback address with `allow_public_listen = true`.
    PublicAllowed,
    /// A non-loopback address without `allow_public_listen`: refuse to start.
    PublicRefused,
}

/// Classifies the resolved addresses of `[server] listen`.
pub fn listen_exposure(
    addrs: &[std::net::SocketAddr],
    allow_public_listen: bool,
    client_ip_header: Option<&str>,
) -> ListenExposure {
    if addrs.iter().all(|a| a.ip().is_loopback()) && !addrs.is_empty() {
        ListenExposure::Loopback {
            shared_bucket: client_ip_header.is_none(),
        }
    } else if allow_public_listen {
        ListenExposure::PublicAllowed
    } else {
        ListenExposure::PublicRefused
    }
}

/// Refuses a non-loopback `[server] listen` unless `allow_public_listen` is
/// set (then warns), and warns when a loopback listener has no
/// `client_ip_header`. Runs before anything is bound.
pub async fn check_listen_address(
    server: &agents_core::config::ServerConfig,
) -> anyhow::Result<()> {
    check_listen("[server]", &server.listen, server).await
}

/// [`check_listen_address`] for the listener `section` (e.g. `[ingress]`)
/// bound to `listen`; `[server] allow_public_listen` and `client_ip_header`
/// apply to every listener of the platform (inbound-ingress-split D11).
pub async fn check_listen(
    section: &str,
    listen: &str,
    server: &agents_core::config::ServerConfig,
) -> anyhow::Result<()> {
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host(listen)
        .await
        .with_context(|| format!("{section} listen = {listen:?} cannot be resolved"))?
        .collect();
    if addrs.is_empty() {
        anyhow::bail!("{section} listen = {listen:?} resolves to no address");
    }
    match listen_exposure(
        &addrs,
        server.allow_public_listen,
        server.client_ip_header.as_deref(),
    ) {
        ListenExposure::Loopback { shared_bucket } => {
            if shared_bucket {
                tracing::warn!(
                    listen,
                    "[server] client_ip_header is not set: behind a local reverse proxy or tunnel every client shares one rate-limit bucket and the security log records the proxy's address"
                );
            }
            Ok(())
        }
        ListenExposure::PublicAllowed => {
            tracing::warn!(
                listen,
                "the web listener is bound to a non-loopback address (allow_public_listen = true); make sure only a reverse proxy or tunnel can reach it"
            );
            Ok(())
        }
        ListenExposure::PublicRefused => anyhow::bail!(
            "{section} listen = {listen:?} is not a loopback address: put the platform behind a reverse proxy or tunnel and listen on 127.0.0.1, or set `[server] allow_public_listen = true` to bind it anyway"
        ),
    }
}

/// Loads and fully validates the configuration and the environment, and
/// builds the platform model providers. Nothing is created on disk.
pub async fn startup_checks(config_path: &Path) -> anyhow::Result<(Config, Secrets, ProviderSet)> {
    let config = Config::load(config_path)?;
    let secrets = check_config(&config).await?;
    let providers = check_model_credentials(&config).await?;
    Ok((config, secrets, providers))
}

/// The configuration part of [`startup_checks`] (shared with `agentsd
/// preflight`): the listen address, the secrets in the environment and the
/// master key's format, the platform model and the image generation key.
/// Returns the secrets. Creates nothing and calls no outside service.
pub async fn check_config(config: &Config) -> anyhow::Result<Secrets> {
    check_listen_address(&config.server).await?;
    if config.testing.cli_sessions {
        // staging-e2e-session: fine on staging, never in production.
        tracing::warn!(
            "[testing] cli_sessions is on: `agentsd testing` can issue console sessions for test accounts; never enable this in production"
        );
    }
    let secrets = Secrets::from_env(config)?;
    MasterKey::from_base64(&secrets.master_key)
        .with_context(|| format!("invalid {}", Secrets::MASTER_KEY))?;
    check_platform_model(config)?;
    if std::env::var_os("OPENAI_API_KEY").is_some_and(|v| !v.is_empty()) {
        // platform-fixed-model D3: not an error, so a leftover variable does
        // not stop the start.
        tracing::warn!(
            "OPENAI_API_KEY is set but no longer used: OpenAI models are only \
             available with a workspace's own key"
        );
    }
    // image-generation D1: `platform = true` without the key stops the start.
    image_platform_key(config)?;
    Ok(secrets)
}

/// The model credential part of [`startup_checks`] (shared with `agentsd
/// preflight`): the provider's credentials from the environment and the
/// platform providers built from them (Bedrock SigV4 resolves the AWS
/// credential chain once).
pub async fn check_model_credentials(config: &Config) -> anyhow::Result<ProviderSet> {
    let provider_secrets = provider_secrets(config)?;
    build_platform_providers(config, provider_secrets).await
}

/// Opens the store in `data_dir`, applies pending migrations and the
/// one-time billing upgrade (billing-accounts D9; shared with `agentsd
/// preflight`, so a preflight against a copy of the production database
/// exercises it). A failed upgrade rolls back and stops the startup.
pub async fn open_store(config: &Config) -> anyhow::Result<Store> {
    let store = Store::open(config.database_path())
        .await
        .with_context(|| format!("cannot open {}", config.database_path().display()))?;
    let default_quota = u64::try_from(config.tenants.default_monthly_quota_micros()).unwrap_or(0);
    let report = store
        .billing()
        .upgrade(default_quota, chrono::Utc::now())
        .await
        .context("the billing accounts upgrade failed")?;
    if report.ran {
        tracing::info!(
            accounts = report.accounts_created,
            tenants = report.tenants_assigned,
            ledger_rows = report.ledger_rows_copied,
            "billing accounts upgrade done"
        );
    }
    Ok(store)
}

/// The model catalog for the console; only the platform model carries a
/// price (platform-fixed-model D1). Which models a tenant may use is
/// computed per request from this, the platform model and the tenant's keys.
pub fn console_models(config: &Config) -> Vec<ModelOption> {
    let catalog: Vec<(&str, WebFamily)> = agents_model::MODELS
        .iter()
        .map(|m| {
            let family = match m.family {
                agents_model::ModelFamily::Claude => WebFamily::Claude,
                agents_model::ModelFamily::OpenAi => WebFamily::OpenAi,
            };
            (m.id, family)
        })
        .collect();
    let platform = [(config.model_provider.kind, WebFamily::Claude)];
    available_models(&catalog, &config.platform_pricing(), &platform)
}

/// Checks tenant model keys with their provider
/// (`agents_model::validate_key`) for the console.
#[derive(Debug, Clone, Default)]
pub struct ModelKeyChecker {
    endpoints: agents_model::KeyCheckEndpoints,
}

impl ModelKeyChecker {
    /// Uses `endpoints` instead of the providers' public APIs (tests).
    pub fn with_endpoints(endpoints: agents_model::KeyCheckEndpoints) -> Self {
        Self { endpoints }
    }
}

#[async_trait::async_trait]
impl ModelKeyValidator for ModelKeyChecker {
    async fn validate(&self, provider: agents_store::KeyProvider, key: &str) -> KeyValidation {
        let kind = match provider {
            agents_store::KeyProvider::Anthropic => agents_model::ProviderKind::Anthropic,
            agents_store::KeyProvider::OpenAi => agents_model::ProviderKind::OpenAi,
        };
        match agents_model::validate_key(kind, key, &self.endpoints).await {
            agents_model::KeyCheck::Valid => KeyValidation::Valid,
            agents_model::KeyCheck::Invalid(r) => KeyValidation::Invalid(r),
            agents_model::KeyCheck::Unavailable(r) => KeyValidation::Unavailable(r),
        }
    }
}

/// The platform shared bot (shared-discord-bot D8) from `[shared_bot]` and
/// `DISCORD_BOT_TOKEN` (`settings`), or `None` with the reason logged:
/// not configured, no `[console]` (the shared bot is the console's Discord
/// application), or that application is already registered as a tenant's
/// own bot (one bot cannot serve both). The supervisor still checks the
/// token's application with Discord before connecting. The token is never
/// logged.
pub async fn build_shared_bot(
    config: &Config,
    settings: Option<agents_core::config::SharedBotSettings>,
    store: &Store,
) -> Option<SharedBot> {
    let settings = settings?;
    let Some(console) = config.console.as_ref() else {
        tracing::error!(
            "[shared_bot] needs [console]: the shared bot is the console's Discord application; the shared bot is disabled"
        );
        return None;
    };
    match tenant_with_application(store, &console.client_id).await {
        Ok(None) => {}
        Ok(Some(tenant)) => {
            tracing::error!(
                tenant_id = %tenant,
                "the console's Discord application is registered as this tenant's own bot; the shared bot is disabled"
            );
            return None;
        }
        Err(e) => {
            tracing::error!(error = %e, "cannot check the tenants' bots; the shared bot is disabled");
            return None;
        }
    }
    let resolver: Arc<dyn TenantResolver> = Arc::new(StoreResolver::new(store.operator()));
    Some(SharedBot {
        token: SecretString::new(settings.token()),
        application_id: console.client_id.clone(),
        applications: Arc::new(DiscordRest::new()),
        claims: Arc::new(StoreSharedClaims::new(store.clone())),
        resolver,
    })
}

/// A tenant whose own bot belongs to Discord application `application_id`.
async fn tenant_with_application(
    store: &Store,
    application_id: &str,
) -> Result<Option<agents_core::TenantId>, StoreError> {
    for tenant in store.operator().list_tenants().await? {
        if let Some(bot) = store.tenant(tenant.id).bot().await?
            && bot.application_id == application_id
        {
            return Ok(Some(tenant.id));
        }
    }
    Ok(None)
}

/// What the console shows about the running process ([`console_deps`]):
/// bots, tenant events, the sandbox egress.
pub(crate) struct ConsoleRuntime {
    /// The connection states the ingress reported (inbound-ingress-split
    /// D8).
    pub(crate) status: Arc<dyn agents_web::console::BotStatusSource>,
    /// Whether the platform shared bot is configured.
    pub(crate) shared_bot: bool,
    pub(crate) events: Arc<TenantEventHub>,
    pub(crate) egress: Arc<dyn EgressStatusSource>,
    /// The GitHub connector behind the agent page's "GitHub" tab (`None`
    /// without `[github]`).
    pub(crate) github: Option<Github>,
}

/// The console's dependencies, sharing the assembled directory, the bot
/// status and the event hub.
pub(crate) fn console_deps(
    config: &Config,
    secrets: &Secrets,
    store: &Store,
    key: &MasterKey,
    assembly: &Assembly,
    bots: ConsoleRuntime,
    security_log: &agents_store::SecurityLog,
) -> Option<ConsoleDeps> {
    let console = config.console.as_ref()?;
    // Checked by `Secrets::from_env` when `[console]` is configured.
    let client_secret = secrets.discord_client_secret.clone()?;
    // With the shared bot configured, its application (the console's) can
    // never be registered as a tenant's own bot (shared-discord-bot D6).
    let shared_application = bots.shared_bot.then(|| console.client_id.clone());
    let registrar =
        BotRegistrar::new(store.clone(), key.clone()).with_shared_application(shared_application);
    Some(ConsoleDeps {
        store: store.clone(),
        public_url: config.public_url.clone(),
        oauth: DiscordOAuth::new(console.client_id.clone(), SecretString::new(client_secret)),
        line_login: agents_core::config::LineLoginSettings::from_env(config).map(|ll| {
            agents_web::console::LineLogin::new(
                ll.channel_id.clone(),
                SecretString::new(ll.channel_secret()),
            )
        }),
        support_url: console.support_url.clone(),
        tenants: config.tenants.clone(),
        models: console_models(config),
        platform: config.platform_model(),
        master_key: key.clone(),
        key_validator: Arc::new(ModelKeyChecker::default()),
        gdrive_enabled: config.google.is_some(),
        gcal_enabled: config.google.as_ref().is_some_and(|g| g.calendar),
        github: bots.github.clone().map(|g| {
            Arc::new(crate::github_console::ConsoleGithub::new(
                g,
                store.clone(),
                assembly.directory.clone(),
            )) as Arc<dyn agents_web::console::GithubConsole>
        }),
        image_platform_key: config.image_generation.as_ref().is_some_and(|c| c.platform),
        google: assembly.google.clone(),
        line: assembly.line.clone().map(|l| {
            Arc::new(crate::line::ConsoleLine(l)) as Arc<dyn agents_web::console::LineConsole>
        }),
        directory: assembly.directory.clone(),
        bot_status: bots.status,
        registrar: Arc::new(registrar),
        events: bots.events,
        clock: Arc::new(agents_web::console::SystemClock),
        egress: bots.egress,
        scheduler: assembly.scheduler.clone(),
        rate_limits: config.rate_limits.clone(),
        security_log: Some(security_log.clone()),
        testing_sessions: config.testing.cli_sessions,
        chat: Some(assembly.console_chat.clone() as Arc<dyn agents_web::console::ConsoleChat>),
    })
}

/// The Google connectors the platform runs: Drive whenever `[google]` is
/// configured, Calendar only when it also has `calendar = true`
/// (google-calendar-connector D7).
pub struct GoogleConnectors {
    pub gdrive: Option<Gdrive>,
    pub gcal: Option<Gcal>,
    /// The GitHub connector, whenever `[github]` is configured
    /// (github-connector D8).
    pub github: Option<Github>,
}

impl GoogleConnectors {
    pub fn from_config(config: &Config, secrets: &Secrets, store: &Store) -> anyhow::Result<Self> {
        let gdrive = GdriveSettings::from_config(config, secrets)?
            .map(|settings| Gdrive::new(settings, store.clone()))
            .transpose()?;
        let gcal = GcalSettings::from_config(config, secrets)?
            .map(|settings| Gcal::new(settings, store.clone()))
            .transpose()?;
        let github_secrets = agents_core::config::GithubSecrets::from_env(config)?;
        let github = GithubSettings::from_config(config, secrets, github_secrets.as_ref())?
            .map(|settings| {
                // Temporary bare repositories of git transfers.
                let git = HostGitConfig::new(config.data_dir.join("tmp").join("github"));
                Github::new(settings, store.clone(), git)
            })
            .transpose()?;
        Ok(Self {
            gdrive,
            gcal,
            github,
        })
    }

    /// Record Google connections made through the connectors' OAuth
    /// callbacks into `log` (security-hardening D6).
    pub fn set_security_log(&self, log: &agents_store::SecurityLog) {
        if let Some(g) = &self.gdrive {
            g.set_security_log(log.clone());
        }
        if let Some(g) = &self.gcal {
            g.set_security_log(log.clone());
        }
        if let Some(g) = &self.github {
            g.set_security_log(log.clone());
        }
    }

    /// A public router with the routes of the configured connectors.
    pub fn public_router(&self) -> PublicRouter {
        let mut public = PublicRouter::new();
        if let Some(g) = &self.gdrive {
            public = public.merge(g.router());
        }
        if let Some(g) = &self.gcal {
            public = public.merge(g.router());
        }
        if let Some(g) = &self.github {
            public = public.merge(g.router());
        }
        public
    }
}

/// Binds the web listener on `listen` with `public` plus the console
/// (`console`, from [`console_deps`]; `None` warns that the console is
/// off). Shared by `run` and `agentsd preflight --serve`.
pub(crate) async fn bind_web(
    config: &Config,
    mut public: PublicRouter,
    console: Option<ConsoleDeps>,
    security_log: &agents_store::SecurityLog,
    listen: &str,
) -> anyhow::Result<WebServer> {
    match console {
        Some(deps) => public = public.merge(agents_web::console::router(deps)),
        None => tracing::warn!(
            "no [console] section: the web console is disabled and tenants cannot sign in"
        ),
    }
    // security-hardening 3.3: sign-in and the Google connect / callback /
    // Picker routes are limited per client IP.
    let web_settings = WebSettings {
        unauth_prefixes: vec![
            "/console/login".to_owned(),
            "/console/auth/".to_owned(),
            "/drive/".to_owned(),
            "/calendar/".to_owned(),
        ],
        security_log: Some(security_log.clone()),
        ..WebSettings::from_config(&config.server, &config.rate_limits)
    };
    let web = WebServer::bind(listen, public, web_settings).await?;
    tracing::info!(public = %web.public_addr()?, "web listener bound");
    Ok(web)
}

/// Adds `POST /webhooks/line` to `public` while LINE runs (`line` is
/// `Some`); without LINE the route does not exist (404). Saved events wake
/// nobody (the consumer polls).
pub fn with_line_webhook(public: PublicRouter, line: Option<&LineService>) -> PublicRouter {
    with_line_webhook_waking(public, line, None)
}

/// [`with_line_webhook`] that notifies `wake` after new events are saved
/// (embedded mode: the consumer of this process).
pub fn with_line_webhook_waking(
    public: PublicRouter,
    line: Option<&LineService>,
    wake: Option<Arc<Notify>>,
) -> PublicRouter {
    match line {
        Some(line) => public.merge(line.webhook_router_with_wake(wake)),
        None => public,
    }
}

/// The worker's id in the inbound queue's claims: `<hostname>:<pid>`.
pub fn worker_id() -> String {
    let host = std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|h| !h.is_empty()))
        .unwrap_or_else(|| "agentsd".to_owned());
    format!("{host}:{}", std::process::id())
}

/// The consumer's dispatchers (inbound-ingress-split D5): Discord events go
/// to `discord`, LINE events to the LINE service while it runs (without
/// it, saved LINE events are skipped as having no dispatcher).
pub fn inbound_dispatchers(
    discord: Arc<dyn InboundDispatch>,
    line: Option<&LineService>,
) -> HashMap<InboundSource, Arc<dyn InboundDispatch>> {
    let mut dispatchers = HashMap::from([(InboundSource::Discord, discord)]);
    if let Some(line) = line {
        dispatchers.insert(InboundSource::Line, line.dispatcher());
    }
    dispatchers
}

/// The worker's Discord caches: the REST clients and the dispatcher's
/// tenant states, dropped on the tenant's bot, status and guild events.
pub struct DiscordCaches {
    pub apis: Arc<DiscordApis>,
    pub dispatch: Arc<DiscordDispatch>,
}

#[async_trait::async_trait]
impl OutboundCaches for DiscordCaches {
    async fn invalidate(&self, tenant: agents_core::TenantId) {
        self.apis.invalidate(tenant).await;
        self.dispatch.invalidate_tenant(tenant);
    }
}

/// The console's "leave an unclaimed guild" over the shared bot's REST
/// client (inbound-ingress-split D8).
struct ApisLeaver(Arc<DiscordApis>);

#[async_trait::async_trait]
impl SharedGuildLeaver for ApisLeaver {
    async fn leave_if_unclaimed(&self, guild_id: &str) {
        self.0.leave_if_unclaimed(guild_id).await;
    }
}

/// Lists the tenants' bots for [`DiscordApis`]: retried a few times (the
/// database may be busy at startup), then the start fails.
async fn refresh_apis(apis: &DiscordApis) -> anyhow::Result<()> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match apis.refresh_all().await {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 3 => {
                tracing::warn!(error = %e, attempt, "cannot list the tenants' bots; trying again");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(e) => return Err(anyhow::anyhow!("cannot list the tenants' bots: {e}")),
        }
    }
}

/// Lets messages the consumer handed off just before it stopped reach the
/// chat handler (and count as in flight) before it stops accepting.
pub const HANDOFF_SETTLE: Duration = Duration::from_millis(200);

/// Stops the worker's intake (inbound-ingress-split 6.6): the consumer
/// claims nothing more and the dispatches it claimed finish (`consumer` is
/// its task, stopped through `stop`); then `chat` stops accepting. Events
/// saved from now on stay pending in the queue for the next start, and
/// nothing is sent for them.
pub async fn stop_intake(stop: &watch::Sender<bool>, consumer: JoinHandle<()>, chat: &ChatHandler) {
    let _ = stop.send(true);
    if let Err(e) = consumer.await {
        tracing::error!(error = %e, "the inbound consumer task failed");
    }
    tokio::time::sleep(HANDOFF_SETTLE).await;
    chat.stop_accepting();
}

/// The ingress pieces `agentsd run` starts itself in embedded mode.
struct EmbeddedIngress {
    supervisor: BotSupervisor,
    task: JoinHandle<()>,
    stop_events: watch::Sender<bool>,
    events_task: JoinHandle<()>,
}

/// `agentsd run`.
pub async fn run(config_path: &Path) -> anyhow::Result<()> {
    // 1. Configuration, secrets, model provider.
    let (config, secrets, providers) = startup_checks(config_path).await?;
    tracing::info!(
        provider = %config.model_provider.kind,
        model = %config.model_provider.model,
        effort = ?config.model_provider.effort,
        "platform model provider configured"
    );
    let mode = config.ingress.mode;
    if config.uses_deprecated_line_inbound_keys() {
        tracing::warn!(
            "[line] replay_max_age_secs / event_retention_days are deprecated; move them to [ingress]"
        );
    }
    let key = MasterKey::from_base64(&secrets.master_key)
        .with_context(|| format!("invalid {}", Secrets::MASTER_KEY))?;

    // 2. Directories and store.
    prepare_data_dir(&config.data_dir)
        .with_context(|| format!("cannot prepare data_dir {}", config.data_dir.display()))?;
    converge_data_permissions(&config.data_dir);
    let store = open_store(&config).await?;

    // 3. Sandbox.
    let (docker, sandbox) = connect_sandbox(&config).await?;

    // 4. Google Drive and Google Calendar; image generation (results are
    //    saved to Drive, so only with Drive).
    let google = GoogleConnectors::from_config(&config, &secrets, &store)?;
    let image_generation = image_generation_wiring(
        &config,
        google.gdrive.as_ref().map(Gdrive::connector),
        image_platform_key(&config)?,
        key.clone(),
        agents_model::shared_http_client(),
    );
    match &image_generation {
        Some(w) => tracing::info!(
            model = %w.settings.model,
            platform_key = w.platform_key.is_some(),
            "image generation available"
        ),
        None => tracing::info!("image generation off: the platform has no Google Drive"),
    }

    // The shared LINE official account (stops with `stop_line`).
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .context("cannot build HTTP client")?;
    let (stop_line, line_rx) = watch::channel(false);
    let line = crate::line::start_line(&config, &store, http.clone(), line_rx).await;

    // 5. Directory, runner, chat, scheduler, events; Discord's REST
    //    clients (no gateway, inbound-ingress-split D9).
    let shared_bot = build_shared_bot(
        &config,
        agents_core::config::SharedBotSettings::from_env(&config),
        &store,
    )
    .await;
    let shared_rest = shared_bot.as_ref().map(|b| SharedRestBot {
        token: b.token.clone(),
        resolver: b.resolver.clone(),
        claims: b.claims.clone(),
    });
    let shared_resolver = shared_bot.as_ref().map(|b| b.resolver.clone());
    let apis = Arc::new(DiscordApis::new(
        Arc::new(StoreBotRegistry::new(store.clone(), key.clone())),
        shared_rest,
    ));
    refresh_apis(&apis).await?;
    let (cancel_runs, cancel_rx) = watch::channel(false);
    let assembly = assemble(AssemblyDeps {
        store: store.clone(),
        resolver: tenant_key_resolver(&config, store.clone(), key.clone(), providers),
        sandbox,
        gdrive_tools: google.gdrive.as_ref().map(Gdrive::tools),
        drive: google.gdrive.as_ref().map(Gdrive::service),
        gcal_tools: google.gcal.as_ref().map(Gcal::tools),
        github_tools: google.github.as_ref().map(Github::tools),
        calendar: google.gcal.as_ref().map(Gcal::service),
        image_generation,
        // The gateway runs in the ingress (in-process below in embedded
        // mode); the worker only sends over REST.
        bots: None,
        channels: None,
        limits: config.limits.clone(),
        tenants: config.tenants.clone(),
        data_dir: config.data_dir.clone(),
        pricing: config.platform_pricing(),
        platform_model: Some(config.platform_model()),
        cancel_runs: cancel_rx,
        clock: Arc::new(SystemClock),
        http,
        line,
        context_editing: agents_agent_loop::context_editing_from_config(
            &config.model_provider.context_editing,
        ),
        compaction: Some(config.model_provider.compaction.clone()),
    })
    .await?;
    assembly.set_console_url(config.public_url.as_str());
    assembly.bot_channels.attach_apis(apis.clone());
    // Runs write a trace file under `<data_dir>/runs/` (run-cost-trace D3).
    if config.trace.enabled {
        assembly.runner.enable_run_traces(config.data_dir.clone());
    }
    // Chat runs of agents with Drive can share or unshare the files they
    // created by link (gdrive-share-link D5).
    if let Some(gdrive) = &google.gdrive {
        assembly
            .runner
            .enable_drive_link_sharing(gdrive.connector());
    }
    let run_timeout = Duration::from_secs(config.limits.run_timeout_secs);

    // The worker side of saved events (inbound-ingress-split D5).
    let mut discord = DiscordDispatch::new(
        assembly.services.clone(),
        apis.clone(),
        Arc::new(WebhookReplies::new()),
        Duration::from_secs(config.interaction_replay_max_age_secs()),
    );
    if let Some(resolver) = shared_resolver {
        discord = discord.with_shared(resolver, config.public_url.to_string());
    }
    let discord = Arc::new(discord);
    // Tenant changes: the console's are logged to `tenant_events` (where
    // the ingress reads them, in either mode) and applied to the runner and
    // the outbound caches; the hub's poller applies the rest.
    let cursor = assembly.events.cursor().await;
    let events = Arc::new(
        TenantEventHub::runner_only(store.clone(), assembly.runner.clone(), cursor)
            .with_line(assembly.line.clone())
            .with_outbound(Arc::new(DiscordCaches {
                apis: apis.clone(),
                dispatch: discord.clone(),
            })),
    );
    let wake = (mode == IngressMode::Embedded).then(|| Arc::new(Notify::new()));
    let consumer = InboundConsumer::new(
        store.clone(),
        worker_id(),
        inbound_dispatchers(discord, assembly.line.as_deref()),
        wake.clone(),
        ConsumerSettings::from_config(&config),
    );

    // Embedded mode: the ingress runs in this process, on the same queue
    // and with the same tenant event path as `agentsd ingress`.
    let shared_bot_configured = shared_bot.is_some();
    let embedded = match mode {
        IngressMode::Embedded => {
            let queue = Arc::new(InboundQueue::new(store.clone(), wake.clone()));
            let (supervisor, task) = crate::ingress::start_bots(
                &config,
                &store,
                &key,
                shared_bot,
                queue,
                SupervisorOptions::default(),
            );
            let ingress_events = IngressEvents::start(store.clone(), Arc::new(supervisor.clone()))
                .await
                .context("cannot read the tenant event log")?
                .with_reconcile(Arc::new(supervisor.clone()));
            let (stop_events, rx) = watch::channel(false);
            let events_task = tokio::spawn(ingress_events.run(wait_true(rx)));
            Some(EmbeddedIngress {
                supervisor,
                task,
                stop_events,
                events_task,
            })
        }
        IngressMode::External => None,
    };

    // 6. Web server: console, Drive and Calendar routes; the LINE webhook
    //    only in embedded mode (external: `agentsd ingress` serves it).
    let public = match mode {
        IngressMode::Embedded => {
            with_line_webhook_waking(google.public_router(), assembly.line.as_deref(), wake)
        }
        IngressMode::External => google.public_router(),
    };
    let egress: Arc<dyn EgressStatusSource> = match &docker {
        Some(d) => d.clone(),
        None => Arc::new(FixedEgressStatus::default()),
    };
    let security_log = agents_store::SecurityLog::new(&store);
    google.set_security_log(&security_log);
    // The shared bot's capacity (`[shared_bot] max_guilds`) decides when
    // the console stops offering the one-click install.
    let max_guilds = config
        .shared_bot
        .as_ref()
        .map_or(agents_core::config::DEFAULT_SHARED_BOT_MAX_GUILDS, |s| {
            s.max_guilds
        });
    let bot_status = Arc::new(
        StoreBotStatus::new(
            store.clone(),
            Arc::new(agents_web::console::SystemClock),
            shared_bot_configured.then_some(max_guilds),
        )
        .with_leaver(Arc::new(ApisLeaver(apis.clone()))),
    );
    if let Err(e) = bot_status.refresh().await {
        tracing::warn!(error = %e, "cannot read the bot connection states");
    }
    let console = console_deps(
        &config,
        &secrets,
        &store,
        &key,
        &assembly,
        ConsoleRuntime {
            status: bot_status.clone(),
            shared_bot: shared_bot_configured,
            events: events.clone(),
            egress,
            github: google.github.clone(),
        },
        &security_log,
    );
    let web = bind_web(
        &config,
        public,
        console,
        &security_log,
        config.server.listen.as_str(),
    )
    .await?;

    // 7. Run everything.
    let Assembly {
        runner,
        chat,
        scheduler,
        proposal_cards,
        console_streams,
        ..
    } = assembly;
    // Subscribed before the scheduler starts, so no decision is missed.
    let proposal_events = scheduler.proposal_events();
    let (stop_scheduler, scheduler_rx) = watch::channel(false);
    let (stop_web, web_rx) = watch::channel(false);
    let (stop_events, events_rx) = watch::channel(false);
    let mut web_task = tokio::spawn(web.run(wait_true(web_rx)));
    let scheduler_task = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.run(wait_true(scheduler_rx)).await }
    });
    let events_task = tokio::spawn(events.run_poller(wait_true(events_rx)));
    let (stop_status, status_rx) = watch::channel(false);
    let status_task = tokio::spawn(bot_status.run(wait_true(status_rx)));
    let (stop_consumer, consumer_rx) = watch::channel(false);
    let consumer_task = tokio::spawn(consumer.run(consumer_rx));
    let (stop_cards, cards_rx) = watch::channel(false);
    let cards_task = tokio::spawn(proposal_cards.run(proposal_events, wait_true(cards_rx)));
    let (stop_sweep, sweep_rx) = watch::channel(false);
    let sweep_task = tokio::spawn(run_orphan_sweep(
        runner,
        SweepSettings::from_config(&config.sandbox),
        wait_true(sweep_rx),
    ));
    let (stop_prune, prune_rx) = watch::channel(false);
    let prune_task = tokio::spawn(run_audit_prune(
        store.clone(),
        Arc::new(SystemClock),
        AuditPruneSettings::from_config(&config.security),
        wait_true(prune_rx),
    ));
    // Prunes traces also while `[trace] enabled = false`: files written
    // before still expire.
    let (stop_trace_prune, trace_prune_rx) = watch::channel(false);
    let trace_prune_task = tokio::spawn(run_trace_prune(
        config.data_dir.clone(),
        Arc::new(SystemClock),
        TracePruneSettings::from_config(&config.trace),
        wait_true(trace_prune_rx),
    ));
    let mut embedded = embedded;
    tracing::info!(
        ingress_mode = match mode {
            IngressMode::Embedded => "embedded",
            IngressMode::External => "external",
        },
        "agentsd is running"
    );

    let mut web_done = false;
    // Why the platform stops when nobody asked it to. A failed component
    // makes `run` return an error after the graceful shutdown, so the process
    // exits non-zero and a supervisor's on-failure restart policy applies;
    // a shutdown signal is a clean exit.
    let failure: Option<&'static str> = tokio::select! {
        () = shutdown_signal() => {
            tracing::info!("shutdown requested");
            None
        }
        res = async {
            match embedded.as_mut() {
                Some(e) => (&mut e.task).await,
                None => std::future::pending().await,
            }
        } => {
            if let Err(e) = res {
                tracing::error!(error = %e, "the bot supervisor task failed");
            } else {
                tracing::error!("the bot supervisor stopped");
            }
            tracing::info!("shutting down");
            Some("the bot supervisor stopped unexpectedly")
        }
        res = &mut web_task => {
            web_done = true;
            match res {
                Ok(Ok(())) => tracing::error!("the web server stopped"),
                Ok(Err(e)) => tracing::error!(error = %e, "the web server failed"),
                Err(e) => tracing::error!(error = %e, "the web server task failed"),
            }
            tracing::info!("shutting down");
            Some("the web server stopped unexpectedly")
        }
    };

    // Stop claiming saved events first (claimed ones finish; the rest stay
    // pending), then stop taking work, let runs finish, stop the sandbox,
    // then the bots.
    stop_intake(&stop_consumer, consumer_task, &chat).await;
    let _ = stop_scheduler.send(true);
    let _ = scheduler_task.await;
    let _ = stop_events.send(true);
    let _ = events_task.await;
    let _ = stop_cards.send(true);
    let _ = cards_task.await;
    // `drain` removes every container of the instance at the end anyway.
    let _ = stop_sweep.send(true);
    let _ = sweep_task.await;
    let _ = stop_prune.send(true);
    let _ = prune_task.await;
    let _ = stop_trace_prune.send(true);
    let _ = trace_prune_task.await;
    // The LINE service's background tasks stop; runs already handed to the
    // chat path drain below.
    let _ = stop_line.send(true);
    drain(
        chat,
        scheduler,
        &cancel_runs,
        docker,
        run_timeout,
        shutdown_signal(),
    )
    .await;
    // Embedded mode: the bots kept saving events during the drain; those
    // stay pending. Now their connections close (rows marked offline).
    if let Some(e) = embedded {
        let _ = e.stop_events.send(true);
        let _ = e.events_task.await;
        e.supervisor.stop().await;
        e.task.abort();
    }
    let _ = stop_status.send(true);
    let _ = status_task.await;
    // Until here the embedded webhook still saved incoming LINE events (and
    // answered 200); the next start handles them.
    // The console chat's live streams end first, so the web listener can
    // close (browsers reconnect after the restart).
    let _ = console_streams.send(true);
    let _ = stop_web.send(true);
    if !web_done && tokio::time::timeout(WEB_DRAIN, web_task).await.is_err() {
        tracing::warn!("web listeners did not close in time");
    }
    tracing::info!("agentsd stopped");
    match failure {
        Some(reason) => anyhow::bail!("{reason}; see the log above"),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addrs(list: &[&str]) -> Vec<std::net::SocketAddr> {
        list.iter().map(|s| s.parse().unwrap()).collect()
    }

    #[test]
    fn listen_exposure_refuses_public_addresses_unless_allowed() {
        for public in [
            "0.0.0.0:8080",
            "[::]:8080",
            "203.0.113.7:8080",
            "192.168.1.2:80",
        ] {
            let a = addrs(&[public]);
            assert_eq!(
                listen_exposure(&a, false, None),
                ListenExposure::PublicRefused,
                "{public}"
            );
            assert_eq!(
                listen_exposure(&a, true, None),
                ListenExposure::PublicAllowed,
                "{public}"
            );
        }
        // One public address among loopback ones is enough to refuse.
        assert_eq!(
            listen_exposure(&addrs(&["127.0.0.1:80", "0.0.0.0:80"]), false, None),
            ListenExposure::PublicRefused
        );
        assert_eq!(
            listen_exposure(&[], false, None),
            ListenExposure::PublicRefused
        );
    }

    #[test]
    fn listen_exposure_flags_a_shared_bucket_without_client_ip_header() {
        for lo in ["127.0.0.1:8080", "[::1]:8080", "127.0.0.2:8080"] {
            let a = addrs(&[lo]);
            assert_eq!(
                listen_exposure(&a, false, None),
                ListenExposure::Loopback {
                    shared_bucket: true
                },
                "{lo}"
            );
            assert_eq!(
                listen_exposure(&a, false, Some("CF-Connecting-IP")),
                ListenExposure::Loopback {
                    shared_bucket: false
                },
                "{lo}"
            );
            // The flag changes nothing for a loopback address.
            assert_eq!(
                listen_exposure(&a, true, Some("X-Real-IP")),
                ListenExposure::Loopback {
                    shared_bucket: false
                }
            );
        }
    }

    fn server(listen: &str, allow: bool) -> agents_core::config::ServerConfig {
        agents_core::config::ServerConfig {
            listen: listen.to_owned(),
            allow_public_listen: allow,
            client_ip_header: Some("CF-Connecting-IP".to_owned()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn check_listen_address_resolves_and_applies_the_policy() {
        check_listen_address(&server("127.0.0.1:8080", false))
            .await
            .unwrap();
        check_listen_address(&server("[::1]:8080", false))
            .await
            .unwrap();
        check_listen_address(&server("localhost:8080", false))
            .await
            .unwrap();
        check_listen_address(&server("0.0.0.0:8080", true))
            .await
            .unwrap();
        for public in ["0.0.0.0:8080", "[::]:8080", "203.0.113.7:8080"] {
            let err = check_listen_address(&server(public, false))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("reverse proxy"), "{err}");
            assert!(err.contains("allow_public_listen = true"), "{err}");
        }
        assert!(
            check_listen_address(&server("no port", false))
                .await
                .is_err()
        );
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn missing_runsc_refuses_to_start() {
        for registered in [names(&["io.containerd.runc.v2", "runc"]), names(&[])] {
            let err = check_runtime(ContainerRuntime::Runsc, &registered)
                .unwrap_err()
                .to_string();
            assert!(err.contains("\"runsc\""), "{err}");
            assert!(err.contains("docs/deployment.md"), "{err}");
            assert!(err.contains("安裝 gVisor"), "{err}");
        }
    }

    #[test]
    fn registered_runsc_is_isolated() {
        let registered = names(&["io.containerd.runc.v2", "runc", "runsc"]);
        assert_eq!(
            check_runtime(ContainerRuntime::Runsc, &registered).unwrap(),
            RuntimeCheck::Isolated
        );
    }

    #[test]
    fn runc_is_allowed_with_a_warning() {
        let registered = names(&["io.containerd.runc.v2", "runc"]);
        assert_eq!(
            check_runtime(ContainerRuntime::Runc, &registered).unwrap(),
            RuntimeCheck::Unisolated
        );
        assert!(UNISOLATED_RUNTIME_WARNING.contains("gVisor"));
        assert!(UNISOLATED_RUNTIME_WARNING.contains("multi-tenant production"));
        // Even runc must be registered; there is no implicit fallback.
        let err = check_runtime(ContainerRuntime::Runc, &names(&["runsc"])).unwrap_err();
        assert!(err.to_string().contains("\"runc\""), "{err}");
    }

    /// An unreachable engine cannot be asked; like the other sandbox
    /// checks this is a warning, not a refusal to start.
    #[tokio::test]
    async fn unreachable_engine_is_only_a_warning() {
        let docker = bollard::Docker::connect_with_http(
            "http://127.0.0.1:1",
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let sandbox = DockerToolSandbox::with_client(docker, SandboxConfig::new("img", "/tmp"));
        assert!(sandbox.registered_runtimes().await.is_err());
        verify_sandbox_runtime(&sandbox, ContainerRuntime::Runsc)
            .await
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn data_dir_is_created_private_and_existing_dirs_are_kept() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a").join("data");
        prepare_data_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        // An existing, too-open directory is kept as is (only a warning).
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("keep"), "x").unwrap();
        prepare_data_dir(&dir).unwrap();
        assert!(dir.join("keep").exists());

        let file = root.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(prepare_data_dir(&file).is_err());
    }

    /// gvisor-sandbox 3.3 at startup: old `0777` workspaces become `0700`,
    /// a symlink planted in the layout does not change its target, and the
    /// probe file used to find the platform user is not left behind.
    #[test]
    fn startup_converges_tenant_dirs_without_following_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        prepare_data_dir(&data).unwrap();
        let ws = data.join("tenants/t/agents/a/workspace");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::set_permissions(&ws, std::fs::Permissions::from_mode(0o777)).unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o777)).unwrap();
        std::os::unix::fs::symlink(&outside, data.join("tenants/t/agents/b")).unwrap();

        converge_data_permissions(&data);

        for p in ws.ancestors().take(5) {
            assert_eq!(mode(p), 0o700, "{}", p.display());
        }
        assert_eq!(mode(&outside), 0o777);
        let names: Vec<_> = std::fs::read_dir(&data)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["tenants"]);
    }

    const BASE: &str = r#"
data_dir = "data"
public_url = "https://agents.example.com"
[runtime_image]
image = "agents-tools:dev"
[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 1
output_per_mtok_micros = 1
cache_write_per_mtok_micros = 1
cache_read_per_mtok_micros = 1
"#;

    #[tokio::test]
    async fn bedrock_bearer_provider_is_built_from_the_token() {
        let cfg = Config::parse(&BASE.replace(
            "kind = \"anthropic\"",
            "kind = \"bedrock\"\nregion = \"us-east-1\"\nauth = \"bearer\"",
        ))
        .unwrap();
        let provider = build_provider(
            &cfg,
            ProviderSecrets::BedrockBearerToken("SECRET-TOKEN".into()),
        )
        .await
        .unwrap();
        assert_eq!(provider.kind(), agents_model::ProviderKind::Bedrock);
        // Mismatched secrets are a clear error, not a panic.
        let err = build_provider(&cfg, ProviderSecrets::AnthropicApiKey("SECRET-K".into()))
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(!err.contains("SECRET"), "{err}");
    }

    #[tokio::test]
    async fn shared_bot_needs_settings_console_and_an_unused_console_application() {
        use agents_core::config::SharedBotSettings;
        let vars = std::collections::HashMap::from([(
            SharedBotSettings::DISCORD_BOT_TOKEN.to_owned(),
            "shared-token".to_owned(),
        )]);
        let store = Store::open_in_memory().await.unwrap();
        let with = |extra: &str| Config::parse(&format!("{BASE}\n{extra}")).unwrap();

        // Not enabled.
        let cfg = with("");
        let settings = SharedBotSettings::resolve(&cfg, &vars);
        assert!(build_shared_bot(&cfg, settings, &store).await.is_none());

        // Enabled without [console]: off.
        let cfg = with("[shared_bot]\nenabled = true\n");
        let settings = SharedBotSettings::resolve(&cfg, &vars);
        assert!(settings.is_some());
        assert!(build_shared_bot(&cfg, settings, &store).await.is_none());

        // Enabled with [console]: on, for the console's application.
        let cfg = with("[shared_bot]\nenabled = true\n[console]\nclient_id = \"app-console\"\n");
        let bot = build_shared_bot(&cfg, SharedBotSettings::resolve(&cfg, &vars), &store)
            .await
            .expect("shared bot");
        assert_eq!(bot.application_id, "app-console");
        assert_eq!(bot.token.expose(), "shared-token");
        assert!(!format!("{bot:?}").contains("shared-token"));

        // The console application registered as a tenant's own bot: off.
        let t = store.operator().create_tenant("T", "u").await.unwrap().id;
        let key = MasterKey::from_bytes(&[1u8; 32]).unwrap();
        store
            .tenant(t)
            .set_bot(
                &key,
                &agents_store::NewBot {
                    application_id: "app-console".into(),
                    bot_user_id: "b".into(),
                    bot_name: "B".into(),
                    token: SecretString::new("x"),
                },
            )
            .await
            .unwrap();
        assert!(
            build_shared_bot(&cfg, SharedBotSettings::resolve(&cfg, &vars), &store)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn platform_providers_are_claude_only_even_with_the_openai_table() {
        // platform-fixed-model D3: `[model_provider.openai]` only overrides
        // the endpoint of tenant keys; no platform OpenAI provider, no
        // OPENAI_API_KEY.
        for text in [
            BASE.to_owned(),
            format!("{BASE}\n[model_provider.openai]\nbase_url = \"http://127.0.0.1:9\"\n"),
        ] {
            let cfg = Config::parse(&text).unwrap();
            let set = build_platform_providers(
                &cfg,
                ProviderSecrets::AnthropicApiKey("sk-ant-FAKE-0123456789".into()),
            )
            .await
            .unwrap();
            assert!(set.get(agents_model::ModelFamily::OpenAi).is_none());
            assert_eq!(
                set.get(agents_model::ModelFamily::Claude).map(|p| p.kind()),
                Some(agents_model::ProviderKind::Anthropic)
            );
            assert!(!format!("{set:?}").contains("FAKE"));
        }
    }

    #[test]
    fn platform_model_must_be_a_claude_model_the_provider_serves() {
        let cfg = Config::parse(BASE).unwrap();
        check_platform_model(&cfg).unwrap();
        // Unknown model.
        let bad = Config::parse(&BASE.replace("claude-opus-5-5\"", "no-such-model\"")).unwrap();
        assert!(check_platform_model(&bad).is_err());
        // An OpenAI model is never a platform model.
        let bad = Config::parse(&BASE.replace("claude-opus-5-5\"", "gpt-6.1-sol\"")).unwrap();
        let err = check_platform_model(&bad).unwrap_err().to_string();
        assert!(err.contains("Claude"), "{err}");
        // A catalog Claude model of the configured provider is accepted.
        let bedrock = BASE.replace(
            "kind = \"anthropic\"",
            "kind = \"bedrock\"\nregion = \"us-east-1\"",
        );
        let ok = Config::parse(&bedrock.replace("claude-opus-5-5", "claude-sonnet-5")).unwrap();
        check_platform_model(&ok).unwrap();
    }

    #[test]
    fn compaction_model_must_be_a_claude_model_the_provider_serves() {
        let with_summary_model = |base: &str, model: &str| {
            Config::parse(&format!(
                "{base}\n[model_provider.compaction]\nmodel = \"{model}\"\n\
                 [model_provider.compaction.price]\ninput_per_mtok_micros = 1\n\
                 output_per_mtok_micros = 2\ncache_write_per_mtok_micros = 3\n\
                 cache_read_per_mtok_micros = 4\n"
            ))
            .unwrap()
        };
        // Default: no separate summary model.
        check_compaction_model(&Config::parse(BASE).unwrap()).unwrap();
        // Claude Haiku 4.5 is accepted with either Claude provider.
        let bedrock = BASE.replace(
            "kind = \"anthropic\"",
            "kind = \"bedrock\"\nregion = \"us-east-1\"",
        );
        for base in [BASE, bedrock.as_str()] {
            let cfg = with_summary_model(base, "claude-haiku-4-5");
            check_compaction_model(&cfg).unwrap();
            check_platform_model(&cfg).unwrap();
        }
        // Unknown model.
        let err = check_platform_model(&with_summary_model(BASE, "claude-haiku-9"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("model_provider.compaction"), "{err}");
        assert!(err.contains("known models"), "{err}");
        // A non-Claude catalog model.
        let err = check_platform_model(&with_summary_model(BASE, "gpt-6.1-sol"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Claude"), "{err}");
        // A Bedrock id is not a first-party id.
        assert!(
            check_compaction_model(&with_summary_model(BASE, "anthropic.claude-haiku-4-5"))
                .is_err()
        );
    }

    #[tokio::test]
    async fn run_rejects_old_agent_and_discord_blocks_before_touching_anything() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("agents.toml");
        for block in [
            "[[agent]]\nid = \"ops\"\nname = \"Ops\"\ninstructions = \"SECRET-I\"\n",
            "[discord]\nallowed_guilds = [\"SECRET-G\"]\n",
        ] {
            std::fs::write(&path, format!("{BASE}{block}")).unwrap();
            let err = run(&path).await.unwrap_err().to_string();
            assert!(err.contains("web console"), "{err}");
            assert!(!err.contains("SECRET"), "{err}");
            assert!(!root.path().join("data").exists(), "nothing created");
        }
    }

    #[tokio::test]
    async fn pending_deletions_are_finished() {
        let store = Store::open_in_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let gone = store.operator().create_tenant("gone", "u1").await.unwrap();
        let kept = store.operator().create_tenant("kept", "u2").await.unwrap();
        store.operator().mark_deleting(gone.id).await.unwrap();
        let directory = AgentDirectory::load(
            store.clone(),
            DirectoryConfig {
                data_dir: dir.path().to_owned(),
                default_resources: Default::default(),
            },
        )
        .await
        .unwrap();
        finish_pending_deletions(&store, &directory).await;
        assert!(store.operator().tenant(gone.id).await.unwrap().is_none());
        assert!(store.operator().tenant(kept.id).await.unwrap().is_some());
    }

    const IMG_PRICE: &str = "[image_generation.price]\ntext_input_per_mtok_micros = 5000000\n\
        image_input_per_mtok_micros = 8000000\nimage_output_per_mtok_micros = 30000000\n";
    const IMG_KEY: &str = "sk-proj-IMAGEFAKEKEY0123456789abcd";

    fn img_config(section: &str) -> Config {
        Config::parse(&format!("{BASE}{section}")).unwrap()
    }

    fn img_master() -> MasterKey {
        MasterKey::from_bytes(&[3u8; 32]).unwrap()
    }

    async fn img_gdrive(store: &Store) -> Arc<GdriveConnector> {
        Gdrive::new(
            GdriveSettings {
                public_url: url::Url::parse("https://agents.example.com").unwrap(),
                client_id: "cid".into(),
                client_secret: SecretString::new("secret"),
                api_key: "api".into(),
                project_number: "1".into(),
                link_signing_key: SecretString::new("link-key-0123456789abcdef0123456789"),
                master_key: img_master(),
                endpoints: agents_connector_gdrive::GoogleEndpoints::under(
                    &url::Url::parse("http://127.0.0.1:1/").unwrap(),
                ),
                link_ttl: Duration::from_secs(600),
                max_file_bytes: 1024,
                max_read_chars: agents_connector_gdrive::GdriveSettings::DEFAULT_MAX_READ_CHARS,
                http_timeout: Duration::from_secs(5),
            },
            store.clone(),
        )
        .unwrap()
        .connector()
    }

    /// image-generation D1: the platform image key is read only with
    /// `platform = true`, and its absence then stops the start.
    #[test]
    fn image_platform_key_is_required_only_with_platform_true() {
        let present = |_: &str| Some(IMG_KEY.to_owned());
        let missing = |_: &str| None;
        // No section, or a tenant-only section: the variable is ignored.
        for cfg in [
            img_config(""),
            img_config("\n[image_generation]\ntimeout_secs = 60\n"),
        ] {
            assert!(image_platform_key_with(&cfg, present).unwrap().is_none());
            assert!(image_platform_key_with(&cfg, missing).unwrap().is_none());
        }
        let platform = img_config(&format!(
            "\n[image_generation]\nplatform = true\n{IMG_PRICE}"
        ));
        assert_eq!(
            image_platform_key_with(&platform, present)
                .unwrap()
                .as_deref(),
            Some(IMG_KEY)
        );
        let err = image_platform_key_with(&platform, missing)
            .unwrap_err()
            .to_string();
        assert!(err.contains("OPENAI_IMAGE_API_KEY"), "{err}");
        let blank = image_platform_key_with(&platform, |_| Some("  ".into()))
            .unwrap_err()
            .to_string();
        assert!(blank.contains("OPENAI_IMAGE_API_KEY"), "{blank}");
    }

    /// image-generation D6: image generation exists only with the
    /// platform's Google Drive; settings come from `[image_generation]` (or
    /// its defaults) and the `[model_provider.openai]` endpoint override.
    #[tokio::test]
    async fn image_generation_wiring_needs_drive_and_follows_the_config() {
        let store = Store::open_in_memory().await.unwrap();
        let gdrive = img_gdrive(&store).await;
        let http = reqwest::Client::new();

        // No Drive: nothing, whatever the image settings.
        let platform = img_config(&format!(
            "\n[image_generation]\nplatform = true\n{IMG_PRICE}"
        ));
        assert!(
            image_generation_wiring(
                &platform,
                None,
                Some(IMG_KEY.into()),
                img_master(),
                http.clone()
            )
            .is_none()
        );

        // Drive without the section: defaults, tenant keys only.
        let w = image_generation_wiring(
            &img_config(""),
            Some(gdrive.clone()),
            None,
            img_master(),
            http.clone(),
        )
        .unwrap();
        let defaults = ImageGenerationConfig::default();
        assert_eq!(w.settings.model, agents_core::image::DEFAULT_IMAGE_MODEL);
        assert_eq!(
            w.settings.timeout,
            Duration::from_secs(defaults.timeout_secs)
        );
        assert_eq!(w.settings.max_input_images, defaults.max_input_images);
        assert_eq!(
            w.settings.max_input_image_bytes,
            defaults.max_input_image_bytes
        );
        assert!(w.settings.platform_prices.is_none());
        assert!(w.settings.openai_base_url.is_none());
        assert!(w.platform_key.is_none());

        // Platform key: priced; the OpenAI endpoint override applies.
        let text = format!(
            "\n[model_provider.openai]\nbase_url = \"http://127.0.0.1:9\"\n\
             [image_generation]\nplatform = true\nmodel = \"gpt-image-x\"\ntimeout_secs = 42\n{IMG_PRICE}"
        );
        let cfg = img_config(&text);
        let w = image_generation_wiring(
            &cfg,
            Some(gdrive.clone()),
            Some(IMG_KEY.into()),
            img_master(),
            http.clone(),
        )
        .unwrap();
        assert_eq!(w.settings.model, "gpt-image-x");
        assert_eq!(w.settings.timeout, Duration::from_secs(42));
        assert_eq!(
            w.settings.platform_prices,
            cfg.image_generation.as_ref().unwrap().price
        );
        assert!(w.settings.platform_prices.is_some());
        assert_eq!(
            w.settings.openai_base_url.as_deref(),
            Some("http://127.0.0.1:9")
        );
        assert_eq!(w.platform_key.as_deref(), Some(IMG_KEY));

        // Prices are only used with the platform key.
        let w = image_generation_wiring(&cfg, Some(gdrive), None, img_master(), http).unwrap();
        assert!(w.settings.platform_prices.is_none());
    }
}
