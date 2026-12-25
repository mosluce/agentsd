//! Discord bot page (`docs/console-ux.md` §7.8): register, replace and
//! remove the workspace's bot token, show the connection state, the
//! Message Content Intent and the invite link.
//!
//! In `shared` mode (shared-discord-bot D9) the page shows the platform
//! shared bot, its connection state and the claimed servers instead, with
//! "use your own bot (advanced)" in a collapsed section holding the token
//! form. No token of any kind is shown in that mode.
//!
//! The token is only ever read from the form and handed to the
//! registration service; it is never echoed into a page (not even after a
//! validation error), logged or put in a flash message. Pages show the
//! stored masked form (last four characters).

use agents_channel_discord::{BotConnectionState, RegisterError};
use agents_store::{BotInfo, SecurityEventKind};
use agents_tenancy::TenantEvent;
use askama::Template;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::view::{self, Flash, FormErrors, Shell, render};
use super::workspace::{
    AlertKind, AlertView, BotBadge, SharedState, Ws, WsStatus, shared_connection_badge,
};
use super::{ConsoleEvent, Message};

/// Bot permissions requested by the invite link: View Channels, Send
/// Messages, Add Reactions, Attach Files, Read Message History, Create
/// Public Threads and Send Messages in Threads (design D13; Add Reactions is
/// bit 6, added by discord-progress-feedback for status reactions).
pub const INVITE_PERMISSIONS: u64 = 309_237_746_752;

/// The invite link of application `application_id`, optionally preselecting
/// `guild_id`.
pub fn invite_url(application_id: &str, guild_id: Option<&str>) -> String {
    let mut url = format!(
        "https://discord.com/oauth2/authorize?client_id={application_id}&scope=bot+applications.commands&permissions={INVITE_PERMISSIONS}"
    );
    if let Some(g) = guild_id {
        url.push_str(&format!("&guild_id={g}&disable_guild_select=true"));
    }
    url
}

/// Pre-translated invite permission list (setup guide and bot page).
pub(crate) fn invite_permissions(tr: super::Tr) -> Vec<String> {
    [
        "setup-invite-perm-view",
        "setup-invite-perm-send",
        "setup-invite-perm-reactions",
        "setup-invite-perm-history",
        "setup-invite-perm-threads",
        "setup-invite-perm-thread-send",
        "setup-invite-perm-files",
        "setup-invite-perm-commands",
    ]
    .iter()
    .map(|k| tr.t(k))
    .collect()
}

async fn bot_changed(ws: &Ws) {
    ws.app
        .emit(ConsoleEvent::Tenant(TenantEvent::BotChanged {
            tenant_id: ws.tenant.id,
        }))
        .await;
}

#[derive(Template)]
#[template(path = "console/bot.html")]
pub struct BotPage {
    pub shell: Shell,
    pub ws_url: String,
    pub alerts: Vec<AlertView>,
    pub badge: BotBadge,
    pub info: Option<BotInfo>,
    pub initials: String,
    pub connecting: bool,
    pub last_connected: Option<String>,
    pub intent_on: bool,
    pub invite_url: Option<String>,
    pub errors: FormErrors,
    // Parameters of the shared token form and invite section.
    pub registered: bool,
    pub from_setup: bool,
    pub guide: bool,
    pub permissions: Vec<String>,
}

impl BotPage {
    /// Heading state of the shared invite section: only the setup guide
    /// numbers its sections.
    pub fn invite_step(&self) -> Option<&super::workspace::GuideStep> {
        None
    }
}

/// The bot page of a `shared` mode workspace.
#[derive(Template)]
#[template(path = "console/bot_shared.html")]
pub struct SharedBotPage {
    pub shell: Shell,
    pub ws_url: String,
    /// The workspace's state: "not added yet" or the connection state.
    pub badge: BotBadge,
    /// The shared bot's own connection state.
    pub connection: BotBadge,
    pub initials: String,
    pub last_connected: Option<String>,
    /// Claimed servers (id, name).
    pub claims: Vec<(String, String)>,
    pub capacity_full: bool,
    pub errors: FormErrors,
    // Parameters of the shared token form.
    pub registered: bool,
    pub from_setup: bool,
}

