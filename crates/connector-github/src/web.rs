//! Public routes of the connect flow (github-connector D2):
//!
//! console "Connect GitHub" → signed link → [`CONNECT_PATH`] (verifies the
//! link, remembers a one-time `state` bound to this browser by a cookie and
//! to the link's agent, redirects to GitHub's authorization page for the
//! App) → [`CALLBACK_PATH`] with a code: the platform lists the App's
//! installations the member can access and shows a chooser (one button per
//! account, posting to [`CHOOSE_PATH`], plus a link to install on another
//! account), or goes straight to the installation page when there are none
//! → the chosen (or newly installed) installation is checked with the user
//! token and stored → back to the console page in the link with the
//! outcome.
//!
//! The `installation_id` GitHub sends back, or the chooser posts, is never
//! trusted on its own.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use agents_core::{AgentKey, TenantId};
use agents_store::{
    AgentStore, EventDetail, GithubConnectionInfo, GithubRefusal, NewSecurityEvent,
    SecurityEventKind,
};
use agents_web::ClientIp;
use agents_web::signed_link::{self, LinkError, results};
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;

use crate::service::Service;
use crate::settings::CONNECTOR_ID;
use crate::user::{OAuthError, TokenGrant, exchange_code};
use crate::verify::{VerifiedInstallation, VerifyError, app_installations, verify_installation};

pub const CONNECT_PATH: &str = "/github/connect";
/// Set as the App's "Callback URL" (and "Setup URL") at GitHub.
pub const CALLBACK_PATH: &str = "/github/callback";
/// The chooser's form target (an installation the member already has).
pub const CHOOSE_PATH: &str = "/github/choose";
/// Purpose of the console's signed connect link.
pub const PURPOSE_CONNECT: &str = "github-connect";

const STATE_COOKIE: &str = "github_oauth_state";
/// Most connect flows waiting for GitHub at once.
const MAX_PENDING: usize = 1024;

/// How to start over; never mentions URLs or commands.
const RESTART: &str = "Open the agent's GitHub page in the web console and start again.";

/// A connect flow waiting for GitHub's callback.
#[derive(Debug, Clone)]
pub(crate) struct Pending {
    tenant: TenantId,
    agent: AgentKey,
    /// The member who started it (person id).
    actor: String,
    return_to: Option<String>,
    expires: Instant,
    step: Step,
}

/// Where a connect flow is.
#[derive(Debug, Clone)]
enum Step {
    /// Sent to the authorization page: the code comes back alone.
    Authorize,
    /// Sent to the installation page (no installation yet, or the
    /// chooser's "another account" link).
    Install,
    /// GitHub reported this installation without a code (its settings page
    /// was saved): authorizing next; checked like any other.
    Remembered(i64),
    /// The chooser is shown with this authorization (kept in memory only,
    /// until the member picks an installation or the state expires).
    Choose(TokenGrant),
}

/// One-time states of connect flows in progress.
#[derive(Default)]
pub(crate) struct PendingConnects {
    map: Mutex<HashMap<String, Pending>>,
}

impl PendingConnects {
    fn insert(&self, state: String, p: Pending) -> bool {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        m.retain(|_, v| v.expires > now);
        if m.len() >= MAX_PENDING {
            return false;
        }
        m.insert(state, p);
        true
    }

    /// The flow of `state`, once; `None` if unknown, used or expired.
    fn take(&self, state: &str) -> Option<Pending> {
        let p = self
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(state)?;
        (p.expires > Instant::now()).then_some(p)
    }
}

pub(crate) fn router(service: Arc<Service>) -> Router {
    Router::new()
        .route(CONNECT_PATH, get(connect))
        .route(CALLBACK_PATH, get(callback))
        .route(CHOOSE_PATH, post(choose))
        .with_state(service)
}

#[derive(Deserialize)]
struct LinkQuery {
    #[serde(default)]
    t: String,
}

/// The agent `key` of `tenant` (never one of another tenant) with the
/// `github` connector enabled; the error is a user-facing reason.
async fn resolve_agent(
    service: &Service,
    tenant: TenantId,
    key: AgentKey,
) -> Result<AgentStore, &'static str> {
    const INTERNAL: &str = "Something went wrong. Please try again later.";
    let tenant_store = service.store.tenant(tenant);
    let record = tenant_store
        .agent_record(key)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "store error while resolving GitHub link agent");
            INTERNAL
        })?
        .ok_or("This link is not valid.")?;
    if !record
        .definition
        .connectors
        .iter()
        .any(|c| c == CONNECTOR_ID)
    {
        return Err("GitHub is not enabled for this agent.");
    }
    tenant_store.agent(key).await.map_err(|e| {
        tracing::error!(error = %e, "store error while resolving GitHub link agent");
        INTERNAL
    })
}

