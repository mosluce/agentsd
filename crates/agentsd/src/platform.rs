//! Glue between the shared tenant services and the components that need a
//! view of them: outbound channels per tenant ([`BotChannels`]), the
//! scheduler's agents and gate ([`DirectoryAgents`], [`PlatformGate`]) and
//! the per-tenant services of each bot connection ([`PlatformServices`]).

use std::sync::{Arc, OnceLock};

use agents_agent_loop::ProviderResolver;
use agents_channel_discord::{
    Backends, BotSupervisor, DiscordApi, DiscordApis, StoreAccess, StoreAgents, StoreBindings,
    TenantDiscordChannel, TenantServices, TenantServicesFactory,
};
use agents_channel_line::LineService;
use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, MessageRef, OutboundMessage,
    OutboundTarget, RunStatus, TenantChannels,
};
use agents_core::{AgentId, AgentKey, AgentSpec, TenantId, TenantStatus};
use agents_scheduler::{GateDecision, RunGate, ScheduleAgents, Scheduler, SkipReason};
use agents_store::{CredentialSource, Store};
use agents_tenancy::{AgentDirectory, QuotaTracker};
use async_trait::async_trait;

use crate::backends::ScheduleBackend;
use crate::chat::ChatHandler;
use crate::proposals::TenantProposals;

/// Each tenant's Discord channel: its own bot's REST client, or for a
/// `shared` mode tenant the platform shared bot's (confined to the tenant's
/// guilds, with the workspace name in front of scheduled direct messages;
/// shared-discord-bot D7). The clients come from [`DiscordApis`], which
/// needs no gateway connection (inbound-ingress-split D9), attached with
/// [`BotChannels::attach_apis`] (`agentsd run` does). Without them, a
/// [`BotSupervisor`] attached with [`BotChannels::attach`] is used instead:
/// the in-process supervisor of tests that assemble with a fake Discord
/// client (its clients exist only while a bot is connected).
///
/// With the platform's LINE official account running
/// ([`BotChannels::with_line`]), `line` channels are each tenant's
/// [`LineService::channel`]: every send is checked against the tenant (a
/// group it claims, an owner it linked) before LINE is called.
pub struct BotChannels {
    store: Store,
    apis: OnceLock<Arc<DiscordApis>>,
    supervisor: OnceLock<BotSupervisor>,
    line: Option<Arc<LineService>>,
    /// The console channels (console-webchat); always supported once set.
    console: Option<agents_channel_console::ConsoleChannels>,
}

impl BotChannels {
    /// `store` gives the workspace names shown on the shared bot's direct
    /// messages.
    pub fn new(store: Store) -> Self {
        Self {
            store,
            apis: OnceLock::new(),
            supervisor: OnceLock::new(),
            line: None,
            console: None,
        }
    }

    /// Adds the console channels (console-webchat).
    pub fn with_console(mut self, console: agents_channel_console::ConsoleChannels) -> Self {
        self.console = Some(console);
        self
    }

    /// Adds the LINE channels (`None`: LINE is not running, `line` is not
    /// supported).
    pub fn with_line(mut self, line: Option<Arc<LineService>>) -> Self {
        self.line = line;
        self
    }

    /// Sends through `apis` from now on. Later calls are ignored.
    pub fn attach_apis(&self, apis: Arc<DiscordApis>) {
        let _ = self.apis.set(apis);
    }

    /// Sends through the supervisor's connections while no [`DiscordApis`]
    /// is attached. Later calls are ignored.
    pub fn attach(&self, supervisor: BotSupervisor) {
        let _ = self.supervisor.set(supervisor);
    }

