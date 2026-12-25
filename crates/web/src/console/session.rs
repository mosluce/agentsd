//! The session layer: runs before every console handler.
//!
//! 1. Chooses the language (cookie → `Accept-Language` → English).
//! 2. Resolves the session cookie: unknown, idle (12 h) or past its absolute
//!    expiry (7 days) → the row is deleted, the cookie cleared and the
//!    request treated as signed out ("expired"). Without a valid session, a
//!    2FA sign-in challenge cookie (console-totp-2fa D2) makes the request
//!    [`Auth::MfaPending`]: such a request reaches only the second-step
//!    page, sign-out, the language switch, static files and the landing
//!    page; everything else is redirected to `/console/2fa` before any
//!    handler runs. An unknown or expired challenge is deleted and its
//!    cookie cleared ("expired").
//! 3. For every non-GET request: checks `Origin` (falling back to
//!    `Referer`) against `public_url`, requires a urlencoded form body and
//!    compares its `csrf` field with the session token — or, without a
//!    session, with the token derived from the pre-session cookie — in
//!    constant time. Failures render the 400 "form expired" page and the
//!    handler never runs, so nothing changes. Before that, a signed-in
//!    session's non-GET requests pass the per-session rate limit
//!    (security-hardening D3): refused ones get the 429 "too many requests"
//!    page with `Retry-After`, again without running the handler.
//! 4. Adds security headers (stricter than the edge layer's, which only
//!    adds what is missing, e.g. HSTS).

use agents_core::TenantId;
use agents_core::rate_limit::Decision;
use agents_store::{
    EventDetail, IdentityKind, NewSecurityEvent, RateLimitScope, SecurityEventKind,
};
use axum::body::Body;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Duration;
use serde::Deserialize;

use crate::edge::ClientIp;

use super::App;
use super::i18n::{LANG_COOKIE, Lang, Tr};
use super::security::{
    MFA_COOKIE, PRE_COOKIE, SESSION_COOKIE, clear_cookie, cookie, ct_eq, lang_cookie,
    pre_session_csrf, sha256,
};
use super::view;

/// Idle timeout of a session.
pub const SESSION_IDLE: Duration = Duration::hours(12);
/// Absolute lifetime of a session.
pub const SESSION_ABSOLUTE: Duration = Duration::days(7);
/// `last_seen_at` is refreshed at most this often.
const TOUCH_INTERVAL: Duration = Duration::minutes(1);
/// Largest accepted form body.
const MAX_FORM_BYTES: usize = 1024 * 1024;

/// A valid, signed-in session.
#[derive(Clone)]
pub(crate) struct Session {
    /// SHA-256 of the cookie value (the database key).
    pub id_hash: Vec<u8>,
    pub user_id: String,
    pub csrf: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("user_id", &self.user_id)
            .finish_non_exhaustive()
    }
}

/// A pending 2FA sign-in (console-totp-2fa D2): OAuth passed, the code has
/// not been entered yet. Grants nothing but the second-step page.
#[derive(Clone)]
pub(crate) struct Challenge {
    /// SHA-256 of the challenge cookie value (the database key).
    pub id_hash: Vec<u8>,
    /// The person signing in (a stored person id).
    pub person_id: String,
    /// CSRF token of the second-step form.
    pub csrf: String,
    /// The identity kind used for OAuth (recorded in events).
    pub login_kind: IdentityKind,
}

impl std::fmt::Debug for Challenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Challenge")
            .field("person_id", &self.person_id)
            .field("login_kind", &self.login_kind)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Auth {
    /// No session cookie.
    None,
    /// A session (or 2FA challenge) cookie that is unknown, idle or past its
    /// expiry.
    Expired,
    Active(Session),
    /// Between OAuth and the second step of a person with 2FA.
    MfaPending(Challenge),
}

/// Per-request console context, inserted by [`layer`].
#[derive(Clone, Debug)]
pub(crate) struct ReqCtx {
    pub tr: Tr,
    pub auth: Auth,
    /// The pre-session cookie value, if present and well-formed.
    pub pre: Option<String>,
    /// Request path and query (the language switcher returns here).
    pub path: String,
    /// The client IP the edge layer resolved (`None` without the edge
    /// layer, e.g. in unit tests); recorded in security events.
    pub client_ip: Option<std::net::IpAddr>,
}

impl ReqCtx {
    pub fn session(&self) -> Option<&Session> {
        match &self.auth {
            Auth::Active(s) => Some(s),
            _ => None,
        }
    }

