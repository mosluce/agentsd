//! poise / serenity glue: gateway connection, slash command definitions and
//! event forwarding.
//!
//! [`SerenityConnector`] opens one connection per tenant for the
//! [`crate::BotSupervisor`]. Messages and interactions are normalized and
//! saved in the inbound queue ([`crate::ingress`], inbound-ingress-split D6,
//! D7); the worker dispatches them. poise only provides the slash command
//! definitions (registered in Discord); it does not run their handlers.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_core::TenantId;
use agents_core::channel::{Author, ChannelError, InboundHandler};
use async_trait::async_trait;
use serenity::all::{
    Cache, Channel, ChannelId, ChannelType, Client, CommandDataOption, CommandDataOptionValue,
    CommandInteraction, ComponentInteraction, CreateInteractionResponse,
    CreateInteractionResponseMessage, FullEvent, GatewayError, GatewayIntents, GuildChannel,
    GuildId, Http, Interaction, Member, Message, PartialChannel, User,
};
use tokio::sync::watch;

use crate::access::{Invoker, TenantAccess};
use crate::adapter::SerenityApi;
use crate::api::DiscordApi;
use crate::commands::{Backends, ScheduleCommand, new_direct_conversation};
use crate::connection::{ConnectionState, SharedConnection, TenantState, TenantStateCache};
use crate::inbound::{AttachmentV1, DiscordInteractionV1, InteractionDataV1};
use crate::ingress::{
    AckKind, ChannelInfo, ChannelLookup, CommandOption, CommandOptionValue, InboundSink,
    InteractionResponder, RawMessage, command_data, normalize_message, save_and_ack, save_message,
    thread_parent,
};
use crate::proposals::ProposalDecisions;
use crate::resolver::TenantResolver;
use crate::router::managed_role_ids;
use crate::supervisor::{
    BotConnection, BotConnector, BotSession, CloseReason, EventSink, GatewayEvent, SharedSession,
};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Ctx<'a> = poise::Context<'a, BotData, Error>;
/// Guilds the slash commands are (to be) registered in; updated when the
/// tenant's allow-list changes.
type SharedGuilds = Arc<Mutex<Vec<String>>>;

/// The framework's user data of one connection.
pub(crate) struct BotData {
    /// The connection's tenant state. The ingress only uses it for gateway
    /// events; the slash command bodies below (no longer run by the
    /// framework) still refer to it.
    state: ConnectionState,
    /// Where this connection's messages and interactions are saved.
    sink: Arc<dyn InboundSink>,
    /// The queue's connection key: `own:<tenant id>` or `shared`.
    connection: String,
}

/// Guild messages plus direct messages (owner-dm-agent: the router serves
/// the tenant owners' DMs and ignores everyone else's). No DM typing or
/// reaction events.
const INTENTS: GatewayIntents = GatewayIntents::GUILDS
    .union(GatewayIntents::GUILD_MESSAGES)
    .union(GatewayIntents::DIRECT_MESSAGES)
    .union(GatewayIntents::MESSAGE_CONTENT);

/// The tenant-scoped services one bot connection works with.
#[derive(Clone)]
pub struct TenantServices {
    pub access: Arc<dyn TenantAccess>,
    pub backends: Backends,
    /// Receives the tenant's inbound messages; the platform binds it to the
    /// tenant, so every dispatched message is tagged with it.
    pub handler: Arc<dyn InboundHandler>,
    /// The tenant's schedule proposals, decided with the card buttons.
    pub proposals: Arc<dyn ProposalDecisions>,
}

/// Builds the [`TenantServices`] of a tenant (provided by the platform).
pub trait TenantServicesFactory: Send + Sync {
    fn services(&self, tenant: TenantId) -> TenantServices;
}

/// The guild commands, registered in each allowed guild (replacing the
/// guild's whole set). Never contains the direct-message commands.
fn command_list() -> Vec<poise::Command<BotData, Error>> {
    vec![agent(), schedule()]
}

/// The global commands, available only in the bot's direct messages
/// (`/new`). Registered once per connection on READY.
fn global_command_list() -> Vec<poise::Command<BotData, Error>> {
    vec![new_conversation()]
}

/// Registers the global (direct-message) commands, replacing the
/// application's global set. Guild and global commands are separate, so
/// guild syncs never touch them.
async fn sync_global_commands(http: &Http) {
    if let Err(e) = poise::builtins::register_globally(http, &global_command_list()).await {
        tracing::warn!(error = %e, "cannot register global commands");
    }
}

fn guild_id(raw: &str) -> Option<GuildId> {
    snowflake(raw).map(GuildId::new)
}

fn snowflake(raw: &str) -> Option<u64> {
    raw.parse::<u64>().ok().filter(|&n| n != 0)
}