/// Verify the console's connect link and send the member to GitHub.
async fn connect(State(service): State<Arc<Service>>, Query(q): Query<LinkQuery>) -> Response {
    let settings = &service.settings;
    let link = match signed_link::verify(&q.t, settings.link_key(), SystemTime::now()) {
        Ok(l) if l.purpose == PURPOSE_CONNECT => l,
        Ok(_) => return page(StatusCode::FORBIDDEN, "Link invalid", RESTART),
        Err(LinkError::Expired) => {
            return page(
                StatusCode::FORBIDDEN,
                "Link expired",
                &format!("This link has expired. {RESTART}"),
            );
        }
        Err(_) => return page(StatusCode::FORBIDDEN, "Link invalid", RESTART),
    };
    if let Err(why) = resolve_agent(&service, link.tenant_id, link.agent_key).await {
        return page(
            StatusCode::FORBIDDEN,
            "Link invalid",
            &format!("{why} {RESTART}"),
        );
    }
    let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let stored = service.pending.insert(
        state.clone(),
        Pending {
            tenant: link.tenant_id,
            agent: link.agent_key,
            actor: link.discord_user_id,
            return_to: link.return_to,
            expires: Instant::now() + settings.link_ttl,
            step: Step::Authorize,
        },
    );
    if !stored {
        return busy();
    }
    with_state_cookie(
        &service,
        &state,
        Redirect::to(settings.authorize_url(&state).as_str()).into_response(),
    )
}

fn busy() -> Response {
    page(
        StatusCode::SERVICE_UNAVAILABLE,
        "Try again later",
        "Too many connections are in progress. Please try again in a few minutes.",
    )
}

fn with_state_cookie(service: &Service, state: &str, mut resp: Response) -> Response {
    resp.headers_mut().insert(
        header::SET_COOKIE,
        state_cookie(service, state, service.settings.link_ttl),
    );
    no_store(resp)
}

/// Continues `pending` under a fresh state at `step`; `None` when too many
/// flows are waiting.
fn next_state(service: &Service, pending: Pending, step: Step) -> Option<String> {
    let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    service
        .pending
        .insert(
            state.clone(),
            Pending {
                step,
                expires: Instant::now() + service.settings.link_ttl,
                ..pending
            },
        )
        .then_some(state)
}

#[derive(Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    installation_id: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// GitHub's redirect back after installing (or requesting) the App.
async fn callback(
    State(service): State<Arc<Service>>,
    client_ip: Option<Extension<ClientIp>>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let Some(state) = q.state.clone().filter(|s| !s.is_empty()) else {
        return page(StatusCode::BAD_REQUEST, "Invalid request", RESTART);
    };
    // The state must come back to the browser that started the flow.
    if cookie(&headers, STATE_COOKIE).as_deref() != Some(state.as_str()) {
        return page(
            StatusCode::FORBIDDEN,
            "Connection failed",
            &format!("This connection was started in another browser or has expired. {RESTART}"),
        );
    }
    let Some(pending) = service.pending.take(&state) else {
        return clear_state_cookie(
            &service,
            page(
                StatusCode::FORBIDDEN,
                "Connection expired",
                &format!("This connection has expired or was already used. {RESTART}"),
            ),
        );
    };
    let code = q.code.clone().filter(|c| !c.is_empty());
    let reported = q.installation_id.as_deref().filter(|s| !s.is_empty());
    if q.error.is_none() {
        match (&pending.step, code, reported) {
            // Back from authorizing: offer the member's installations.
            (Step::Authorize, Some(code), None) => {
                return choose_or_install(&service, pending, &code).await;
            }
            // The App was already installed (GitHub showed its settings and
            // came back with `setup_action=update` but no code): get the
            // code from the authorization page, remembering the
            // installation.
            (Step::Authorize | Step::Install | Step::Choose(_), None, Some(raw)) => {
                if let Ok(id) = raw.parse::<i64>() {
                    return match next_state(&service, pending, Step::Remembered(id)) {
                        Some(state) => with_state_cookie(
                            &service,
                            &state,
                            Redirect::to(service.settings.authorize_url(&state).as_str())
                                .into_response(),
                        ),
                        None => busy(),
                    };
                }
            }
            _ => {}
        }
    }
    let ip = client_ip.map(|Extension(ip)| ip.0);
    let outcome = finish(&service, &pending, &q, ip).await;
    back(&service, &pending, outcome)
}

