//! One-click install of the platform shared bot (shared-discord-bot D4).
//!
//! * `GET /console/w/{ws}/discord/install` (any member — every member is an
//!   owner or an admin): only for a `shared` mode workspace while the
//!   shared bot is enabled and has capacity. Stores a random, single-use
//!   `state` (hashed) bound to the console session and the workspace,
//!   valid for 10 minutes, and redirects to Discord's authorize page with
//!   scope `bot applications.commands`, the bot permissions of
//!   [`INVITE_PERMISSIONS`] and `response_type=code`.
//! * `GET /console/discord/install/callback` consumes the state first (so it
//!   can never be used twice), requires the same session and workspace,
//!   exchanges the code (client secret as for sign-in) and trusts only the
//!   `guild` object of the token response; a `guild_id` query parameter is
//!   only compared with it. The access token is dropped unread. Then it
//!   claims the guild for the workspace and returns to the servers page
//!   with a one-time message. A refused claim makes the shared bot leave
//!   the guild unless another workspace claimed it.
//!
//! Both are GET routes with side effects, so they charge the per-session
//! console rate limit themselves (the session layer only limits non-GET
//! requests).
//!
//! The `state` sent to Discord is `{workspace id}.{random token}`: the
//! callback learns the workspace from it, and the stored binding (hash of
//! the session id hash and the workspace id) makes a changed workspace part
//! as useless as a changed token.

use agents_core::{TenantId, TenantStatus};
use agents_store::{BotMode, ClaimOutcome, SecurityEventKind, StoreError};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Duration;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::bot::INVITE_PERMISSIONS;
use super::members::is_snowflake;
use super::security::{ct_eq, random_token, sha256};
use super::servers::MAX_SERVERS;
use super::session::{ReqCtx, Session, rate_limit};
use super::view::{self, Flash, set_flash};
use super::workspace::{Ws, shared_state};
use super::{App, ConsoleEvent, Message};

/// Lifetime of a pending install.
const STATE_TTL: Duration = Duration::minutes(10);

/// Path of the install callback (registered as a redirect URI of the
/// console's Discord application).
pub const CALLBACK_PATH: &str = "/console/discord/install/callback";

/// Hash binding an install state to the console session and workspace.
fn binding(session: &Session, tenant: TenantId) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(b"agents-console-install\0");
    h.update(&session.id_hash);
    h.update(b"\0");
    h.update(tenant.to_string().as_bytes());
    h.finalize().to_vec()
}

fn redirect_uri(app: &App) -> url::Url {
    app.deps
        .public_url
        .join(CALLBACK_PATH)
        .unwrap_or_else(|_| app.deps.public_url.clone())
}

/// `GET /console/w/{ws}/discord/install`: start the install.
pub(crate) async fn start(ws: Ws) -> Response {
    if let Some(limited) = rate_limit(
        &ws.app,
        &ws.ctx,
        &ws.url("/discord/install"),
        Some(ws.tenant.id),
    )
    .await
    {
        return limited;
    }
    let tr = ws.tr();
    match ws.store().bot_mode().await {
        Ok(BotMode::Shared) => {}
        Ok(BotMode::Own) => {
            // The workspace uses its own bot (design D4).
            return view::message(
                &ws.app,
                &ws.ctx,
                StatusCode::CONFLICT,
                tr.t("servers-install-own-title"),
                tr.t("servers-install-own-body"),
                Some((tr.t("nav-bot"), ws.url("/bot"))),
            )
            .await;
        }
        Err(e) => return ws.internal_error(&e).await,
    }
    let shared = match shared_state(&ws.app, ws.tenant.id).await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let Some(shared) = shared else {
        // No shared bot on this platform: only an own bot works.
        return view::message(
            &ws.app,
            &ws.ctx,
            StatusCode::CONFLICT,
            tr.t("servers-install-unavailable-title"),
            tr.t("servers-install-unavailable-body"),
            Some((tr.t("nav-bot"), ws.url("/bot"))),
        )
        .await;
    };
    if shared.capacity_full {
        return ws
            .redirect_with(
                "/servers",
                Flash::warning(Message::new("servers-flash-install-capacity")),
            )
            .await;
    }
    let state = format!("{}.{}", ws.tenant.id, random_token());
    let now = ws.app.now();
    if let Err(e) = ws
        .app
        .store()
        .console()
        .create_oauth_state(
            &sha256(state.as_bytes()),
            &binding(&ws.session, ws.tenant.id),
            &agents_store::OAuthFlow {
                provider: agents_store::IdentityKind::Discord,
                intent: agents_store::OAuthIntent::Install,
                nonce_hash: None,
                session_hash: None,
            },
            now,
            now + STATE_TTL,
        )
        .await
    {
        return ws.internal_error(&e).await;
    }
    let oauth = &ws.app.deps.oauth;
    let mut url = match url::Url::parse(&oauth.authorize_url) {
        Ok(u) => u,
        Err(e) => return ws.internal_error(&e).await,
    };
    url.query_pairs_mut()
        .append_pair("client_id", &oauth.client_id)
        .append_pair("scope", "bot applications.commands")
        .append_pair("permissions", &INVITE_PERMISSIONS.to_string())
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect_uri(&ws.app).as_str())
        .append_pair("state", &state);
    tracing::info!(tenant = %ws.tenant.id, "console started shared bot install");
    Redirect::to(url.as_str()).into_response()
}