async fn render_shared(
    ws: &Ws,
    st: WsStatus,
    shared: &SharedState,
    status: StatusCode,
    errors: FormErrors,
) -> Response {
    let tr = ws.tr();
    let live = &shared.bot.view;
    let connection = shared_connection_badge(&shared.bot, tr);
    let shell = ws.shell("bot", &st).await;
    render(
        status,
        &SharedBotPage {
            initials: view::initials(shell.product),
            shell,
            ws_url: ws.url(""),
            badge: st.bot.clone(),
            connection,
            last_connected: live
                .connected_at
                .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string()),
            claims: shared
                .claims
                .iter()
                .map(|c| (c.guild_id.clone(), c.guild_name.clone()))
                .collect(),
            capacity_full: shared.capacity_full,
            errors,
            registered: false,
            from_setup: false,
        },
    )
}

async fn render_page(ws: &Ws, status: StatusCode, errors: FormErrors) -> Response {
    let tr = ws.tr();
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    if let Some(shared) = st.shared.clone() {
        return render_shared(ws, st, &shared, status, errors).await;
    }
    let live = ws.app.deps.bot_status.status(ws.tenant.id);
    let ws_url = ws.url("");
    let alerts = st
        .alerts(&ws_url, tr)
        .into_iter()
        .filter(|a| a.kind == AlertKind::Bot)
        .collect();
    let info = st.bot_info.clone();
    let shell = ws.shell("bot", &st).await;
    render(
        status,
        &BotPage {
            shell,
            alerts,
            initials: info
                .as_ref()
                .map(|b| view::initials(&b.bot_name))
                .unwrap_or_default(),
            connecting: st.bot.state == Some(BotConnectionState::Connecting),
            last_connected: live
                .connected_at
                .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string()),
            intent_on: st.bot.state != Some(BotConnectionState::IntentMissing),
            invite_url: info.as_ref().map(|b| invite_url(&b.application_id, None)),
            badge: st.bot.clone(),
            registered: info.is_some(),
            from_setup: false,
            guide: false,
            permissions: Vec::new(),
            info,
            errors,
            ws_url,
        },
    )
}

/// `GET /console/w/{ws}/bot`.
pub(crate) async fn page(ws: Ws) -> Response {
    render_page(&ws, StatusCode::OK, FormErrors::default()).await
}

#[derive(Deserialize)]
pub(crate) struct TokenForm {
    #[serde(default)]
    token: String,
    /// `setup` when submitted from the setup guide.
    #[serde(default)]
    from: String,
}

/// The form error of a failed registration and its status code.
fn register_error(e: &RegisterError) -> (StatusCode, Message) {
    match e {
        RegisterError::TokenFormat
        | RegisterError::TokenInvalid
        | RegisterError::AlreadyRegistered => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Message::new(e.message_key()),
        ),
        RegisterError::DiscordUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            Message::new("bot-error-discord-unavailable"),
        ),
        RegisterError::NotRegistered | RegisterError::Internal => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Message::new("common-error-generic"),
        ),
    }
}