/// The console page of the flow with `outcome`, or a page of its own.
fn back(service: &Service, pending: &Pending, outcome: &'static str) -> Response {
    let resp = match &pending.return_to {
        Some(r) => no_store(Redirect::to(&signed_link::with_result(r, outcome)).into_response()),
        None => {
            let (status, title, message) = standalone(outcome);
            page(status, title, message)
        }
    };
    clear_state_cookie(service, resp)
}

/// Back from authorizing with `code`: exchanges it, then shows the
/// chooser of the member's installations, or sends the member to the
/// installation page when there are none.
async fn choose_or_install(service: &Service, pending: Pending, code: &str) -> Response {
    let agent = match resolve_agent(service, pending.tenant, pending.agent).await {
        Ok(a) => a,
        Err(_) => return back(service, &pending, results::GITHUB_ERROR),
    };
    let grant = match exchange(service, &agent, code).await {
        Some(g) => g,
        None => return back(service, &pending, results::GITHUB_ERROR),
    };
    let installations = match app_installations(
        &service.http,
        &service.settings,
        &grant.access_token,
    )
    .await
    {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!(agent = %agent.key(), error = %e, "cannot list GitHub installations");
            return back(service, &pending, results::GITHUB_ERROR);
        }
    };
    if installations.is_empty() {
        return match next_state(service, pending, Step::Install) {
            Some(state) => with_state_cookie(
                service,
                &state,
                Redirect::to(service.settings.install_url(&state).as_str()).into_response(),
            ),
            None => busy(),
        };
    }
    match next_state(service, pending, Step::Choose(grant)) {
        Some(state) => with_state_cookie(service, &state, chooser(service, &state, &installations)),
        None => busy(),
    }
}

/// The chooser: one button per installation, and a link to install the
/// App on another account (keeping the same flow).
fn chooser(service: &Service, state: &str, installations: &[VerifiedInstallation]) -> Response {
    let action = service.settings.public(CHOOSE_PATH);
    let mut buttons = String::new();
    for i in installations {
        let kind = match i.owner_type {
            agents_store::GithubOwnerType::Organization => "organization",
            agents_store::GithubOwnerType::User => "personal account",
        };
        buttons.push_str(&format!(
            "<form method=\"post\" action=\"{action}\">\
             <input type=\"hidden\" name=\"state\" value=\"{state}\">\
             <input type=\"hidden\" name=\"installation_id\" value=\"{id}\">\
             <button type=\"submit\">{login} <small>({kind})</small></button></form>",
            action = escape_html(action.as_str()),
            state = escape_html(state),
            id = i.installation_id,
            login = escape_html(&i.owner_login),
        ));
    }
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Choose where to connect</title><style>body{{font-family:system-ui,sans-serif;\
         max-width:36rem;margin:4rem auto;padding:0 1rem;line-height:1.5}}form{{margin:.5rem 0}}\
         button{{font:inherit;width:100%;text-align:left;padding:.75rem 1rem;cursor:pointer}}\
         </style></head><body><h1>Choose where to connect</h1>\
         <p>The agent will create its repositories in the account or organization you choose. \
         It can only use repositories it creates itself.</p>{buttons}\
         <p><a href=\"{install}\">Install the GitHub App on another account or organization</a></p>\
         </body></html>",
        install = escape_html(service.settings.install_url(state).as_str()),
    );
    (StatusCode::OK, Html(html)).into_response()
}

#[derive(Deserialize)]
struct ChooseForm {
    #[serde(default)]
    state: String,
    #[serde(default)]
    installation_id: String,
}

