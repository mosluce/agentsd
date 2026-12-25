//! The worker side of the inbound queue for Discord (inbound-ingress-split
//! D4, D5, D7): [`DiscordDispatch`] handles saved messages and
//! interactions.
//!
//! - Messages (`kind = message`): the [`DiscordMessageV1`] payload drives
//!   the existing routing ([`ConnectionState::route_message`]) of the
//!   connection that received it: `own:<tenant id>` routes for that tenant
//!   with its own bot's REST client, `shared` resolves the tenant per event
//!   with the shared bot's client. Runs are spawned, not awaited.
//! - Slash commands (`kind = command`): `/agent bind|unbind`,
//!   `/schedule add|list|pause|resume|delete|run` and `/new` (direct
//!   messages only) run with the same rules and texts as before; the reply
//!   edits the deferred ephemeral response through the interaction webhook
//!   ([`InteractionReplies`]).
//! - Proposal buttons (`kind = component`): [`ConnectionState::handle_button`]
//!   (with the shared bot's proposal tenant check); a notice is an
//!   ephemeral follow-up, a decided card replaces the deferred message (the
//!   card itself) and falls back to the bot's own REST edit.
//!
//! An interaction older than its token's useful life is skipped (Discord
//! shows it failed). Message content and interaction tokens are never
//! logged.

use std::sync::Arc;
use std::time::Duration;

use agents_core::TenantId;
use agents_core::channel::Author;
use agents_core::inbound::{DispatchOutcome, InboundDispatch, InboundEvent};
use async_trait::async_trait;
use chrono::Utc;

use crate::access::Invoker;
use crate::adapter::{card_components, card_embed};
use crate::api::DiscordApi;
use crate::apis::ConnectionApis;
use crate::bot::TenantServicesFactory;
use crate::commands::{ScheduleCommand, new_direct_conversation};
use crate::connection::{ConnectionState, SharedConnection, TenantState};
use crate::inbound::{
    DISCORD_PAYLOAD_V, DiscordInteractionV1, DiscordMessageV1, InteractionDataV1, KIND_COMMAND,
    KIND_COMPONENT, KIND_MESSAGE,
};
use crate::proposals::{ButtonPress, ButtonResponse, ProposalCard};
use crate::resolver::TenantResolver;
use crate::rest::DISCORD_API_BASE;

/// Reply to `/new` run in a server.
pub const NEW_ONLY_IN_DMS: &str = "`/new` is only available in direct messages.";
/// Reply to `/agent bind` run in a thread (by an admin).
pub const BIND_IN_THREAD: &str = "Run `/agent bind` in the channel itself, not in a thread.";
/// Reply to `/agent unbind` run in a thread (by an admin).
pub const UNBIND_IN_THREAD: &str = "Run `/agent unbind` in the channel itself, not in a thread.";
/// Reply to a command this worker does not know (a newer ingress).
pub const UNKNOWN_COMMAND: &str = "This command isn't available right now.";

/// Discord's message flag for an ephemeral message.
const EPHEMERAL: u64 = 1 << 6;

/// Answers to a deferred interaction through its webhook (design D7). The
/// interaction token authorizes these calls; no bot token is needed.
#[async_trait]
pub trait InteractionReplies: Send + Sync {
    /// Replaces the deferred response's content
    /// (`PATCH /webhooks/{app}/{token}/messages/@original`).
    async fn edit_original(&self, ix: &DiscordInteractionV1, content: &str) -> Result<(), String>;
    /// Replaces the interaction's message (a button's card) with `card`.
    async fn edit_original_card(
        &self,
        ix: &DiscordInteractionV1,
        card: &ProposalCard,
    ) -> Result<(), String>;
    /// Sends an ephemeral follow-up message
    /// (`POST /webhooks/{app}/{token}`).
    async fn follow_up(&self, ix: &DiscordInteractionV1, content: &str) -> Result<(), String>;
}