/// Registers the slash commands in `register` and removes them from `clear`.
async fn sync_commands(http: &Http, register: &[String], clear: &[String]) {
    let commands = command_list();
    for guild in register {
        let Some(id) = guild_id(guild) else {
            tracing::warn!(guild_id = %guild, "invalid guild id in allow-list");
            continue;
        };
        if let Err(e) = poise::builtins::register_in_guild(http, &commands, id).await {
            tracing::warn!(guild_id = %guild, error = %e, "cannot register commands");
        }
    }
    for guild in clear {
        let Some(id) = guild_id(guild) else { continue };
        if let Err(e) = id.set_commands(http, Vec::new()).await {
            tracing::warn!(guild_id = %guild, error = %e, "cannot remove commands");
        }
    }
}

/// The framework dispatches no command: interactions are saved by
/// [`on_event`] and handled by the worker (design D7). The command lists
/// above are only registered.
fn framework_options() -> poise::FrameworkOptions<BotData, Error> {
    poise::FrameworkOptions {
        commands: Vec::new(),
        event_handler: |fw, event| Box::pin(on_event(fw, event)),
        on_error: |err| Box::pin(on_error(err)),
        ..Default::default()
    }
}

fn framework(data: BotData, guilds: SharedGuilds) -> poise::Framework<BotData, Error> {
    poise::Framework::builder()
        .options(framework_options())
        .setup(move |ctx, ready, _framework| {
            Box::pin(async move {
                tracing::info!(
                    tenant_id = %data.state.label(),
                    user = %ready.user.name,
                    "discord bot connected"
                );
                if let Some(events) = data.state.events() {
                    events.send(GatewayEvent::Ready {
                        bot_user_id: ready.user.id.to_string(),
                    });
                }
                let register = guilds.lock().expect("guilds lock").clone();
                sync_commands(&ctx.http, &register, &[]).await;
                sync_global_commands(&ctx.http).await;
                Ok(data)
            })
        })
        .build()
}

/// Maps the end of `Client::start` to a [`CloseReason`].
fn close_reason(result: Result<(), serenity::Error>) -> CloseReason {
    match result {
        Ok(()) => CloseReason::Other("gateway connection ended".into()),
        Err(serenity::Error::Gateway(GatewayError::InvalidAuthentication)) => {
            CloseReason::AuthenticationFailed
        }
        Err(serenity::Error::Gateway(
            GatewayError::DisallowedGatewayIntents | GatewayError::InvalidGatewayIntents,
        )) => CloseReason::DisallowedIntents,
        Err(serenity::Error::Http(e)) if e.status_code().is_some_and(|s| s.as_u16() == 401) => {
            CloseReason::AuthenticationFailed
        }
        Err(e) => CloseReason::Other(e.to_string()),
    }
}

/// [`BotConnector`] over serenity / poise: one client per tenant, each in
/// its own task, plus the shared bot's client when configured with
/// [`SerenityConnector::with_shared`].
#[derive(Clone)]
pub struct SerenityConnector {
    services: Arc<dyn TenantServicesFactory>,
    sink: Arc<dyn InboundSink>,
    shared: Option<(Arc<dyn TenantResolver>, String)>,
}

impl SerenityConnector {
    /// Connections save their messages and interactions in `sink`
    /// ([`crate::ingress::InboundQueue`] in production).
    pub fn new(services: Arc<dyn TenantServicesFactory>, sink: Arc<dyn InboundSink>) -> Self {
        Self {
            services,
            sink,
            shared: None,
        }
    }

    /// The connector of the ingress (inbound-ingress-split D1): connections
    /// only save messages and interactions in `sink` and report gateway
    /// events, so no tenant services (runner, scheduler, chat) are needed.
    pub fn ingress(sink: Arc<dyn InboundSink>) -> Self {
        Self::new(Arc::new(IngressOnlyServices), sink)
    }

    /// Enables the shared bot's connection: events are resolved with
    /// `resolver`; `console_url` is the console's base URL (linked from the
    /// direct-message workspace reply).
    pub fn with_shared(
        mut self,
        resolver: Arc<dyn TenantResolver>,
        console_url: impl Into<String>,
    ) -> Self {
        self.shared = Some((resolver, console_url.into()));
        self
    }
}

/// The services of an ingress-only connection. The ingress never runs a
/// command body or routes a message (the worker does), so every service
/// refuses or does nothing.
struct IngressOnlyServices;

impl TenantServicesFactory for IngressOnlyServices {
    fn services(&self, _tenant: TenantId) -> TenantServices {
        TenantServices {
            access: Arc::new(crate::access::AccessPolicy::new(
                &crate::access::AccessLists::default(),
            )),
            backends: Backends {
                bindings: Arc::new(IngressOnly),
                agents: Arc::new(crate::backend::StaticAgentDirectory::default()),
                schedules: Arc::new(IngressOnly),
            },
            handler: Arc::new(IngressOnly),
            proposals: Arc::new(crate::proposals::NoProposals),
        }
    }
}

/// Refuses every backend call of an ingress-only connection.
struct IngressOnly;

const INGRESS_ONLY: &str = "not available in the ingress";

fn ingress_only<T>() -> Result<T, crate::backend::BackendError> {
    Err(crate::backend::BackendError(INGRESS_ONLY.to_owned()))
}