/// The chooser's choice: checked with the flow's own user token like an
/// installation from the callback, then stored.
async fn choose(
    State(service): State<Arc<Service>>,
    client_ip: Option<Extension<ClientIp>>,
    headers: HeaderMap,
    Form(f): Form<ChooseForm>,
) -> Response {
    if f.state.is_empty() || cookie(&headers, STATE_COOKIE).as_deref() != Some(f.state.as_str()) {
        return page(
            StatusCode::FORBIDDEN,
            "Connection failed",
            &format!("This connection was started in another browser or has expired. {RESTART}"),
        );
    }
    let Some(pending) = service.pending.take(&f.state) else {
        return clear_state_cookie(
            &service,
            page(
                StatusCode::FORBIDDEN,
                "Connection expired",
                &format!("This connection has expired or was already used. {RESTART}"),
            ),
        );
    };
    let ip = client_ip.map(|Extension(ip)| ip.0);
    let outcome = match (&pending.step, f.installation_id.parse::<i64>()) {
        (Step::Choose(grant), Ok(id)) => {
            match resolve_agent(&service, pending.tenant, pending.agent).await {
                Ok(agent) => connect_with(&service, &pending, &agent, grant, id, ip).await,
                Err(_) => results::GITHUB_ERROR,
            }
        }
        _ => results::GITHUB_ERROR,
    };
    back(&service, &pending, outcome)
}

async fn exchange(service: &Service, agent: &AgentStore, code: &str) -> Option<TokenGrant> {
    match exchange_code(&service.http, &service.settings, code).await {
        Ok(g) => Some(g),
        Err(e) => {
            let e = match e {
                OAuthError::Other(_) => "request failed",
                _ => "code rejected",
            };
            tracing::warn!(agent = %agent.key(), error = e, "GitHub code exchange failed");
            None
        }
    }
}

/// Runs the rest of the callback; returns the outcome for the console.
async fn finish(
    service: &Service,
    pending: &Pending,
    q: &CallbackQuery,
    ip: Option<std::net::IpAddr>,
) -> &'static str {
    if q.error.is_some() {
        return results::GITHUB_CANCELLED;
    }
    // Without an installation (an organization must approve the App
    // first) nothing is stored, whatever else came back.
    // After the authorization step the installation comes from the
    // pending flow instead of the query.
    let remembered = match pending.step {
        Step::Remembered(id) => Some(id),
        _ => None,
    };
    let installation_id = match (
        q.installation_id.as_deref().filter(|s| !s.is_empty()),
        remembered,
    ) {
        (Some(raw), _) => match raw.parse::<i64>() {
            Ok(id) => id,
            Err(_) => return results::GITHUB_ERROR,
        },
        (None, Some(id)) => id,
        (None, None) => {
            return if q.code.as_deref().is_some_and(|c| !c.is_empty()) {
                results::GITHUB_PENDING_APPROVAL
            } else {
                results::GITHUB_CANCELLED
            };
        }
    };
    let Some(code) = q.code.as_deref().filter(|c| !c.is_empty()) else {
        return results::GITHUB_ERROR;
    };
    let agent = match resolve_agent(service, pending.tenant, pending.agent).await {
        Ok(a) => a,
        Err(_) => return results::GITHUB_ERROR,
    };
    let Some(grant) = exchange(service, &agent, code).await else {
        return results::GITHUB_ERROR;
    };
    connect_with(service, pending, &agent, &grant, installation_id, ip).await
}