/// [`InteractionReplies`] over Discord's REST API.
#[derive(Debug, Clone)]
pub struct WebhookReplies {
    http: reqwest::Client,
    api_base: String,
}

impl Default for WebhookReplies {
    fn default() -> Self {
        Self::new()
    }
}

impl WebhookReplies {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            http,
            api_base: DISCORD_API_BASE.to_owned(),
        }
    }

    /// Uses another API base URL (tests: a local mock server).
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into().trim_end_matches('/').to_owned();
        self
    }

    /// `{base}/webhooks/{app}/{token}`; `None` when an id or the token has
    /// characters a path segment must not.
    fn webhook_url(&self, ix: &DiscordInteractionV1) -> Option<String> {
        let app_ok =
            !ix.application_id.is_empty() && ix.application_id.bytes().all(|b| b.is_ascii_digit());
        let token_ok = !ix.token.is_empty()
            && ix
                .token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        (app_ok && token_ok).then(|| {
            format!(
                "{}/webhooks/{}/{}",
                self.api_base, ix.application_id, ix.token
            )
        })
    }

    async fn send(
        &self,
        method: reqwest::Method,
        url: Option<String>,
        body: serde_json::Value,
    ) -> Result<(), String> {
        let url = url.ok_or_else(|| "invalid interaction id or token".to_owned())?;
        let response = self
            .http
            .request(method, &url)
            .json(&body)
            .send()
            .await
            // The URL holds the token: never in errors.
            .map_err(|e| format!("cannot reach Discord: {}", e.without_url()))?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(format!("Discord answered {status}"))
        }
    }
}

/// No mentions are ever pinged by these replies.
fn no_mentions() -> serde_json::Value {
    serde_json::json!({ "parse": [] })
}

#[async_trait]
impl InteractionReplies for WebhookReplies {
    async fn edit_original(&self, ix: &DiscordInteractionV1, content: &str) -> Result<(), String> {
        let url = self
            .webhook_url(ix)
            .map(|u| format!("{u}/messages/@original"));
        let body = serde_json::json!({ "content": content, "allowed_mentions": no_mentions() });
        self.send(reqwest::Method::PATCH, url, body).await
    }

    async fn edit_original_card(
        &self,
        ix: &DiscordInteractionV1,
        card: &ProposalCard,
    ) -> Result<(), String> {
        let url = self
            .webhook_url(ix)
            .map(|u| format!("{u}/messages/@original"));
        let body = serde_json::json!({
            "embeds": [card_embed(card)],
            // Empty: the buttons are removed.
            "components": card_components(card),
            "allowed_mentions": no_mentions(),
        });
        self.send(reqwest::Method::PATCH, url, body).await
    }

    async fn follow_up(&self, ix: &DiscordInteractionV1, content: &str) -> Result<(), String> {
        let body = serde_json::json!({
            "content": content,
            "flags": EPHEMERAL,
            "allowed_mentions": no_mentions(),
        });
        self.send(reqwest::Method::POST, self.webhook_url(ix), body)
            .await
    }
}

/// The connection an event was received on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Connection {
    Own(TenantId),
    Shared,
}

fn parse_connection(raw: &str) -> Option<Connection> {
    if raw == agents_store::SHARED_CONNECTION {
        return Some(Connection::Shared);
    }
    raw.strip_prefix("own:")?
        .parse::<TenantId>()
        .ok()
        .map(Connection::Own)
}

/// The tenant state(s) one event is handled with: a tenant's own state,
/// built for the event, or the shared connection.
enum Routing<'a> {
    Own(ConnectionState),
    Shared(&'a ConnectionState),
}

impl Routing<'_> {
    fn state(&self) -> &ConnectionState {
        match self {
            Self::Own(state) => state,
            Self::Shared(state) => state,
        }
    }
}