#[async_trait]
impl crate::backend::Bindings for IngressOnly {
    async fn get(&self, _: &str) -> Result<Option<agents_core::AgentId>, crate::BackendError> {
        ingress_only()
    }
    async fn bind(
        &self,
        _: &str,
        _: &agents_core::AgentId,
        _: &str,
    ) -> Result<Option<agents_core::AgentId>, crate::BackendError> {
        ingress_only()
    }
    async fn unbind(&self, _: &str) -> Result<Option<agents_core::AgentId>, crate::BackendError> {
        ingress_only()
    }
}

#[async_trait]
impl crate::backend::ScheduleCommands for IngressOnly {
    async fn add(
        &self,
        _: &crate::backend::CommandContext,
        _: &str,
        _: Option<&str>,
        _: &str,
    ) -> crate::backend::CommandResult {
        Err(INGRESS_ONLY.to_owned())
    }
    async fn list(&self, _: &crate::backend::CommandContext) -> crate::backend::CommandResult {
        Err(INGRESS_ONLY.to_owned())
    }
    async fn pause(
        &self,
        _: &crate::backend::CommandContext,
        _: &str,
    ) -> crate::backend::CommandResult {
        Err(INGRESS_ONLY.to_owned())
    }
    async fn resume(
        &self,
        _: &crate::backend::CommandContext,
        _: &str,
    ) -> crate::backend::CommandResult {
        Err(INGRESS_ONLY.to_owned())
    }
    async fn delete(
        &self,
        _: &crate::backend::CommandContext,
        _: &str,
    ) -> crate::backend::CommandResult {
        Err(INGRESS_ONLY.to_owned())
    }
    async fn run(
        &self,
        _: &crate::backend::CommandContext,
        _: &str,
    ) -> crate::backend::CommandResult {
        Err(INGRESS_ONLY.to_owned())
    }
}

#[async_trait]
impl InboundHandler for IngressOnly {
    async fn handle(&self, _msg: agents_core::channel::InboundMessage) {
        tracing::warn!("an ingress-only connection was asked to handle a message; dropped");
    }
}

struct SerenityConnection {
    stop: watch::Sender<bool>,
    /// The client's HTTP handle (application id known after READY).
    client_http: Arc<Mutex<Option<Arc<Http>>>>,
    guilds: SharedGuilds,
    /// REST client of the bot (usable before READY).
    rest: Arc<Http>,
    api: Arc<SerenityApi>,
    /// The shared bot: command updates are changes only, and its per-tenant
    /// state cache.
    shared_cache: Option<Arc<TenantStateCache>>,
}

impl BotConnection for SerenityConnection {
    fn shutdown(&self) {
        let _ = self.stop.send(true);
    }

    fn update_commands(&self, register: Vec<String>, clear: Vec<String>) {
        {
            let mut guilds = self.guilds.lock().expect("guilds lock");
            if self.shared_cache.is_some() {
                guilds.retain(|g| !clear.contains(g));
                for g in &register {
                    if !guilds.contains(g) {
                        guilds.push(g.clone());
                    }
                }
            } else {
                *guilds = register.clone();
            }
        }
        let http = self.client_http.lock().expect("http lock").clone();
        // Before READY the application id is unknown; the setup step
        // registers the then-current list instead.
        if let Some(http) = http.filter(|h| h.application_id().is_some()) {
            tokio::spawn(async move { sync_commands(&http, &register, &clear).await });
        }
    }

    fn api(&self) -> Option<Arc<dyn DiscordApi>> {
        Some(self.api.clone())
    }

    fn leave_guild(&self, guild: String) {
        let Some(id) = guild_id(&guild) else {
            tracing::warn!(guild_id = %guild, "invalid guild id; not leaving");
            return;
        };
        let http = self.rest.clone();
        tokio::spawn(async move {
            match http.leave_guild(id).await {
                Ok(()) => tracing::info!(guild_id = %guild, "bot left the guild"),
                Err(e) => tracing::warn!(guild_id = %guild, error = %e, "cannot leave the guild"),
            }
        });
    }

    fn invalidate_tenant(&self, tenant: TenantId) {
        if let Some(cache) = &self.shared_cache {
            cache.invalidate(tenant);
        }
    }
}

impl BotConnector for SerenityConnector {
    fn connect(&self, session: BotSession) -> Box<dyn BotConnection> {
        let BotSession {
            tenant,
            token,
            allowed_guilds,
            events,
        } = session;
        let services = self.services.services(tenant);
        let state = ConnectionState::Own(Arc::new(TenantState::new(
            Some(tenant),
            services,
            Some(events.clone()),
        )));
        let data = BotData {
            state,
            sink: self.sink.clone(),
            connection: agents_store::own_connection(tenant),
        };
        Box::new(start_connection(data, token, allowed_guilds, events, None))
    }

