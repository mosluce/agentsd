//! Public pages: OAuth start and callback (design D5).
//!
//! Flow: console "Connect Google Calendar" → signed link → [`CONNECT_PATH`]
//! (verifies the signed link, redirects to Google with PKCE and the single
//! `calendar.app.created` scope) → [`CALLBACK_PATH`] (exchanges the code and
//! stores the encrypted refresh token for the link's agent; no calendar is
//! created, gcal-multi-calendar D2) → back to the console page in the link
//! with `?google=` (connectors-to-console D3).

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use agents_core::{AgentKey, TenantId};
use agents_store::{AgentRecord, AgentStore};
use agents_store::{EventDetail, GoogleService, NewSecurityEvent, SecurityEventKind};
use agents_web::ClientIp;
use agents_web::signed_link::{self, LinkError};
use axum::Extension;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;

use crate::Inner;
use crate::calendars::MAX_SUMMARY_CHARS;
use crate::settings::{CALENDAR_APP_CREATED_SCOPE, CONNECTOR_ID};
use agents_google_oauth::{PendingAuthorization, pkce_pair};

pub const CONNECT_PATH: &str = "/calendar/connect";
pub const CALLBACK_PATH: &str = "/calendar/callback";

pub(crate) const PURPOSE_CONNECT: &str = "gcal-connect";

const STATE_COOKIE: &str = "gcal_oauth_state";
const COOKIE_PATH: &str = "/calendar";

pub(crate) fn router(inner: Arc<Inner>) -> Router {
    Router::new()
        .route(CONNECT_PATH, get(connect))
        .route(CALLBACK_PATH, get(callback))
        .with_state(inner)
}

#[derive(Deserialize)]
struct LinkQuery {
    #[serde(default)]
    t: String,
}

const INTERNAL: &str = "Something went wrong. Please try again later.";

/// The agent `key` of `tenant` (never an agent of another tenant), if the
/// `gcal` connector is enabled for it; the error is a user-facing reason.
async fn resolve_agent(
    inner: &Inner,
    tenant: TenantId,
    key: AgentKey,
) -> Result<(AgentRecord, AgentStore), &'static str> {
    let record = inner
        .store
        .tenant(tenant)
        .agent_record(key)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "store error while resolving link agent");
            INTERNAL
        })?
        .ok_or("This link is not valid.")?;
    if !record
        .definition
        .connectors
        .iter()
        .any(|c| c == CONNECTOR_ID)
    {
        return Err("Google Calendar is not enabled for this agent.");
    }
    let store = inner
        .agent_store(tenant, key)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "store error while resolving link agent");
            INTERNAL
        })?
        .ok_or("This link is not valid.")?;
    Ok((record, store))
}

fn invalid_link_page(why: &str) -> Response {
    page(
        StatusCode::FORBIDDEN,
        "Link invalid",
        &format!("{why} {RESTART}"),
    )
}

/// How to start over; never mentions Discord commands or URLs.
const RESTART: &str = "Open the agent's Google services page in the web console and start again.";

/// Redirect to the console page `return_to` with `result`.
fn back_to_console(return_to: &str, result: &str) -> Response {
    no_store(Redirect::to(&signed_link::with_result(return_to, result)).into_response())
}