/// [`InboundDispatch`] of `source = discord` events.
pub struct DiscordDispatch {
    factory: Arc<dyn TenantServicesFactory>,
    apis: Arc<dyn ConnectionApis>,
    replies: Arc<dyn InteractionReplies>,
    interaction_max_age: Duration,
    /// The shared bot's connection state (tenant resolution and per-tenant
    /// state cache); `None` without a shared bot.
    shared: Option<ConnectionState>,
}

impl DiscordDispatch {
    /// Each tenant's services come from `factory` (as for a gateway
    /// connection); bot clients from `apis`; interaction answers go through
    /// `replies`. Interactions older than `interaction_max_age` (at most
    /// the token's 15 minutes; `Config::interaction_replay_max_age_secs`)
    /// are skipped.
    pub fn new(
        factory: Arc<dyn TenantServicesFactory>,
        apis: Arc<dyn ConnectionApis>,
        replies: Arc<dyn InteractionReplies>,
        interaction_max_age: Duration,
    ) -> Self {
        Self {
            factory,
            apis,
            replies,
            interaction_max_age,
            shared: None,
        }
    }

    /// Handles the shared bot's events: each is resolved to a tenant with
    /// `resolver`; `console_url` is linked from the direct-message
    /// workspace reply.
    pub fn with_shared(
        mut self,
        resolver: Arc<dyn TenantResolver>,
        console_url: impl Into<String>,
    ) -> Self {
        self.shared = Some(ConnectionState::Shared(SharedConnection::new(
            resolver,
            self.factory.clone(),
            console_url,
        )));
        self
    }

    /// Drops what is cached for `tenant` on the shared connection. Call it
    /// on the tenant's `bot_changed`, `suspended` and `deleted` events.
    pub fn invalidate_tenant(&self, tenant: TenantId) {
        if let Some(ConnectionState::Shared(shared)) = &self.shared {
            shared.cache().invalidate(tenant);
        }
    }