/// Checks `installation_id` with `grant`'s user token and stores the
/// connection; records the outcome in the security log.
async fn connect_with(
    service: &Service,
    pending: &Pending,
    agent: &AgentStore,
    grant: &TokenGrant,
    installation_id: i64,
    ip: Option<std::net::IpAddr>,
) -> &'static str {
    let verified = match verify_installation(
        &service.http,
        &service.settings,
        &grant.access_token,
        installation_id,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            let refusal = match e {
                VerifyError::NotAccessible => GithubRefusal::NotAccessible,
                VerifyError::WrongApp => GithubRefusal::WrongApp,
                VerifyError::UnsupportedAccount => GithubRefusal::UnsupportedAccount,
                VerifyError::Other(m) => {
                    tracing::warn!(agent = %agent.key(), error = %m, "GitHub installation check failed");
                    return results::GITHUB_ERROR;
                }
            };
            tracing::warn!(agent = %agent.key(), installation_id, reason = refusal.as_str(), "GitHub connection refused");
            service.security_event(
                NewSecurityEvent::new(SecurityEventKind::GithubConnectRefused)
                    .tenant(pending.tenant)
                    .actor(pending.actor.clone())
                    .ip(ip)
                    .detail(EventDetail {
                        agent: Some(agent.slug().to_string()),
                        github_installation: Some(installation_id),
                        github_refusal: Some(refusal),
                        ..EventDetail::default()
                    }),
            );
            return results::GITHUB_REFUSED;
        }
    };
    let info = GithubConnectionInfo {
        installation_id: verified.installation_id,
        owner_login: verified.owner_login.clone(),
        owner_id: verified.owner_id,
        owner_type: verified.owner_type,
        github_user_id: verified.github_user_id,
    };
    if let Err(e) = agent
        .save_github_connection(&service.settings.master_key, &info, &grant.refresh_token)
        .await
    {
        tracing::error!(agent = %agent.key(), error = %e, "cannot save GitHub connection");
        return results::GITHUB_ERROR;
    }
    service.user_tokens.put(agent, grant).await;
    service
        .installation_tokens
        .forget_installation(verified.installation_id);
    tracing::info!(agent = %agent.key(), owner = %verified.owner_login, "GitHub connected");
    service.security_event(
        NewSecurityEvent::new(SecurityEventKind::GithubConnected)
            .tenant(pending.tenant)
            .actor(pending.actor.clone())
            .ip(ip)
            .detail(EventDetail {
                agent: Some(agent.slug().to_string()),
                github_owner: Some(verified.owner_login),
                github_installation: Some(verified.installation_id),
                ..EventDetail::default()
            }),
    );
    results::GITHUB_CONNECTED
}

/// Page text for a flow started without a console page to return to.
fn standalone(outcome: &str) -> (StatusCode, &'static str, &'static str) {
    match outcome {
        results::GITHUB_CONNECTED => (
            StatusCode::OK,
            "GitHub connected",
            "GitHub is connected. You can close this page.",
        ),
        results::GITHUB_CANCELLED => (
            StatusCode::OK,
            "Connection cancelled",
            "GitHub was not connected. You can close this page.",
        ),
        results::GITHUB_PENDING_APPROVAL => (
            StatusCode::OK,
            "Waiting for approval",
            "An owner of the organization must approve the GitHub App first. Connect again \
             once it is approved.",
        ),
        results::GITHUB_REFUSED => (
            StatusCode::FORBIDDEN,
            "Connection refused",
            "The GitHub account you authorized cannot access that installation. Nothing was \
             saved.",
        ),
        _ => (
            StatusCode::BAD_GATEWAY,
            "Connection failed",
            "GitHub could not be connected. Please try again later.",
        ),
    }
}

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

fn page(status: StatusCode, title: &str, message: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{t}</title><style>body{{font-family:system-ui,sans-serif;max-width:36rem;\
         margin:4rem auto;padding:0 1rem;line-height:1.5}}</style></head>\
         <body><h1>{t}</h1><p>{m}</p></body></html>",
        t = escape_html(title),
        m = escape_html(message),
    );
    no_store((status, Html(html)).into_response())
}

fn cookie_attrs(service: &Service) -> &'static str {
    if service.settings.public_url.scheme() == "https" {
        "; Path=/github; HttpOnly; SameSite=Lax; Secure"
    } else {
        "; Path=/github; HttpOnly; SameSite=Lax"
    }
}

fn state_cookie(service: &Service, state: &str, ttl: Duration) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{STATE_COOKIE}={state}; Max-Age={}{}",
        ttl.as_secs(),
        cookie_attrs(service)
    ))
    .expect("cookie value is ASCII")
}

fn clear_state_cookie(service: &Service, mut resp: Response) -> Response {
    let value = HeaderValue::from_str(&format!(
        "{STATE_COOKIE}=; Max-Age=0{}",
        cookie_attrs(service)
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
    fn pending_states_are_single_use() {
        let p = PendingConnects::default();
        let pending = Pending {
            tenant: TenantId::random(),
            agent: AgentKey::derive(TenantId::random(), &agents_core::AgentId::new("a").unwrap()),
            actor: "u".into(),
            return_to: None,
            expires: Instant::now() + Duration::from_secs(60),
            step: Step::Authorize,
        };
        assert!(p.insert("s".into(), pending.clone()));
        assert!(p.take("s").is_some());
        assert!(p.take("s").is_none());
        let expired = Pending {
            expires: Instant::now(),
            ..pending
        };
        assert!(p.insert("x".into(), expired));
        assert!(p.take("x").is_none());
    }
}