#[derive(Deserialize)]
pub(crate) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    /// The guild Discord appends; only compared with the token response.
    guild_id: Option<String>,
}

/// Why the token exchange failed (for logs; never contains secrets).
#[derive(Debug, thiserror::Error)]
enum ExchangeError {
    #[error("token exchange failed: HTTP {0}")]
    Status(u16),
    #[error("discord request failed: {0}")]
    Http(String),
    #[error("the token response has no guild")]
    NoGuild,
}

#[derive(Deserialize)]
struct TokenGuild {
    id: String,
    #[serde(default)]
    name: String,
}

/// The token response of a `bot` scope grant. The access token is not
/// even deserialized: only the guild is needed.
#[derive(Deserialize)]
struct TokenResponse {
    guild: Option<TokenGuild>,
}

/// Exchanges the code and returns the guild the bot was added to.
async fn exchange(app: &App, code: &str) -> Result<TokenGuild, ExchangeError> {
    let oauth = &app.deps.oauth;
    let base = oauth.api_base.trim_end_matches('/');
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("redirect_uri", redirect_uri(app).as_str())
        .append_pair("client_id", &oauth.client_id)
        .append_pair("client_secret", oauth.client_secret.expose())
        .finish();
    let resp = app
        .http
        .post(format!("{base}/oauth2/token"))
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(form)
        .send()
        .await
        .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
    if !resp.status().is_success() {
        return Err(ExchangeError::Status(resp.status().as_u16()));
    }
    let token: TokenResponse = resp
        .json()
        .await
        .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
    token.guild.ok_or(ExchangeError::NoGuild)
}

/// The 400 page of a rejected callback (unknown, used, expired or foreign
/// state). Nothing was claimed.
async fn state_error(app: &App, ctx: &ReqCtx) -> Response {
    let tr = ctx.tr;
    view::message(
        app,
        ctx,
        StatusCode::BAD_REQUEST,
        tr.t("servers-install-state-title"),
        tr.t("servers-install-state-body"),
        Some((tr.t("error-404-action"), "/console".into())),
    )
    .await
}

/// 303 to the workspace's servers page with a one-time message.
async fn back_to_servers(app: &App, session: &Session, tenant: TenantId, flash: Flash) -> Response {
    set_flash(app, session, &flash).await;
    Redirect::to(&format!("/console/w/{tenant}/servers")).into_response()
}

/// After a successful install: 303 to the setup guide while the shared
/// setup is unfinished (no agent or no channel binding yet), otherwise to
/// the servers page, with a one-time message.
async fn after_install(app: &App, session: &Session, tenant: TenantId, flash: Flash) -> Response {
    let ts = app.store().tenant(tenant);
    let unfinished = match (ts.list_agents().await, ts.count_channel_bindings().await) {
        (Ok(agents), Ok(bindings)) => agents.is_empty() || bindings == 0,
        // The claim already succeeded: on a lookup error just fall back to
        // the servers page.
        _ => false,
    };
    if !unfinished {
        return back_to_servers(app, session, tenant, flash).await;
    }
    set_flash(app, session, &flash).await;
    Redirect::to(&format!("/console/w/{tenant}/setup")).into_response()
}