/// Verify the `/calendar connect` link and redirect to Google's consent
/// screen.
async fn connect(State(inner): State<Arc<Inner>>, Query(q): Query<LinkQuery>) -> Response {
    let link = match signed_link::verify(&q.t, inner.settings.link_key(), SystemTime::now()) {
        Ok(l) if l.purpose == PURPOSE_CONNECT => l,
        Ok(_) => return invalid_link_page("This link is not valid here."),
        Err(LinkError::Expired) => return invalid_link_page("This link has expired."),
        Err(LinkError::Malformed | LinkError::BadSignature) => {
            return invalid_link_page("This link is not valid.");
        }
    };
    if let Err(why) = resolve_agent(&inner, link.tenant_id, link.agent_key).await {
        return invalid_link_page(why);
    }
    let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let (verifier, challenge) = pkce_pair();
    let ttl = inner.pending.ttl();
    let stored = inner.pending.insert(
        state.clone(),
        PendingAuthorization {
            tenant: link.tenant_id,
            agent: link.agent_key,
            discord_user_id: link.discord_user_id,
            verifier,
            return_to: link.return_to,
            // Connecting never creates or names a calendar
            // (gcal-multi-calendar D2): a name in an old link is ignored.
            calendar_name: None,
        },
    );
    if !stored {
        return page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Try again later",
            "Too many authorizations are in progress. Please try again in a few minutes.",
        );
    }
    let url = inner.oauth.authorize_url(
        &inner.settings.redirect_uri(),
        &[CALENDAR_APP_CREATED_SCOPE],
        &state,
        &challenge,
    );
    let mut resp = Redirect::to(url.as_str()).into_response();
    let cookie = state_cookie(&inner, &state, ttl);
    resp.headers_mut().insert(header::SET_COOKIE, cookie);
    no_store(resp)
}

#[derive(Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// Google's redirect back: exchange the code, store the credential for the
/// agent the original signed link named. No calendar is created here: the
/// agent creates its calendars when it needs them (gcal-multi-calendar D2).
async fn callback(
    State(inner): State<Arc<Inner>>,
    client_ip: Option<Extension<ClientIp>>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let restart = RESTART;
    let Some(state) = q.state.filter(|s| !s.is_empty()) else {
        return page(StatusCode::BAD_REQUEST, "Invalid request", restart);
    };
    // The state must come back to the browser that started the flow.
    if cookie(&headers, STATE_COOKIE).as_deref() != Some(state.as_str()) {
        return page(
            StatusCode::FORBIDDEN,
            "Authorization failed",
            &format!("This authorization was started in another browser or has expired. {restart}"),
        );
    }
    let Some(pending) = inner.pending.take(&state) else {
        return page(
            StatusCode::FORBIDDEN,
            "Authorization expired",
            &format!("This authorization has expired or was already used. {restart}"),
        );
    };
    let finish = |resp: Response| clear_state_cookie(&inner, resp);
    // With a console page to return to, every outcome goes back there; the
    // console explains it in the member's language.
    let return_to = pending.return_to.clone();
    let fail = |status: StatusCode, title: &str, message: &str| match &return_to {
        Some(r) => finish(back_to_console(r, signed_link::results::CALENDAR_ERROR)),
        None => finish(page(status, title, message)),
    };
    if q.error.is_some() {
        return match &return_to {
            Some(r) => finish(back_to_console(r, signed_link::results::CALENDAR_CANCELLED)),
            None => finish(page(
                StatusCode::OK,
                "Authorization cancelled",
                "Google Calendar was not connected. You can close this page.",
            )),
        };
    }
    let Some(code) = q.code.filter(|c| !c.is_empty()) else {
        return fail(StatusCode::BAD_REQUEST, "Invalid request", restart);
    };
    // The agent must still exist in the tenant the signed link named, with
    // the connector still enabled.
    let (record, agent) = match resolve_agent(&inner, pending.tenant, pending.agent).await {
        Ok(a) => a,
        Err(why) => {
            return match &return_to {
                Some(r) => finish(back_to_console(r, signed_link::results::CALENDAR_ERROR)),
                None => finish(invalid_link_page(why)),
            };
        }
    };
    let tokens = match inner
        .oauth
        .exchange_code(&code, &pending.verifier, &inner.settings.redirect_uri())
        .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(agent = %agent.key(), error = %e, "Google code exchange failed");
            return fail(
                StatusCode::BAD_GATEWAY,
                "Authorization failed",
                &format!("Google did not accept the authorization. {restart}"),
            );
        }
    };
    if !tokens
        .scopes
        .iter()
        .any(|s| s == CALENDAR_APP_CREATED_SCOPE)
    {
        return fail(
            StatusCode::FORBIDDEN,
            "Calendar access not granted",
            &format!(
                "Permission to create and manage the agent's own calendar was not granted. {restart}"
            ),
        );
    }
    let Some(refresh_token) = tokens.refresh_token else {
        return fail(
            StatusCode::BAD_GATEWAY,
            "Authorization failed",
            &format!("Google did not return a long-lived authorization. {restart}"),
        );
    };
    if let Err(e) = agent
        .save_calendar_credential(&inner.settings.master_key, &refresh_token)
        .await
    {
        tracing::error!(agent = %agent.key(), error = %e, "cannot save Calendar credential");
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Authorization failed",
            "The authorization could not be saved. Please try again later.",
        );
    }
    inner
        .tokens
        .put(&agent, tokens.access_token.clone(), tokens.expires_in)
        .await;
    tracing::info!(agent = %agent.key(), user = %pending.discord_user_id, "Google Calendar connected");
    if let Some(log) = inner.security_log.get() {
        log.record(
            NewSecurityEvent::new(SecurityEventKind::GoogleConnected)
                .tenant(pending.tenant)
                .actor(pending.discord_user_id.clone())
                .ip(client_ip.map(|Extension(ip)| ip.0))
                .detail(EventDetail {
                    google_service: Some(GoogleService::Calendar),
                    agent: Some(agent.slug().to_string()),
                    ..EventDetail::default()
                }),
        );
    }

    // The console page lists the agent's recorded calendars from the store.
    if let Some(r) = &return_to {
        return finish(back_to_console(r, signed_link::results::CALENDAR_CONNECTED));
    }
    let name = display_name(&record);
    finish(page(
        StatusCode::OK,
        "Google Calendar connected",
        &format!(
            "Agent {name} can now use Google Calendar and creates its own calendars when it \
             needs them. You can close this page."
        ),
    ))
}