    /// The pending 2FA sign-in, if this request is one.
    pub fn challenge(&self) -> Option<&Challenge> {
        match &self.auth {
            Auth::MfaPending(c) => Some(c),
            _ => None,
        }
    }

    /// The CSRF token forms on this page must carry, if any can be issued.
    pub fn csrf(&self) -> Option<String> {
        match &self.auth {
            Auth::Active(s) => Some(s.csrf.clone()),
            Auth::MfaPending(c) => Some(c.csrf.clone()),
            _ => self.pre.as_deref().map(pre_session_csrf),
        }
    }

    /// Where an unauthenticated request is sent.
    pub fn login_redirect(&self) -> Response {
        match self.auth {
            Auth::Expired => Redirect::to("/console/login?reason=expired").into_response(),
            Auth::MfaPending(_) => Redirect::to(MFA_PATH).into_response(),
            _ => Redirect::to("/console/login").into_response(),
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ReqCtx {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Response> {
        parts
            .extensions
            .get::<ReqCtx>()
            .cloned()
            .ok_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

fn well_formed_token(v: &str) -> bool {
    v.len() == 43
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether the request comes from the console's own origin.
fn same_origin(headers: &HeaderMap, origin: &str) -> bool {
    if let Some(o) = headers.get(header::ORIGIN) {
        return o.to_str().is_ok_and(|o| o == origin);
    }
    // Some clients omit Origin on same-origin requests; Referer then decides.
    headers
        .get(header::REFERER)
        .and_then(|r| r.to_str().ok())
        .and_then(|r| url::Url::parse(r).ok())
        .is_some_and(|r| r.origin().ascii_serialization() == origin)
}

fn is_form(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| {
            v.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        })
}

/// The second-step page of a 2FA sign-in.
pub(crate) const MFA_PATH: &str = "/console/2fa";

/// Whether a request in [`Auth::MfaPending`] may reach `path`.
fn mfa_pending_allows(path: &str) -> bool {
    matches!(path, "/" | MFA_PATH | "/console/logout" | "/console/lang")
        || path.starts_with("/console/static/")
}

/// The outcome of reading the session and challenge cookies.
struct Resolved {
    auth: Auth,
    /// The session cookie names no valid session: clear it.
    clear_session: bool,
    /// The challenge cookie names no valid challenge: clear it.
    clear_mfa: bool,
}

async fn resolve_session(app: &App, headers: &HeaderMap) -> Result<Resolved, Box<Response>> {
    let (auth, clear_session) = resolve_web_session(app, headers).await?;
    if matches!(auth, Auth::Active(_)) {
        return Ok(Resolved {
            auth,
            clear_session,
            clear_mfa: false,
        });
    }
    let Some(value) = cookie(headers, MFA_COOKIE) else {
        return Ok(Resolved {
            auth,
            clear_session,
            clear_mfa: false,
        });
    };
    let id_hash = sha256(value.as_bytes());
    let mfa = app.store().mfa();
    let row = mfa.challenge(&id_hash).await.map_err(|e| {
        tracing::error!(error = %e, "cannot read 2FA challenge");
        Box::new(StatusCode::INTERNAL_SERVER_ERROR.into_response())
    })?;
    let auth = match row {
        Some(c) if app.now() < c.expires_at => Auth::MfaPending(Challenge {
            id_hash,
            person_id: c.person_id.as_str().to_owned(),
            csrf: c.csrf_token,
            login_kind: c.login_kind,
        }),
        Some(_) => {
            if let Err(e) = mfa.delete_challenge(&id_hash).await {
                tracing::warn!(error = %e, "cannot delete expired 2FA challenge");
            }
            Auth::Expired
        }
        None => Auth::Expired,
    };
    let clear_mfa = !matches!(auth, Auth::MfaPending(_));
    Ok(Resolved {
        auth,
        clear_session,
        clear_mfa,
    })
}

async fn resolve_web_session(
    app: &App,
    headers: &HeaderMap,
) -> Result<(Auth, bool), Box<Response>> {
    let Some(value) = cookie(headers, SESSION_COOKIE) else {
        return Ok((Auth::None, false));
    };
    let id_hash = sha256(value.as_bytes());
    let console = app.store().console();
    let row = console.session(&id_hash).await.map_err(|e| {
        tracing::error!(error = %e, "cannot read console session");
        Box::new(StatusCode::INTERNAL_SERVER_ERROR.into_response())
    })?;
    let Some(row) = row else {
        return Ok((Auth::Expired, true));
    };
    // staging-e2e-session D2: a test account's session only counts while
    // `[testing] cli_sessions` is on.
    if agents_store::is_test_person(&row.user_id) && !app.deps.testing_sessions {
        if let Err(e) = console.delete_session(&id_hash).await {
            tracing::warn!(error = %e, "cannot delete a disabled test session");
        }
        return Ok((Auth::Expired, true));
    }
    let now = app.now();
    if now >= row.expires_at || now - row.last_seen_at >= SESSION_IDLE {
        if let Err(e) = console.delete_session(&id_hash).await {
            tracing::warn!(error = %e, "cannot delete expired console session");
        }
        return Ok((Auth::Expired, true));
    }
    if now - row.last_seen_at >= TOUCH_INTERVAL
        && let Err(e) = console.touch_session(&id_hash, now).await
    {
        tracing::warn!(error = %e, "cannot refresh console session");
    }
    Ok((
        Auth::Active(Session {
            id_hash,
            user_id: row.user_id,
            csrf: row.csrf_token,
        }),
        false,
    ))
}

/// Whether pages under `path` may run the console's own script (the search
/// dialog): only the signed-in workspace pages. The landing page, the login
/// page and everything else keep a CSP without any script source.
fn allows_scripts(path: &str) -> bool {
    path.starts_with("/console/w/")
}

/// Origin of Google's OAuth consent page. The Google services tab's
/// "Connect" forms answer with a redirect chain that ends there, and
/// browsers apply `form-action` to every hop of a form's redirects.
pub(crate) const GOOGLE_AUTHORIZE_ORIGIN: &str = "https://accounts.google.com";

/// Origin of GitHub's App installation page: the "GitHub" tab's connect
/// form ends there through the connector's signed link (github-connector).
pub(crate) const GITHUB_INSTALL_ORIGIN: &str = "https://github.com";

fn security_headers(app: &App, headers: &mut HeaderMap, scripts: bool) {
    let mut form_action = url::Url::parse(&app.deps.oauth.authorize_url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default();
    // Workspace pages with Google services: the connect forms redirect to
    // Google (connectors-to-console D2).
    if scripts && app.deps.google.is_some() {
        form_action.push(' ');
        form_action.push_str(GOOGLE_AUTHORIZE_ORIGIN);
    }
    // Workspace pages with GitHub: the connect form redirects to GitHub.
    if scripts && app.deps.github.is_some() {
        form_action.push(' ');
        form_action.push_str(GITHUB_INSTALL_ORIGIN);
    }
    // LINE sign-in and binding redirect to LINE (console-line-login D3).
    if let Some(ll) = &app.deps.line_login
        && let Ok(u) = url::Url::parse(&ll.authorize_url)
    {
        form_action.push(' ');
        form_action.push_str(&u.origin().ascii_serialization());
    }
    // Same-origin script files only: no 'unsafe-inline', no other origin.
    let script = if scripts {
        " script-src 'self'; connect-src 'self';"
    } else {
        ""
    };
    let csp = format!(
        "default-src 'none'; style-src 'self' 'unsafe-inline'; img-src 'self'; font-src 'self';{script} \
         form-action 'self' {form_action}; frame-ancestors 'none'; base-uri 'none'"
    );
    if let Ok(v) = HeaderValue::from_str(&csp) {
        headers.insert(header::CONTENT_SECURITY_POLICY, v);
    }
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
}

/// The console middleware; see the module docs.
pub(crate) async fn layer(State(app): State<App>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let tr = Tr::new(Lang::negotiate(
        cookie(headers, LANG_COOKIE),
        headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
    ));
    let pre = cookie(headers, PRE_COOKIE)
        .filter(|v| well_formed_token(v))
        .map(str::to_owned);
    let path = return_path(req.uri());
    let scripts = allows_scripts(req.uri().path());
    let Resolved {
        auth,
        clear_session,
        clear_mfa,
    } = match resolve_session(&app, headers).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let clear = Clear {
        session: clear_session,
        mfa: clear_mfa,
    };
    let client_ip = ClientIp::of(req.extensions());
    let ctx = ReqCtx {
        tr,
        auth,
        pre,
        path,
        client_ip,
    };

    // A pending 2FA sign-in reaches nothing but the second step.
    if ctx.challenge().is_some() && !mfa_pending_allows(req.uri().path()) {
        return finish(&app, Redirect::to(MFA_PATH).into_response(), clear, scripts);
    }

    // An expired 2FA challenge has no CSRF token left: its second-step form
    // leads back to sign-in instead of the "form expired" page.
    if clear.mfa && req.uri().path() == MFA_PATH {
        return finish(
            &app,
            Redirect::to("/console/login?reason=expired").into_response(),
            clear,
            scripts,
        );
    }

    let mut req = req;
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        if let Some(limited) = rate_limit(&app, &ctx, req.uri().path(), None).await {
            return finish(&app, limited, clear, scripts);
        }
        if !same_origin(req.headers(), &app.origin) || !is_form(req.headers()) {
            tracing::info!(method = %req.method(), path = req.uri().path(), "console request rejected: origin or content type");
            return finish(&app, view::csrf_failure(&app, &ctx).await, clear, scripts);
        }
        let (parts, body) = req.into_parts();
        let bytes = match axum::body::to_bytes(body, MAX_FORM_BYTES).await {
            Ok(bytes) => bytes,
            Err(e) if is_length_limit(&e) => {
                return finish(
                    &app,
                    StatusCode::PAYLOAD_TOO_LARGE.into_response(),
                    clear,
                    scripts,
                );
            }
            Err(_) => {
                return finish(&app, view::csrf_failure(&app, &ctx).await, clear, scripts);
            }
        };
        let sent = url::form_urlencoded::parse(&bytes)
            .find(|(k, _)| k == "csrf")
            .map(|(_, v)| v.into_owned());
        let ok = match (sent, ctx.csrf()) {
            (Some(sent), Some(expected)) => ct_eq(sent.as_bytes(), expected.as_bytes()),
            _ => false,
        };
        if !ok {
            tracing::info!(
                path = parts.uri.path(),
                "console request rejected: CSRF token"
            );
            return finish(&app, view::csrf_failure(&app, &ctx).await, clear, scripts);
        }
        req = Request::from_parts(parts, Body::from(bytes));
    }
    req.extensions_mut().insert(ctx);
    let resp = next.run(req).await;
    finish(&app, resp, clear, scripts)
}

/// Charges one request of the signed-in session to the per-session console
/// limit (security-hardening D3). Returns the 429 page when it is over the
/// limit (recording one `RateLimited` event per window). The session layer
/// applies it to every state-changing request; GET routes with side effects
/// (the one-click install, shared-discord-bot D4) call it themselves.
/// `tenant` overrides the workspace taken from `path`.
pub(crate) async fn rate_limit(
    app: &App,
    ctx: &ReqCtx,
    path: &str,
    tenant: Option<TenantId>,
) -> Option<Response> {
    // A pending 2FA sign-in is limited like a session (D5).
    let (key, actor) = match &ctx.auth {
        Auth::Active(s) => (&s.id_hash, &s.user_id),
        Auth::MfaPending(c) => (&c.id_hash, &c.person_id),
        Auth::None | Auth::Expired => return None,
    };
    let Decision::Limited {
        retry_after,
        first_in_window,
    } = app.console_write.check(key, std::time::Instant::now())
    else {
        return None;
    };
    tracing::info!(path, "console request rate limited");
    if first_in_window {
        let mut event = NewSecurityEvent::new(SecurityEventKind::RateLimited)
            .actor(actor.clone())
            .ip(ctx.client_ip)
            .detail(EventDetail {
                rate_limit_scope: Some(RateLimitScope::ConsoleWrite),
                path: Some(path.to_owned()),
                ..EventDetail::default()
            });
        if let Some(tenant) = tenant.or_else(|| workspace_of(path)) {
            event = event.tenant(tenant);
        }
        app.security_event(event);
    }
    Some(view::rate_limited(app, ctx, retry_after).await)
}

/// Whether reading a body failed because it exceeded a size limit (the
/// form limit here, or the edge layer's while streaming).
fn is_length_limit(e: &axum::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = source {
        if err.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        source = err.source();
    }
    false
}

/// The workspace of a `/console/w/{ws}/...` path.
fn workspace_of(path: &str) -> Option<TenantId> {
    path.strip_prefix("/console/w/")?
        .split('/')
        .next()?
        .parse()
        .ok()
}

/// Cookies [`finish`] clears.
#[derive(Clone, Copy)]
struct Clear {
    session: bool,
    mfa: bool,
}

fn finish(app: &App, mut resp: Response, clear: Clear, scripts: bool) -> Response {
    for (on, name) in [(clear.session, SESSION_COOKIE), (clear.mfa, MFA_COOKIE)] {
        if on && let Ok(v) = HeaderValue::from_str(&clear_cookie(name)) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    security_headers(app, resp.headers_mut(), scripts);
    resp
}

/// Where the language switcher returns to. The sign-in endpoints carry the
/// OAuth `code` and `state` in their query, which must never be echoed into
/// a page, so they return to the login page instead.
fn return_path(uri: &axum::http::Uri) -> String {
    if uri.path() == "/console/auth" || uri.path().starts_with("/console/auth/") {
        return "/console/login".to_owned();
    }
    // The install callback carries an OAuth `code` and `state` too.
    if uri.path().starts_with("/console/discord/") {
        return "/console".to_owned();
    }
    uri.path_and_query()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| "/console".to_owned())
}

/// Only the landing page and relative console paths are accepted as
/// redirect targets.
pub(crate) fn safe_next(next: Option<&str>) -> String {
    match next {
        Some("/") => "/".to_owned(),
        Some(n)
            if (n == "/console" || n.starts_with("/console/") || n.starts_with("/console?"))
                && !n.contains("//")
                && !n.contains('\\')
                && !n.chars().any(char::is_control) =>
        {
            n.to_owned()
        }
        _ => "/console".to_owned(),
    }
}

#[derive(Deserialize)]
pub(crate) struct LangForm {
    lang: String,
    next: Option<String>,
}

/// `POST /console/lang`: remembers the chosen language and returns to the
/// page. Works before sign-in (CSRF via the pre-session cookie).
pub(crate) async fn switch_lang(axum::Form(form): axum::Form<LangForm>) -> Response {
    let target = safe_next(form.next.as_deref());
    let Some(lang) = Lang::from_code(&form.lang) else {
        return Redirect::to(&target).into_response();
    };
    let mut resp = Redirect::to(&target).into_response();
    if let Ok(v) = HeaderValue::from_str(&lang_cookie(lang.code())) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_must_be_a_console_path() {
        assert_eq!(safe_next(Some("/console/w/x/")), "/console/w/x/");
        assert_eq!(safe_next(Some("/console")), "/console");
        assert_eq!(safe_next(Some("https://evil.example")), "/console");
        assert_eq!(safe_next(Some("//evil.example/console")), "/console");
        assert_eq!(safe_next(Some("/console//evil")), "/console");
        assert_eq!(safe_next(Some("/consoleevil")), "/console");
        assert_eq!(safe_next(Some("/console/\\evil")), "/console");
        assert_eq!(safe_next(None), "/console");
        assert_eq!(safe_next(Some("/")), "/");
        assert_eq!(safe_next(Some("/?x")), "/console");
        assert_eq!(safe_next(Some("//")), "/console");
    }

    #[test]
    fn auth_paths_never_return_their_query() {
        let r = |s: &str| return_path(&s.parse().unwrap());
        assert_eq!(
            r("/console/auth/callback?code=abc&state=def"),
            "/console/login"
        );
        assert_eq!(r("/console/auth/discord"), "/console/login");
        assert_eq!(
            r("/console/discord/install/callback?code=abc&state=def"),
            "/console"
        );
        assert_eq!(
            r("/console/w/1/usage?month=2026-10"),
            "/console/w/1/usage?month=2026-10"
        );
    }

    #[test]
    fn a_pending_sign_in_reaches_only_the_second_step() {
        for ok in [
            "/",
            "/console/2fa",
            "/console/logout",
            "/console/lang",
            "/console/static/console.css",
        ] {
            assert!(mfa_pending_allows(ok), "{ok}");
        }
        for no in [
            "/console",
            "/console/",
            "/console/account",
            "/console/w/1/",
            "/console/2fa/x",
            "/console/2faa",
            "/console/auth/discord",
            "/console/workspaces/new",
        ] {
            assert!(!mfa_pending_allows(no), "{no}");
        }
    }

    #[test]
    fn origin_check() {
        let mut h = HeaderMap::new();
        assert!(!same_origin(&h, "https://a.example"));
        h.insert(
            header::REFERER,
            "https://a.example/console/x".parse().unwrap(),
        );
        assert!(same_origin(&h, "https://a.example"));
        h.insert(header::ORIGIN, "https://b.example".parse().unwrap());
        assert!(!same_origin(&h, "https://a.example"));
        h.insert(header::ORIGIN, "https://a.example".parse().unwrap());
        assert!(same_origin(&h, "https://a.example"));
        h.insert(header::ORIGIN, "null".parse().unwrap());
        assert!(!same_origin(&h, "https://a.example"));
    }
}