    fn connect_shared(&self, session: SharedSession) -> Option<Box<dyn BotConnection>> {
        let (resolver, console_url) = self.shared.clone()?;
        let SharedSession {
            token,
            claimed_guilds,
            events,
        } = session;
        let shared = SharedConnection::new(resolver, self.services.clone(), console_url)
            .with_events(events.clone());
        let cache = shared.cache_handle();
        let data = BotData {
            state: ConnectionState::Shared(shared),
            sink: self.sink.clone(),
            connection: agents_store::SHARED_CONNECTION.to_owned(),
        };
        Some(Box::new(start_connection(
            data,
            token,
            claimed_guilds,
            events,
            Some(cache),
        )))
    }
}

fn start_connection(
    data: BotData,
    token: agents_store::SecretString,
    command_guilds: Vec<String>,
    events: EventSink,
    shared_cache: Option<Arc<TenantStateCache>>,
) -> SerenityConnection {
    let (stop, stop_rx) = watch::channel(false);
    let guilds: SharedGuilds = Arc::new(Mutex::new(command_guilds));
    let client_http = Arc::new(Mutex::new(None));
    let rest = Arc::new(Http::new(token.expose()));
    let api = Arc::new(SerenityApi::new(rest.clone(), None));
    let framework = framework(data, guilds.clone());
    tokio::spawn(run_tenant(
        token,
        framework,
        events,
        stop_rx,
        client_http.clone(),
    ));
    SerenityConnection {
        stop,
        client_http,
        guilds,
        rest,
        api,
        shared_cache,
    }
}

async fn wait_stop(rx: &mut watch::Receiver<bool>) {
    // An error means the connection handle is gone: stop as well.
    let _ = rx.wait_for(|stop| *stop).await;
}

async fn run_tenant(
    token: agents_store::SecretString,
    framework: poise::Framework<BotData, Error>,
    events: EventSink,
    mut stop: watch::Receiver<bool>,
    client_http: Arc<Mutex<Option<Arc<Http>>>>,
) {
    let built = tokio::select! {
        built = Client::builder(token.expose(), INTENTS).framework(framework) => built,
        () = wait_stop(&mut stop) => return,
    };
    drop(token);
    let mut client = match built {
        Ok(client) => client,
        Err(e) => {
            events.send(GatewayEvent::Closed(close_reason(Err(e))));
            return;
        }
    };
    *client_http.lock().expect("http lock") = Some(client.http.clone());
    let manager = client.shard_manager.clone();
    tokio::select! {
        result = client.start() => {
            events.send(GatewayEvent::Closed(close_reason(result)));
        }
        () = wait_stop(&mut stop) => {
            manager.shutdown_all().await;
            // A shard that was still being booted when we asked may only
            // register with the manager afterwards; ask once more.
            tokio::time::sleep(Duration::from_secs(2)).await;
            manager.shutdown_all().await;
            tracing::info!(tenant_id = %events.label(), "bot connection closed");
        }
    }
}

async fn on_error(err: poise::FrameworkError<'_, BotData, Error>) {
    // The framework has no commands, so every command interaction is
    // "unknown" to it: [`on_event`] saves those.
    if let poise::FrameworkError::UnknownInteraction { .. } = err {
        return;
    }
    if let Err(e) = poise::builtins::on_error(err).await {
        tracing::error!(error = %e, "error while handling a framework error");
    }
}