/// The agent's display name (its slug when the name is blank), bounded.
fn display_name(record: &AgentRecord) -> String {
    let name = record.definition.name.trim();
    let name = if name.is_empty() {
        record.slug().as_str()
    } else {
        name
    };
    name.chars().take(MAX_SUMMARY_CHARS).collect()
}

// ---- helpers -------------------------------------------------------------

fn no_store(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

const STYLE: &str = "body{font-family:system-ui,sans-serif;max-width:40rem;margin:3rem auto;\
                     padding:0 1rem;line-height:1.5}";

fn page(status: StatusCode, title: &str, message: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{t}</title><style>{STYLE}</style></head>\
         <body><h1>{t}</h1><p>{m}</p></body></html>",
        t = escape_html(title),
        m = escape_html(message),
    );
    no_store((status, Html(html)).into_response())
}

fn cookie_attrs(inner: &Inner) -> String {
    let secure = if inner.settings.public_url.scheme() == "https" {
        "; Secure"
    } else {
        ""
    };
    format!("; Path={COOKIE_PATH}; HttpOnly; SameSite=Lax{secure}")
}

fn state_cookie(inner: &Inner, state: &str, ttl: Duration) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{STATE_COOKIE}={state}; Max-Age={}{}",
        ttl.as_secs(),
        cookie_attrs(inner)
    ))
    .expect("cookie value is ASCII")
}

fn clear_state_cookie(inner: &Inner, mut resp: Response) -> Response {
    let value = HeaderValue::from_str(&format!(
        "{STATE_COOKIE}=; Max-Age=0{}",
        cookie_attrs(inner)
    ))
    .expect("cookie value is ASCII");
    resp.headers_mut().append(header::SET_COOKIE, value);
    resp
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_lookup() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; gcal_oauth_state=xyz; gdrive_oauth_state=d"),
        );
        assert_eq!(cookie(&h, STATE_COOKIE).as_deref(), Some("xyz"));
        assert_eq!(cookie(&h, "c"), None);
    }

    #[test]
    fn html_is_escaped() {
        assert_eq!(
            escape_html("<b a=\"x\">&'"),
            "&lt;b a=&quot;x&quot;&gt;&amp;&#39;"
        );
    }
}