    fn routing(&self, connection: Connection) -> Option<Routing<'_>> {
        match connection {
            Connection::Own(tenant) => Some(Routing::Own(ConnectionState::Own(Arc::new(
                TenantState::new(Some(tenant), self.factory.services(tenant), None),
            )))),
            Connection::Shared => self.shared.as_ref().map(Routing::Shared),
        }
    }

    /// The REST client of the bot that received the event.
    async fn bot_api(&self, connection: Connection) -> Option<Arc<dyn DiscordApi>> {
        match connection {
            Connection::Own(tenant) => self.apis.own_api(tenant).await,
            Connection::Shared => self.apis.shared_bot_api(),
        }
    }

    async fn dispatch_message(
        &self,
        event: &InboundEvent,
        connection: Connection,
    ) -> DispatchOutcome {
        let msg: DiscordMessageV1 = match serde_json::from_str(&event.payload) {
            Ok(msg) => msg,
            Err(_) => return DispatchOutcome::Skipped("bad_payload"),
        };
        let Some(routing) = self.routing(connection) else {
            tracing::warn!(event_id = %event.id, "a shared bot message, but no shared bot is configured");
            return DispatchOutcome::Skipped("no_shared_bot");
        };
        let Some(api) = self.bot_api(connection).await else {
            tracing::warn!(
                event_id = %event.id,
                connection = %event.connection,
                "the bot that received a message cannot send"
            );
            return DispatchOutcome::Skipped("bot_unavailable");
        };
        let state = routing.state();
        let message_id = msg.message_id.clone();
        match state.route_message(&*api, msg.into()).await {
            Ok(outcome) => {
                tracing::debug!(tenant_id = %state.label(), ?outcome, message_id = %message_id, "routed message");
                DispatchOutcome::Done
            }
            Err(e) => {
                tracing::warn!(tenant_id = %state.label(), error = %e, message_id = %message_id, "cannot route message");
                DispatchOutcome::Skipped("route_failed")
            }
        }
    }

    async fn dispatch_interaction(
        &self,
        event: &InboundEvent,
        connection: Connection,
    ) -> DispatchOutcome {
        let ix: DiscordInteractionV1 = match serde_json::from_str(&event.payload) {
            Ok(ix) => ix,
            Err(_) => return DispatchOutcome::Skipped("bad_payload"),
        };
        let age_ms = Utc::now()
            .timestamp_millis()
            .saturating_sub(event.event_ts_ms);
        if age_ms < 0 || age_ms as u128 > self.interaction_max_age.as_millis() {
            return DispatchOutcome::Skipped("interaction_expired");
        }
        let Some(routing) = self.routing(connection) else {
            tracing::warn!(event_id = %event.id, "a shared bot interaction, but no shared bot is configured");
            return DispatchOutcome::Skipped("no_shared_bot");
        };
        let state = routing.state();
        match &ix.data {
            InteractionDataV1::Command { name, options } => {
                let text = run_command(state, &ix, name, options).await;
                if let Err(e) = self.replies.edit_original(&ix, &text).await {
                    tracing::warn!(tenant_id = %state.label(), interaction_id = %ix.interaction_id, error = %e, "cannot answer a command");
                }
            }
            InteractionDataV1::Component {
                message_id,
                custom_id,
            } => {
                let press = ButtonPress {
                    guild_id: ix.guild_id.clone(),
                    channel_id: ix.channel_id.clone(),
                    message_id: message_id.clone(),
                    user_id: ix.user_id.clone(),
                    role_ids: ix.role_ids.clone(),
                    custom_id: custom_id.clone(),
                };
                let response = state.handle_button(&press).await;
                self.answer_button(state, connection, &ix, &press, response)
                    .await;
            }
        }
        DispatchOutcome::Done
    }

    /// Shows a button's outcome: the answer through the interaction
    /// webhook, then the card edit and thread reply through the bot.
    async fn answer_button(
        &self,
        state: &ConnectionState,
        connection: Connection,
        ix: &DiscordInteractionV1,
        press: &ButtonPress,
        response: ButtonResponse,
    ) {
        let tenant = state.label();
        let (edit, reply) = match response {
            ButtonResponse::Ignore => return,
            ButtonResponse::Notice(text) => {
                if let Err(e) = self.replies.follow_up(ix, &text).await {
                    tracing::warn!(tenant_id = %tenant, error = %e, "cannot answer a button press");
                }
                (None, None)
            }
            ButtonResponse::UpdateCard { card, reply } => {
                match self.replies.edit_original_card(ix, &card).await {
                    Ok(()) => (None, reply),
                    Err(e) => {
                        tracing::warn!(tenant_id = %tenant, error = %e, "cannot update the card through the interaction; editing it with the bot");
                        (Some(card), reply)
                    }
                }
            }
            ButtonResponse::NoticeAndCard { notice, card } => {
                if let Err(e) = self.replies.follow_up(ix, &notice).await {
                    tracing::warn!(tenant_id = %tenant, error = %e, "cannot answer a button press");
                }
                (Some(card), None)
            }
        };
        if edit.is_none() && reply.is_none() {
            return;
        }
        let Some(api) = self.bot_api(connection).await else {
            tracing::warn!(tenant_id = %tenant, "cannot show a proposal decision: the bot cannot send");
            return;
        };
        if let Some(card) = edit
            && let Err(e) = api
                .edit_card(&press.channel_id, &press.message_id, &card)
                .await
        {
            tracing::warn!(tenant_id = %tenant, error = %e, "cannot update a proposal card");
        }
        if let Some(text) = reply
            && let Err(e) = api.reply(&press.channel_id, &press.message_id, &text).await
        {
            tracing::warn!(tenant_id = %tenant, error = %e, "cannot reply to a proposal decision");
        }
    }
}