async fn on_event(
    fw: poise::FrameworkContext<'_, BotData, Error>,
    event: &FullEvent,
) -> Result<(), Error> {
    let state = &fw.user_data.state;
    match event {
        FullEvent::GuildCreate { guild, .. } => {
            if let Some(events) = state.events() {
                events.send(GatewayEvent::GuildCreate {
                    guild_id: guild.id.to_string(),
                    name: guild.name.clone(),
                });
            }
            Ok(())
        }
        FullEvent::GuildDelete { incomplete, .. } => {
            // `unavailable` means a Discord outage, not a removal.
            if let (Some(events), false) = (state.events(), incomplete.unavailable) {
                events.send(GatewayEvent::GuildDelete {
                    guild_id: incomplete.id.to_string(),
                });
            }
            Ok(())
        }
        FullEvent::Message { new_message } => {
            on_message(fw, new_message).await;
            Ok(())
        }
        FullEvent::InteractionCreate {
            interaction: Interaction::Command(command),
        } => {
            on_command(fw, command).await;
            Ok(())
        }
        FullEvent::InteractionCreate {
            interaction: Interaction::Component(press),
        } => {
            on_component(fw, press).await;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Channel lookups through the connection's gateway cache and REST client.
struct GatewayLookup {
    cache: Arc<Cache>,
    http: Arc<Http>,
}

fn is_thread(kind: ChannelType) -> bool {
    matches!(
        kind,
        ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::NewsThread
    )
}

fn channel_info(ch: &GuildChannel) -> ChannelInfo {
    ChannelInfo {
        is_thread: is_thread(ch.kind),
        parent_id: ch.parent_id.map(|p| p.to_string()),
        owner_id: ch.owner_id.map(|o| o.to_string()),
    }
}

#[async_trait]
impl ChannelLookup for GatewayLookup {
    fn cached(&self, guild_id: &str, channel_id: &str) -> Option<ChannelInfo> {
        let guild = self.cache.guild(GuildId::new(snowflake(guild_id)?))?;
        let id = ChannelId::new(snowflake(channel_id)?);
        guild
            .channels
            .get(&id)
            .or_else(|| guild.threads.iter().find(|t| t.id == id))
            .map(channel_info)
    }

    async fn fetch(&self, channel_id: &str) -> Result<Option<ChannelInfo>, ChannelError> {
        let id = snowflake(channel_id)
            .ok_or_else(|| ChannelError::Other(format!("invalid channel id {channel_id:?}")))?;
        match ChannelId::new(id).to_channel(&*self.http).await {
            Ok(Channel::Guild(ch)) => Ok(Some(channel_info(&ch))),
            Ok(_) => Ok(None),
            Err(e) => Err(ChannelError::Other(format!("get channel: {e}"))),
        }
    }
}

fn lookup(fw: &poise::FrameworkContext<'_, BotData, Error>) -> GatewayLookup {
    GatewayLookup {
        cache: fw.serenity_context.cache.clone(),
        http: fw.serenity_context.http.clone(),
    }
}

/// MESSAGE_CREATE: normalized and saved (design D6); the bot's own messages
/// are dropped.
async fn on_message(fw: poise::FrameworkContext<'_, BotData, Error>, new_message: &Message) {
    let data = fw.user_data;
    let bot_id = fw.bot_id().to_string();
    let bot_roles = bot_role_ids(fw.serenity_context, new_message.guild_id, &bot_id);
    let raw = raw_message(new_message);
    let Some(msg) = normalize_message(raw, &bot_id, &bot_roles, &lookup(&fw)).await else {
        return;
    };
    save_message(data.sink.as_ref(), &msg, &data.connection).await;
}

/// The initial response of one interaction.
enum Responder<'a> {
    Command(&'a Http, &'a CommandInteraction),
    Component(&'a Http, &'a ComponentInteraction),
}

#[async_trait]
impl InteractionResponder for Responder<'_> {
    async fn ack(&self, kind: AckKind) -> Result<(), String> {
        let response = match kind {
            AckKind::DeferredEphemeralMessage => CreateInteractionResponse::Defer(
                CreateInteractionResponseMessage::new().ephemeral(true),
            ),
            AckKind::DeferredUpdate => CreateInteractionResponse::Acknowledge,
        };
        let result = match self {
            Self::Command(http, ix) => ix.create_response(http, response).await,
            Self::Component(http, ix) => ix.create_response(http, response).await,
        };
        result.map_err(|e| e.to_string())
    }
}

/// The parent channel when the interaction happened in a thread: from the
/// interaction's partial channel, else the cache / REST.
async fn interaction_thread_parent(
    fw: &poise::FrameworkContext<'_, BotData, Error>,
    guild_id: Option<GuildId>,
    channel: Option<&PartialChannel>,
    channel_id: ChannelId,
) -> Option<String> {
    let guild_id = guild_id?;
    if let Some(ch) = channel {
        return if is_thread(ch.kind) {
            ch.parent_id.map(|p| p.to_string())
        } else {
            None
        };
    }
    thread_parent(
        &lookup(fw),
        Some(&guild_id.to_string()),
        &channel_id.to_string(),
    )
    .await
}

/// Server nickname, else global display name, else user name.
fn display_name(nick: Option<&String>, user: &User) -> String {
    nick.cloned()
        .unwrap_or_else(|| user.display_name().to_owned())
}

fn member_roles(member: Option<&Member>) -> Vec<String> {
    member
        .map(|m| m.roles.iter().map(|r| r.to_string()).collect())
        .unwrap_or_default()
}

/// Slash command options as strings (ids as decimal snowflakes).
fn command_options(options: &[CommandDataOption]) -> Vec<CommandOption> {
    options
        .iter()
        .filter_map(|o| {
            let value = match &o.value {
                CommandDataOptionValue::SubCommand(sub)
                | CommandDataOptionValue::SubCommandGroup(sub) => {
                    CommandOptionValue::Sub(command_options(sub))
                }
                CommandDataOptionValue::String(v) => CommandOptionValue::Value(v.clone()),
                CommandDataOptionValue::Integer(v) => CommandOptionValue::Value(v.to_string()),
                CommandDataOptionValue::Number(v) => CommandOptionValue::Value(v.to_string()),
                CommandDataOptionValue::Boolean(v) => CommandOptionValue::Value(v.to_string()),
                CommandDataOptionValue::Channel(v) => CommandOptionValue::Value(v.to_string()),
                CommandDataOptionValue::Role(v) => CommandOptionValue::Value(v.to_string()),
                CommandDataOptionValue::User(v) => CommandOptionValue::Value(v.to_string()),
                CommandDataOptionValue::Mentionable(v) => CommandOptionValue::Value(v.to_string()),
                CommandDataOptionValue::Attachment(v) => CommandOptionValue::Value(v.to_string()),
                CommandDataOptionValue::Autocomplete { value, .. } => {
                    CommandOptionValue::Value(value.clone())
                }
                _ => return None,
            };
            Some(CommandOption {
                name: o.name.clone(),
                value,
            })
        })
        .collect()
}

/// A slash command: saved, then deferred (ephemeral) once saved (design
/// D7).
async fn on_command(fw: poise::FrameworkContext<'_, BotData, Error>, ix: &CommandInteraction) {
    let data = fw.user_data;
    let payload = DiscordInteractionV1 {
        interaction_id: ix.id.to_string(),
        token: ix.token.clone(),
        application_id: ix.application_id.to_string(),
        guild_id: ix.guild_id.map(|g| g.to_string()),
        channel_id: ix.channel_id.to_string(),
        thread_parent_id: interaction_thread_parent(
            &fw,
            ix.guild_id,
            ix.channel.as_ref(),
            ix.channel_id,
        )
        .await,
        user_id: ix.user.id.to_string(),
        user_display_name: display_name(ix.member.as_ref().and_then(|m| m.nick.as_ref()), &ix.user),
        role_ids: member_roles(ix.member.as_deref()),
        data: command_data(&ix.data.name, &command_options(&ix.data.options)),
    };
    let responder = Responder::Command(&fw.serenity_context.http, ix);
    save_and_ack(data.sink.as_ref(), &responder, &payload, &data.connection).await;
}

/// A button press: saved, then acknowledged without changing the card once
/// saved (design D7).
async fn on_component(fw: poise::FrameworkContext<'_, BotData, Error>, ix: &ComponentInteraction) {
    let data = fw.user_data;
    let payload = DiscordInteractionV1 {
        interaction_id: ix.id.to_string(),
        token: ix.token.clone(),
        application_id: ix.application_id.to_string(),
        guild_id: ix.guild_id.map(|g| g.to_string()),
        channel_id: ix.channel_id.to_string(),
        thread_parent_id: interaction_thread_parent(
            &fw,
            ix.guild_id,
            ix.channel.as_ref(),
            ix.channel_id,
        )
        .await,
        user_id: ix.user.id.to_string(),
        user_display_name: display_name(ix.member.as_ref().and_then(|m| m.nick.as_ref()), &ix.user),
        role_ids: member_roles(ix.member.as_ref()),
        data: InteractionDataV1::Component {
            message_id: ix.message.id.to_string(),
            custom_id: ix.data.custom_id.clone(),
        },
    };
    let responder = Responder::Component(&fw.serenity_context.http, ix);
    save_and_ack(data.sink.as_ref(), &responder, &payload, &data.connection).await;
}

/// Ids of the bot's managed role(s) in the guild (from the gateway cache).
fn bot_role_ids(
    ctx: &serenity::all::Context,
    guild_id: Option<GuildId>,
    bot_id: &str,
) -> Vec<String> {
    let Some(guild) = guild_id.and_then(|g| ctx.cache.guild(g)) else {
        return Vec::new();
    };
    let roles: Vec<(String, Option<String>)> = guild
        .roles
        .values()
        .map(|r| (r.id.to_string(), r.tags.bot_id.map(|b| b.to_string())))
        .collect();
    managed_role_ids(
        roles.iter().map(|(id, tag)| (id.as_str(), tag.as_deref())),
        bot_id,
    )
}

/// The fields of a gateway message the ingress keeps.
fn raw_message(msg: &Message) -> RawMessage {
    RawMessage {
        guild_id: msg.guild_id.map(|g| g.to_string()),
        channel_id: msg.channel_id.to_string(),
        message_id: msg.id.to_string(),
        author_id: msg.author.id.to_string(),
        author_display_name: display_name(
            msg.member.as_ref().and_then(|m| m.nick.as_ref()),
            &msg.author,
        ),
        author_is_bot: msg.author.bot,
        content: msg.content.clone(),
        mentioned_users: msg.mentions.iter().map(|u| u.id.to_string()).collect(),
        mentioned_roles: msg.mention_roles.iter().map(|r| r.to_string()).collect(),
        attachments: msg
            .attachments
            .iter()
            .map(|a| AttachmentV1 {
                filename: a.filename.clone(),
                url: a.url.clone(),
                size: u64::from(a.size),
            })
            .collect(),
    }
}

// The slash command definitions below are registered in Discord; their
// bodies are no longer run (the framework has no commands, design D7). The
// worker will handle the saved interactions instead.

async fn invoker(ctx: Ctx<'_>) -> Invoker {
    let role_ids = ctx
        .author_member()
        .await
        .map(|m| m.roles.iter().map(|r| r.to_string()).collect())
        .unwrap_or_default();
    Invoker {
        guild_id: ctx.guild_id().map(|g| g.to_string()).unwrap_or_default(),
        user_id: ctx.author().id.to_string(),
        role_ids,
    }
}

/// The text channel a command applies to: the parent when run in a thread.
async fn command_channel(ctx: Ctx<'_>) -> (String, bool) {
    match ctx.guild_channel().await {
        Some(ch) if is_thread(ch.kind) => {
            let parent = ch.parent_id.unwrap_or(ch.id);
            (parent.to_string(), true)
        }
        _ => (ctx.channel_id().to_string(), false),
    }
}

/// The tenant a guild command is handled for; the error is the reply.
async fn guild_state(ctx: Ctx<'_>) -> Result<Arc<TenantState>, String> {
    let guild = ctx.guild_id().map(|g| g.to_string()).unwrap_or_default();
    ctx.data().state.guild_command_state(&guild).await
}

async fn reply(ctx: Ctx<'_>, text: String) -> Result<(), Error> {
    ctx.send(
        poise::CreateReply::default()
            .content(text)
            .ephemeral(true)
            .allowed_mentions(serenity::all::CreateAllowedMentions::new()),
    )
    .await?;
    Ok(())
}

/// Manage which agent this channel is bound to.
#[poise::command(slash_command, guild_only, subcommands("agent_bind", "agent_unbind"))]
async fn agent(_ctx: Ctx<'_>) -> Result<(), Error> {
    Ok(())
}

/// Bind this channel to an agent.
#[poise::command(slash_command, guild_only, rename = "bind")]
async fn agent_bind(ctx: Ctx<'_>, #[description = "Agent id"] agent: String) -> Result<(), Error> {
    let state = match guild_state(ctx).await {
        Ok(state) => state,
        Err(text) => return reply(ctx, text).await,
    };
    let (channel, in_thread) = command_channel(ctx).await;
    let invoker = invoker(ctx).await;
    let text = if in_thread && state.commands().authorize(&invoker).await.is_ok() {
        "Run `/agent bind` in the channel itself, not in a thread.".to_owned()
    } else {
        state.commands().bind(&invoker, &channel, &agent).await
    };
    reply(ctx, text).await
}

/// Unbind this channel from its agent.
#[poise::command(slash_command, guild_only, rename = "unbind")]
async fn agent_unbind(ctx: Ctx<'_>) -> Result<(), Error> {
    let state = match guild_state(ctx).await {
        Ok(state) => state,
        Err(text) => return reply(ctx, text).await,
    };
    let (channel, in_thread) = command_channel(ctx).await;
    let invoker = invoker(ctx).await;
    let text = if in_thread && state.commands().authorize(&invoker).await.is_ok() {
        "Run `/agent unbind` in the channel itself, not in a thread.".to_owned()
    } else {
        state.commands().unbind(&invoker, &channel).await
    };
    reply(ctx, text).await
}

async fn run_schedule(ctx: Ctx<'_>, cmd: ScheduleCommand) -> Result<(), Error> {
    let state = match guild_state(ctx).await {
        Ok(state) => state,
        Err(text) => return reply(ctx, text).await,
    };
    let (channel, _) = command_channel(ctx).await;
    let invoker = invoker(ctx).await;
    let text = state.commands().schedule(&invoker, &channel, cmd).await;
    reply(ctx, text).await
}

/// Manage scheduled prompts of this channel's agent.
#[poise::command(
    slash_command,
    guild_only,
    subcommands(
        "schedule_add",
        "schedule_list",
        "schedule_pause",
        "schedule_resume",
        "schedule_delete",
        "schedule_run"
    )
)]
async fn schedule(_ctx: Ctx<'_>) -> Result<(), Error> {
    Ok(())
}