    /// REST access for the tenant's outbound messages
    /// ([`DiscordApis::api`]).
    pub fn api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        match self.apis.get() {
            Some(apis) => apis.api(tenant),
            None => self.supervisor.get()?.api(tenant),
        }
    }

    /// Whether the tenant is served by the platform shared bot.
    fn uses_shared_bot(&self, tenant: TenantId) -> bool {
        match self.apis.get() {
            Some(apis) => apis.uses_shared_bot(tenant),
            None => self
                .supervisor
                .get()
                .is_some_and(|s| s.uses_shared_bot(tenant)),
        }
    }
}

impl TenantChannels for BotChannels {
    fn channel(&self, tenant: TenantId, kind: &str) -> Option<Arc<dyn ChannelAdapter>> {
        if kind == agents_channel_line::KIND {
            return self.line.as_ref().map(|line| line.channel(tenant));
        }
        if kind == agents_channel_console::KIND {
            return self.console.as_ref().map(|c| c.for_tenant(tenant));
        }
        if kind != agents_channel_discord::KIND {
            return None;
        }
        let api = self.api(tenant)?;
        let channel: Arc<dyn ChannelAdapter> = Arc::new(TenantDiscordChannel::new(api));
        if self.uses_shared_bot(tenant) {
            return Some(Arc::new(WorkspaceDmChannel {
                inner: channel,
                store: self.store.clone(),
                tenant,
            }));
        }
        Some(channel)
    }

    fn supports(&self, kind: &str) -> bool {
        kind == agents_channel_discord::KIND
            || (kind == agents_channel_line::KIND && self.line.is_some())
            || (kind == agents_channel_console::KIND && self.console.is_some())
    }
}

/// The text a `shared` mode tenant's direct message starts with: the
/// workspace name in bold, since one shared bot writes for many workspaces.
pub fn workspace_dm_text(workspace: &str, text: &str) -> String {
    let name: String = workspace
        .chars()
        .filter(|c| !c.is_control())
        .flat_map(|c| {
            let escape = matches!(
                c,
                '\\' | '*' | '_' | '~' | '`' | '|' | '>' | '#' | '[' | ']'
            );
            escape.then_some('\\').into_iter().chain(std::iter::once(c))
        })
        .collect();
    format!("**{}**\n{text}", name.trim())
}

/// A `shared` mode tenant's Discord channel: direct messages (scheduled
/// results to a user) carry the workspace name first.
struct WorkspaceDmChannel {
    inner: Arc<dyn ChannelAdapter>,
    store: Store,
    tenant: TenantId,
}

#[async_trait]
impl ChannelAdapter for WorkspaceDmChannel {
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }

    async fn run(&self, handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        self.inner.run(handler).await
    }

    async fn send(
        &self,
        target: OutboundTarget,
        mut msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        if matches!(target, OutboundTarget::DirectMessage { .. }) {
            let name = match self.store.operator().tenant(self.tenant).await {
                Ok(Some(t)) => t.name,
                Ok(None) => {
                    return Err(ChannelError::Other("the workspace no longer exists".into()));
                }
                Err(e) => {
                    return Err(ChannelError::Other(format!(
                        "cannot read the workspace: {e}"
                    )));
                }
            };
            msg.text = workspace_dm_text(&name, &msg.text);
        }
        self.inner.send(target, msg).await
    }

    async fn indicate_working(&self, conversation: &ConversationRef) -> Result<(), ChannelError> {
        self.inner.indicate_working(conversation).await
    }

    async fn set_status(&self, msg: &MessageRef, status: RunStatus) -> Result<(), ChannelError> {
        self.inner.set_status(msg, status).await
    }

    async fn post_progress(
        &self,
        conversation: &ConversationRef,
        text: &str,
    ) -> Result<Option<String>, ChannelError> {
        self.inner.post_progress(conversation, text).await
    }

    async fn edit_progress(
        &self,
        conversation: &ConversationRef,
        id: &str,
        text: &str,
    ) -> Result<(), ChannelError> {
        self.inner.edit_progress(conversation, id, text).await
    }

    async fn delete_progress(
        &self,
        conversation: &ConversationRef,
        id: &str,
    ) -> Result<(), ChannelError> {
        self.inner.delete_progress(conversation, id).await
    }
}