/// `POST /console/w/{ws}/bot`: register or replace the token.
pub(crate) async fn register(ws: Ws, axum::Form(form): axum::Form<TokenForm>) -> Response {
    let token = form.token.trim();
    let mut errors = FormErrors::default();
    if token.is_empty() {
        errors.add("token-input", Message::new("bot-error-token-required"));
        return render_page(&ws, StatusCode::UNPROCESSABLE_ENTITY, errors).await;
    }
    match ws.app.deps.registrar.register(ws.tenant.id, token).await {
        Ok(bot) => {
            // Identifiers only: never the token (security-hardening D6).
            ws.record(
                ws.event(SecurityEventKind::BotRegistered)
                    .subject(bot.info.application_id.clone()),
            );
            bot_changed(&ws).await;
            let name = bot.info.bot_name.clone();
            let flash = if bot.message_content_intent {
                Flash::success(Message::new("bot-flash-registered").text("name", name))
            } else {
                Flash::warning(
                    Message::new("bot-flash-registered-intent-missing").text("name", name),
                )
            };
            let target = if form.from == "setup" {
                "/setup#invite"
            } else {
                "/bot"
            };
            ws.redirect_with(target, flash).await
        }
        Err(e) => {
            let (status, message) = register_error(&e);
            errors.add("token-input", message);
            render_page(&ws, status, errors).await
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct RecheckForm {
    #[serde(default)]
    from: String,
}

/// `POST /console/w/{ws}/bot/recheck`: re-reads the intent flag and asks
/// the supervisor to reconnect.
pub(crate) async fn recheck(ws: Ws, axum::Form(form): axum::Form<RecheckForm>) -> Response {
    let target = if form.from == "setup" {
        "/setup#intent"
    } else {
        "/bot"
    };
    let flash = match ws.app.deps.registrar.recheck(ws.tenant.id).await {
        Ok(bot) => {
            bot_changed(&ws).await;
            if bot.message_content_intent {
                Flash::success(Message::new("bot-flash-recheck-ok"))
            } else {
                Flash::warning(Message::new("bot-flash-recheck-off"))
            }
        }
        Err(RegisterError::NotRegistered) => {
            return Redirect::to(&ws.url("/bot")).into_response();
        }
        Err(RegisterError::TokenInvalid) => {
            // The registrar marked the bot invalid.
            bot_changed(&ws).await;
            danger(Message::new("bot-error-token-invalid"))
        }
        Err(e) => danger(register_error(&e).1),
    };
    ws.redirect_with(target, flash).await
}

fn danger(message: Message) -> Flash {
    Flash {
        tone: "danger".into(),
        message,
    }
}

#[derive(Template)]
#[template(path = "console/bot_remove.html")]
pub struct RemovePage {
    pub shell: Shell,
    pub ws_url: String,
    pub name: String,
}

/// `GET /console/w/{ws}/bot/remove`: confirmation.
pub(crate) async fn remove_page(ws: Ws) -> Response {
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let Some(info) = st.bot_info.clone() else {
        return Redirect::to(&ws.url("/bot")).into_response();
    };
    let shell = ws.shell("bot", &st).await;
    render(
        StatusCode::OK,
        &RemovePage {
            shell,
            ws_url: ws.url(""),
            name: info.bot_name,
        },
    )
}

/// `POST /console/w/{ws}/bot/remove`: deletes the token; the bot goes
/// offline.
pub(crate) async fn remove(ws: Ws) -> Response {
    // The application id is read first: the event names the removed bot.
    let application_id = match ws.store().bot().await {
        Ok(info) => info.map(|b| b.application_id),
        Err(e) => return ws.internal_error(&e).await,
    };
    match ws.store().remove_bot().await {
        Ok(true) => {
            let mut event = ws.event(SecurityEventKind::BotRemoved);
            if let Some(id) = application_id {
                event = event.subject(id);
            }
            ws.record(event);
            bot_changed(&ws).await;
            tracing::info!(tenant = %ws.tenant.id, "console removed bot");
            ws.redirect_with("/bot", Flash::success(Message::new("bot-flash-removed")))
                .await
        }
        Ok(false) => Redirect::to(&ws.url("/bot")).into_response(),
        Err(e) => ws.internal_error(&e).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_links() {
        assert_eq!(
            invite_url("42", None),
            "https://discord.com/oauth2/authorize?client_id=42&scope=bot+applications.commands&permissions=309237746752"
        );
        assert!(invite_url("42", Some("7")).ends_with("&guild_id=7&disable_guild_select=true"));
    }
}