#[async_trait]
impl InboundDispatch for DiscordDispatch {
    async fn dispatch(&self, event: InboundEvent) -> DispatchOutcome {
        if event.payload_v != DISCORD_PAYLOAD_V {
            return DispatchOutcome::Skipped("unknown_payload_version");
        }
        let Some(connection) = parse_connection(&event.connection) else {
            return DispatchOutcome::Skipped("unknown_connection");
        };
        match event.kind.as_str() {
            KIND_MESSAGE => self.dispatch_message(&event, connection).await,
            KIND_COMMAND | KIND_COMPONENT => self.dispatch_interaction(&event, connection).await,
            _ => DispatchOutcome::Skipped("unknown_kind"),
        }
    }
}

/// The reply to a slash command, with the same checks and texts as when
/// the gateway ran the commands itself. `/new` waits for a run in progress
/// in the conversation.
pub async fn run_command(
    state: &ConnectionState,
    ix: &DiscordInteractionV1,
    name: &str,
    options: &std::collections::BTreeMap<String, String>,
) -> String {
    let opt = |key: &str| options.get(key).cloned();
    let id = || opt("id").unwrap_or_default();
    let schedule_cmd = match name {
        "agent bind" | "agent unbind" => None,
        "schedule add" => Some(ScheduleCommand::Add {
            cron: opt("cron").unwrap_or_default(),
            timezone: opt("tz"),
            prompt: opt("prompt").unwrap_or_default(),
        }),
        "schedule list" => Some(ScheduleCommand::List),
        "schedule pause" => Some(ScheduleCommand::Pause(id())),
        "schedule resume" => Some(ScheduleCommand::Resume(id())),
        "schedule delete" => Some(ScheduleCommand::Delete(id())),
        "schedule run" => Some(ScheduleCommand::Run(id())),
        "new" => return new_conversation(state, ix).await,
        _ => {
            tracing::warn!(interaction_id = %ix.interaction_id, command = %name, "unknown command");
            return UNKNOWN_COMMAND.to_owned();
        }
    };

    // Guild commands: the tenant serving the guild, the text channel (the
    // parent when run in a thread) and the invoker.
    let guild = ix.guild_id.clone().unwrap_or_default();
    let tenant = match state.guild_command_state(&guild).await {
        Ok(tenant) => tenant,
        Err(text) => return text,
    };
    let (channel, in_thread) = match &ix.thread_parent_id {
        Some(parent) => (parent.clone(), true),
        None => (ix.channel_id.clone(), false),
    };
    let invoker = Invoker {
        guild_id: guild,
        user_id: ix.user_id.clone(),
        role_ids: ix.role_ids.clone(),
    };
    let commands = tenant.commands();
    match (name, schedule_cmd) {
        ("agent bind", _) => {
            if in_thread && commands.authorize(&invoker).await.is_ok() {
                BIND_IN_THREAD.to_owned()
            } else {
                let agent = opt("agent").unwrap_or_default();
                commands.bind(&invoker, &channel, &agent).await
            }
        }
        ("agent unbind", _) => {
            if in_thread && commands.authorize(&invoker).await.is_ok() {
                UNBIND_IN_THREAD.to_owned()
            } else {
                commands.unbind(&invoker, &channel).await
            }
        }
        (_, Some(cmd)) => commands.schedule(&invoker, &channel, cmd).await,
        (_, None) => UNKNOWN_COMMAND.to_owned(),
    }
}

/// `/new`: direct messages only, by an owner of the tenant the user's
/// direct messages go to.
async fn new_conversation(state: &ConnectionState, ix: &DiscordInteractionV1) -> String {
    if ix.guild_id.is_some() {
        return NEW_ONLY_IN_DMS.to_owned();
    }
    let tenant = match state.dm_command_state(&ix.user_id).await {
        Ok(tenant) => tenant,
        Err(text) => return text,
    };
    if let Err(text) = tenant.commands().authorize_owner(&ix.user_id).await {
        return text;
    }
    let owner = Author {
        id: ix.user_id.clone(),
        display_name: ix.user_display_name.clone(),
    };
    new_direct_conversation(tenant.handler().as_ref(), &owner, &ix.channel_id).await
}

#[cfg(test)]
mod tests;