/// `GET /console/discord/install/callback`.
pub(crate) async fn callback(
    State(app): State<App>,
    ctx: ReqCtx,
    Query(q): Query<CallbackQuery>,
) -> Response {
    // Consume the state first, whatever else is wrong.
    let state = q.state.as_deref().filter(|s| !s.is_empty());
    let consumed = match state {
        Some(state) => match app
            .store()
            .console()
            .consume_oauth_state(&sha256(state.as_bytes()))
            .await
        {
            Ok(v) => v,
            Err(e) => return view::internal_error(&app, &ctx, &e).await,
        },
        None => None,
    };
    let Some(session) = ctx.session().cloned() else {
        return ctx.login_redirect();
    };
    if let Some(limited) = rate_limit(&app, &ctx, CALLBACK_PATH, None).await {
        return limited;
    }
    let tenant = state
        .and_then(|s| s.split_once('.'))
        .and_then(|(t, _)| t.parse::<TenantId>().ok());
    // Only an install flow's state is accepted here (not a sign-in's).
    let consumed = consumed
        .filter(|p| p.flow.intent == agents_store::OAuthIntent::Install)
        .map(|p| (p.binding_hash, p.expires_at));
    let (Some((stored, expires_at)), Some(tenant)) = (consumed, tenant) else {
        tracing::info!("shared bot install rejected: unknown or used state");
        return state_error(&app, &ctx).await;
    };
    if !ct_eq(&stored, &binding(&session, tenant)) || app.now() >= expires_at {
        tracing::info!("shared bot install rejected: state of another session or expired");
        return state_error(&app, &ctx).await;
    }
    if q.error.is_some() {
        // `access_denied`: the user cancelled in Discord.
        return back_to_servers(
            &app,
            &session,
            tenant,
            Flash::warning(Message::new("servers-flash-install-cancelled")),
        )
        .await;
    }
    // Membership and status are re-read, as for every workspace request.
    match member_of_active(&app, &session, tenant).await {
        Ok(true) => {}
        Ok(false) => return view::not_found(&app, &ctx).await,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    }
    let shared = match shared_state(&app, tenant).await {
        Ok(s) => s,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    let Some(shared) = shared else {
        // Registered an own bot meanwhile, or the shared bot was turned off.
        return back_to_servers(
            &app,
            &session,
            tenant,
            Flash::danger(Message::new("servers-flash-install-unavailable")),
        )
        .await;
    };
    let Some(code) = q.code.as_deref().filter(|c| !c.is_empty()) else {
        return state_error(&app, &ctx).await;
    };
    let guild = match exchange(&app, code).await {
        Ok(g) if is_snowflake(&g.id) => g,
        Ok(_) => {
            tracing::warn!("shared bot install: Discord returned an invalid guild id");
            return discord_failed(&app, &session, tenant).await;
        }
        Err(e) => {
            tracing::warn!(error = %e, "shared bot install: token exchange failed");
            return discord_failed(&app, &session, tenant).await;
        }
    };
    if q.guild_id.as_deref().is_some_and(|g| g != guild.id) {
        tracing::warn!(
            tenant = %tenant,
            guild = %guild.id,
            "shared bot install rejected: guild_id parameter differs from the token response"
        );
        app.deps.bot_status.leave_if_unclaimed(&guild.id);
        return state_error(&app, &ctx).await;
    }
    let name = if guild.name.trim().is_empty() {
        guild.id.clone()
    } else {
        guild.name.clone()
    };
    let outcome = app
        .store()
        .tenant(tenant)
        .claim_guild(
            &guild.id,
            &name,
            &session.user_id,
            shared.bot.max_guilds,
            u32::try_from(MAX_SERVERS).unwrap_or(u32::MAX),
        )
        .await;
    let flash = match outcome {
        Ok(ClaimOutcome::Claimed) => {
            app.emit(ConsoleEvent::SharedGuildsChanged(tenant)).await;
            app.security_event(
                agents_store::NewSecurityEvent::new(SecurityEventKind::GuildAdded)
                    .tenant(tenant)
                    .actor(session.user_id.clone())
                    .ip(ctx.client_ip)
                    .subject(guild.id.clone()),
            );
            tracing::info!(tenant = %tenant, guild = %guild.id, "console claimed server for the shared bot");
            let flash = Flash::success(Message::new("servers-flash-installed").text("name", &name));
            return after_install(&app, &session, tenant, flash).await;
        }
        Ok(ClaimOutcome::AlreadyOwned) => {
            let flash =
                Flash::success(Message::new("servers-flash-install-already").text("name", &name));
            return after_install(&app, &session, tenant, flash).await;
        }
        Ok(refused) => {
            // Leave the guild the bot just joined, unless another workspace
            // owns it (design D4).
            app.deps.bot_status.leave_if_unclaimed(&guild.id);
            tracing::info!(tenant = %tenant, guild = %guild.id, ?refused, "shared bot install refused");
            Flash::danger(match refused {
                ClaimOutcome::TakenByOther => Message::new("servers-flash-install-taken"),
                ClaimOutcome::TenantLimit => {
                    Message::new("servers-error-limit").num("max", MAX_SERVERS as i64)
                }
                _ => Message::new("servers-flash-install-capacity"),
            })
        }
        Err(StoreError::NotFound(_)) => return view::not_found(&app, &ctx).await,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    back_to_servers(&app, &session, tenant, flash).await
}

async fn discord_failed(app: &App, session: &Session, tenant: TenantId) -> Response {
    back_to_servers(
        app,
        session,
        tenant,
        Flash::danger(Message::new("servers-flash-install-discord")),
    )
    .await
}

/// Whether the session's user is a member of `tenant` and it is active.
async fn member_of_active(
    app: &App,
    session: &Session,
    tenant: TenantId,
) -> Result<bool, StoreError> {
    Ok(app
        .store()
        .operator()
        .tenants_of_user(&session.user_id)
        .await?
        .iter()
        .any(|m| m.tenant.id == tenant && m.tenant.status == TenantStatus::Active))
}