/// The scheduler's agents: every tenant's agents from the shared directory.
pub struct DirectoryAgents(pub Arc<AgentDirectory>);

impl ScheduleAgents for DirectoryAgents {
    fn all(&self) -> Vec<AgentSpec> {
        self.0.all()
    }

    fn by_slug(&self, tenant: TenantId, slug: &AgentId) -> Option<AgentSpec> {
        self.0.by_slug(tenant, slug)
    }
}

/// The scheduler's pre-fire checks (multi-tenancy design D9, D10): the
/// tenant is active (a suspended tenant or one being deleted skips without
/// firing), the agent exists and is enabled, and the tenant's monthly quota
/// is not used up — unless the agent's runs use the tenant's own model key,
/// which the quota does not limit (tenant-byok-providers D7). The tenant
/// status is read from the store, so a change made by the operator CLI
/// applies even before its event is polled.
pub struct PlatformGate {
    pub store: Store,
    pub directory: Arc<AgentDirectory>,
    pub quota: Arc<QuotaTracker>,
    /// Tells which credentials the agent's run would use.
    pub resolver: Arc<dyn ProviderResolver>,
}

#[async_trait]
impl RunGate for PlatformGate {
    async fn check(&self, tenant: TenantId, agent: AgentKey) -> GateDecision {
        match self.store.operator().tenant(tenant).await {
            Ok(Some(t)) if t.status == TenantStatus::Active => {}
            Ok(_) => return GateDecision::Skip(SkipReason::Suspended),
            Err(e) => {
                // Fail closed; the schedule stays due and is retried.
                tracing::warn!(%tenant, error = %e, "cannot read the tenant's status; schedule not fired");
                return GateDecision::Skip(SkipReason::Suspended);
            }
        }
        let spec = match self.directory.get_in(tenant, agent) {
            None => return GateDecision::Skip(SkipReason::AgentMissing),
            Some(spec) if spec.disabled => return GateDecision::Skip(SkipReason::AgentDisabled),
            Some(spec) => spec,
        };
        if self.quota.exhausted(tenant).await {
            match self.resolver.planned_source(tenant, &spec.model).await {
                Ok(Some(CredentialSource::Tenant)) => {}
                Ok(_) => return GateDecision::Skip(SkipReason::Quota),
                Err(e) => {
                    // Fail closed, like the quota itself.
                    tracing::warn!(%tenant, error = %e, "cannot read the tenant's model keys; schedule not fired");
                    return GateDecision::Skip(SkipReason::Quota);
                }
            }
        }
        GateDecision::Run
    }
}

/// Builds the services of one tenant's bot connection: access checks,
/// bindings and agents scoped to the tenant's store, `/schedule` bound to
/// the tenant, the schedule proposal buttons bound to the tenant, and the
/// chat handler bound to the tenant. Google connectors are set up in the
/// console, not in Discord (connectors-to-console).
pub struct PlatformServices {
    pub store: Store,
    pub directory: Arc<AgentDirectory>,
    pub chat: Arc<ChatHandler>,
    pub scheduler: Scheduler,
}

impl TenantServicesFactory for PlatformServices {
    fn services(&self, tenant: TenantId) -> TenantServices {
        let store = self.store.tenant(tenant);
        let kind = agents_channel_discord::KIND;
        TenantServices {
            access: Arc::new(StoreAccess::new(store.clone())),
            backends: Backends {
                bindings: Arc::new(StoreBindings::new(store.clone(), kind)),
                agents: Arc::new(StoreAgents::new(store)),
                schedules: Arc::new(ScheduleBackend::new(kind, self.scheduler.service(tenant))),
            },
            handler: Arc::new(self.chat.for_tenant(tenant)),
            proposals: Arc::new(TenantProposals::new(
                self.scheduler.service(tenant),
                self.directory.clone(),
            )),
        }
    }
}