/// Add a schedule; results are posted to this channel.
#[poise::command(slash_command, guild_only, rename = "add")]
async fn schedule_add(
    ctx: Ctx<'_>,
    #[description = "Cron expression, e.g. 0 9 * * 1-5"] cron: String,
    #[description = "Prompt to run"] prompt: String,
    #[description = "Time zone, e.g. Asia/Taipei"] tz: Option<String>,
) -> Result<(), Error> {
    run_schedule(
        ctx,
        ScheduleCommand::Add {
            cron,
            timezone: tz,
            prompt,
        },
    )
    .await
}

/// List this agent's schedules.
#[poise::command(slash_command, guild_only, rename = "list")]
async fn schedule_list(ctx: Ctx<'_>) -> Result<(), Error> {
    run_schedule(ctx, ScheduleCommand::List).await
}

/// Pause a schedule.
#[poise::command(slash_command, guild_only, rename = "pause")]
async fn schedule_pause(
    ctx: Ctx<'_>,
    #[description = "Schedule id"] id: String,
) -> Result<(), Error> {
    run_schedule(ctx, ScheduleCommand::Pause(id)).await
}

/// Resume a paused schedule.
#[poise::command(slash_command, guild_only, rename = "resume")]
async fn schedule_resume(
    ctx: Ctx<'_>,
    #[description = "Schedule id"] id: String,
) -> Result<(), Error> {
    run_schedule(ctx, ScheduleCommand::Resume(id)).await
}

/// Delete a schedule.
#[poise::command(slash_command, guild_only, rename = "delete")]
async fn schedule_delete(
    ctx: Ctx<'_>,
    #[description = "Schedule id"] id: String,
) -> Result<(), Error> {
    run_schedule(ctx, ScheduleCommand::Delete(id)).await
}

/// Run a schedule now.
#[poise::command(slash_command, guild_only, rename = "run")]
async fn schedule_run(
    ctx: Ctx<'_>,
    #[description = "Schedule id"] id: String,
) -> Result<(), Error> {
    run_schedule(ctx, ScheduleCommand::Run(id)).await
}

/// Start a new conversation (the agent forgets this chat's history).
#[poise::command(slash_command, interaction_context = "BotDm", rename = "new")]
async fn new_conversation(ctx: Ctx<'_>) -> Result<(), Error> {
    if ctx.guild_id().is_some() {
        return reply(
            ctx,
            "`/new` is only available in direct messages.".to_owned(),
        )
        .await;
    }
    let user = ctx.author();
    let state = match ctx
        .data()
        .state
        .dm_command_state(&user.id.to_string())
        .await
    {
        Ok(state) => state,
        Err(text) => return reply(ctx, text).await,
    };
    if let Err(text) = state.commands().authorize_owner(&user.id.to_string()).await {
        return reply(ctx, text).await;
    }
    // The reset waits for a run in progress in this conversation.
    ctx.defer_ephemeral().await?;
    let owner = Author {
        id: user.id.to_string(),
        display_name: user.display_name().to_owned(),
    };
    let text = new_direct_conversation(
        state.handler().as_ref(),
        &owner,
        &ctx.channel_id().to_string(),
    )
    .await;
    reply(ctx, text).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/new` is a global command limited to the bot's DMs; it is never part
    /// of the guild set (owner-dm-agent: no `/new` in any guild).
    #[test]
    fn new_is_a_global_dm_only_command() {
        let guild: Vec<String> = command_list()
            .into_iter()
            .map(|c| c.name.to_string())
            .collect();
        assert!(!guild.iter().any(|n| n == "new"), "{guild:?}");

        let global = global_command_list();
        let names: Vec<String> = global.iter().map(|c| c.name.to_string()).collect();
        assert_eq!(names, ["new"]);
        assert_eq!(
            global[0].interaction_context,
            Some(vec![serenity::all::InteractionContext::BotDm])
        );
        // As sent to Discord: contexts = [BOT_DM (1)].
        let json = serde_json::to_value(global[0].create_as_slash_command().unwrap()).unwrap();
        assert_eq!(json["name"], "new");
        assert_eq!(json["contexts"], serde_json::json!([1]));
    }

    /// The framework runs no command handler: every interaction is saved
    /// and handled by the worker (inbound-ingress-split D7); the command
    /// definitions are still registered.
    #[test]
    fn framework_dispatches_no_command() {
        assert!(framework_options().commands.is_empty());
        let names: Vec<String> = command_list()
            .into_iter()
            .chain(global_command_list())
            .map(|c| c.name.to_string())
            .collect();
        assert_eq!(names, ["agent", "schedule", "new"]);
    }

    /// Connector setup moved to the console (connectors-to-console): the
    /// registered set has no `/drive` or `/calendar`, so syncing a guild
    /// (which replaces its whole command set) removes them.
    #[test]
    fn no_connector_commands_are_registered() {
        let names: Vec<String> = command_list()
            .into_iter()
            .map(|c| c.name.to_string())
            .collect();
        assert_eq!(names, ["agent", "schedule"]);
    }

    /// Direct messages are delivered (owner-dm-agent; the router decides who
    /// is served), but not DM typing or reactions.
    #[test]
    fn intents_include_direct_messages_only() {
        assert!(INTENTS.contains(GatewayIntents::DIRECT_MESSAGES));
        assert!(!INTENTS.contains(GatewayIntents::DIRECT_MESSAGE_TYPING));
        assert!(!INTENTS.contains(GatewayIntents::DIRECT_MESSAGE_REACTIONS));
        assert!(INTENTS.contains(GatewayIntents::GUILD_MESSAGES));
    }

    /// The ingress' connections run no tenant logic: every service refuses
    /// or does nothing.
    #[tokio::test]
    async fn ingress_only_services_refuse_everything() {
        let services = IngressOnlyServices.services(TenantId::random());
        assert!(services.backends.bindings.get("1").await.is_err());
        assert!(
            services
                .backends
                .agents
                .lookup(&agents_core::AgentId::new("a").unwrap())
                .await
                .is_none()
        );
        assert!(!services.access.check_guild("1").await.unwrap());
        assert!(!services.access.check_owner("1").await.unwrap());
        services
            .handler
            .handle(agents_core::channel::InboundMessage {
                conversation: agents_core::channel::ConversationRef {
                    channel_kind: crate::KIND.into(),
                    channel_key: "c".into(),
                    conversation_key: "c".into(),
                },
                route: agents_core::channel::InboundRoute::Bound,
                message_id: "m".into(),
                source: agents_core::channel::MessageRef {
                    channel_kind: crate::KIND.into(),
                    channel_key: "c".into(),
                    message_id: "m".into(),
                },
                author: Author {
                    id: "u".into(),
                    display_name: "U".into(),
                },
                text: "hi".into(),
                attachments: vec![],
            })
            .await;
    }
}
