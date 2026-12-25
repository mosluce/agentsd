//! Console sign-in (Discord or LINE), binding an identity to the signed-in
//! person, and sign-out (console-line-login D3/D4).
//!
//! * `GET /console/login` issues the pre-session cookie (if missing) and
//!   offers Discord and, when `[line_login]` is set, LINE.
//! * `POST /console/auth/discord` / `POST /console/auth/line` (CSRF-checked)
//!   store a random, single-use `state` (hashed) bound to the hash of the
//!   pre-session cookie, valid for 10 minutes, and redirect to the provider.
//!   LINE also gets an OpenID Connect nonce derived from the state.
//! * `POST /console/account/bind/{discord,line}` start the same flows for a
//!   signed-in person, bound to their session instead.
//! * `GET /console/auth/callback` (Discord) and
//!   `GET /console/auth/line/callback` consume the state (deleting it, so a
//!   replay fails), require the same browser (sign-in) or session (binding),
//!   then read the identity: Discord's `/users/@me`, or LINE's verified ID
//!   token. Access and ID tokens are dropped right away. Sign-in enters the
//!   identity's person (created when new) with a fresh session id; binding
//!   attaches the identity to the session's person, never merging persons.
//!   A person with 2FA gets no session at sign-in but a sign-in challenge
//!   (console-totp-2fa D2, see [`super::mfa`]); the session is created by
//!   [`start_session`] once the second step passes.
//! * `POST /console/logout` deletes the session row (or the pending 2FA
//!   challenge).

use agents_store::{
    BindOutcome, EventDetail, IdentityKind, IdentityProfile, LoginFailure, NewSecurityEvent,
    OAuthFlow, OAuthIntent, PendingOAuth, PersonId, SecurityEventKind,
};
use askama::Template;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Duration;
use serde::Deserialize;

use super::security::{
    MFA_COOKIE, PRE_COOKIE, PRE_COOKIE_MAX_AGE_SECS, SESSION_COOKIE, clear_cookie, ct_eq,
    oidc_nonce, pre_session_binding, random_token, secret_cookie, sha256,
};
use super::session::{Auth, ReqCtx, SESSION_ABSOLUTE, Session};
use super::view::{Flash, Shell, render, set_flash};
use super::{App, Message};

/// Lifetime of a pending OAuth flow.
const STATE_TTL: Duration = Duration::minutes(10);

/// Path of LINE's callback (registered in the LINE Login channel).
pub(crate) const LINE_CALLBACK_PATH: &str = "/console/auth/line/callback";
/// Path of Discord's callback.
const DISCORD_CALLBACK_PATH: &str = "/console/auth/callback";

#[derive(Template)]
#[template(path = "console/login.html")]
pub struct LoginPage {
    pub shell: Shell,
    /// Informational notice (`?reason=`).
    pub notice: Option<String>,
    /// Error (state rejected, provider unreachable).
    pub error: Option<String>,
    /// The platform offers LINE sign-in (`[line_login]`).
    pub line: bool,
}

#[derive(Deserialize)]
pub(crate) struct LoginQuery {
    reason: Option<String>,
}

pub(crate) fn with_cookie(mut resp: Response, value: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(value) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

/// Renders a page whose forms work without a session: when the request has
/// no CSRF token to offer (no session, no pre-session cookie), a fresh
/// pre-session cookie is issued and `page` renders with its derived token.
pub(crate) fn with_pre_session(ctx: &ReqCtx, page: impl FnOnce(&ReqCtx) -> Response) -> Response {
    let mut ctx = ctx.clone();
    let fresh = if ctx.csrf().is_none() {
        let v = random_token();
        ctx.pre = Some(v.clone());
        Some(v)
    } else {
        None
    };
    let resp = page(&ctx);
    match fresh {
        Some(v) => with_cookie(
            resp,
            &secret_cookie(PRE_COOKIE, &v, PRE_COOKIE_MAX_AGE_SECS),
        ),
        None => resp,
    }
}

/// Renders the login page, issuing a pre-session cookie when the browser
/// has none (its derived token protects the sign-in forms).
fn login_response(
    app: &App,
    ctx: &ReqCtx,
    status: StatusCode,
    notice: Option<String>,
    error: Option<String>,
) -> Response {
    let mut ctx = ctx.clone();
    // Signed-out view: the session (if any) is not used on this page.
    ctx.auth = Auth::None;
    let line = app.deps.line_login.is_some();
    with_pre_session(&ctx, |ctx| {
        render(
            status,
            &LoginPage {
                shell: Shell::new(ctx, None),
                notice,
                error,
                line,
            },
        )
    })
}

/// `GET /console/login`.
pub(crate) async fn login_page(
    State(app): State<App>,
    ctx: ReqCtx,
    Query(q): Query<LoginQuery>,
) -> Response {
    if ctx.session().is_some() {
        return Redirect::to("/console").into_response();
    }
    let notice = match q.reason.as_deref() {
        Some("expired") => Some("auth-reason-expired"),
        Some("signed-out") => Some("auth-reason-signed-out"),
        Some("denied") => Some("auth-reason-denied"),
        _ => None,
    }
    .map(|k| ctx.tr.t(k));
    login_response(&app, &ctx, StatusCode::OK, notice, None)
}

/// `POST /console/auth/discord`: start signing in with Discord.
pub(crate) async fn start(State(app): State<App>, ctx: ReqCtx) -> Response {
    start_flow(&app, &ctx, IdentityKind::Discord, OAuthIntent::Login).await
}

/// `POST /console/auth/line`: start signing in with LINE.
pub(crate) async fn start_line(State(app): State<App>, ctx: ReqCtx) -> Response {
    start_flow(&app, &ctx, IdentityKind::Line, OAuthIntent::Login).await
}

/// `POST /console/account/bind/discord`.
pub(crate) async fn bind_discord(State(app): State<App>, ctx: ReqCtx) -> Response {
    if super::view::is_test_session(&ctx) {
        return super::view::test_account_refused(&app, &ctx).await;
    }
    start_flow(&app, &ctx, IdentityKind::Discord, OAuthIntent::Bind).await
}

/// `POST /console/account/bind/line`.
pub(crate) async fn bind_line(State(app): State<App>, ctx: ReqCtx) -> Response {
    if super::view::is_test_session(&ctx) {
        return super::view::test_account_refused(&app, &ctx).await;
    }
    start_flow(&app, &ctx, IdentityKind::Line, OAuthIntent::Bind).await
}

fn discord_redirect_uri(app: &App) -> url::Url {
    app.deps
        .public_url
        .join(DISCORD_CALLBACK_PATH)
        .unwrap_or_else(|_| app.deps.public_url.clone())
}

fn line_redirect_uri(app: &App) -> url::Url {
    app.deps
        .public_url
        .join(LINE_CALLBACK_PATH)
        .unwrap_or_else(|_| app.deps.public_url.clone())
}

/// Stores a pending flow and redirects to the provider. Sign-in needs no
/// session and binds to the pre-session cookie; binding needs a session
/// and binds to it.
async fn start_flow(app: &App, ctx: &ReqCtx, kind: IdentityKind, intent: OAuthIntent) -> Response {
    if kind == IdentityKind::Line && app.deps.line_login.is_none() {
        return super::view::not_found(app, ctx).await;
    }
    let (binding, session_hash) = match intent {
        OAuthIntent::Login => {
            if ctx.session().is_some() {
                return Redirect::to("/console").into_response();
            }
            // The session layer accepted the CSRF token, which is derived
            // from the pre-session cookie, so the cookie is present here.
            let Some(pre) = ctx.pre.as_deref() else {
                return login_response(
                    app,
                    ctx,
                    StatusCode::BAD_REQUEST,
                    None,
                    Some(ctx.tr.t("auth-error-state")),
                );
            };
            (pre_session_binding(pre), None)
        }
        OAuthIntent::Bind => {
            let Some(session) = ctx.session() else {
                return ctx.login_redirect();
            };
            // Already has this kind: refuse before the provider round trip
            // (user-accounts: no second identity of a kind is offered).
            match app
                .store()
                .accounts()
                .identity_of(&PersonId::from_stored(session.user_id.as_str()), kind)
                .await
            {
                Ok(Some(_)) => {
                    return back_to_account(
                        app,
                        session,
                        Flash::danger(Message::new("account-error-kind-taken")),
                    )
                    .await;
                }
                Ok(None) => {}
                Err(e) => return super::view::internal_error(app, ctx, &e).await,
            }
            (session.id_hash.clone(), Some(session.id_hash.clone()))
        }
        OAuthIntent::Install => return super::view::not_found(app, ctx).await,
    };
    let state = random_token();
    let nonce = oidc_nonce(&state);
    let flow = OAuthFlow {
        provider: kind,
        intent,
        nonce_hash: (kind == IdentityKind::Line).then(|| sha256(nonce.as_bytes())),
        session_hash,
    };
    let now = app.now();
    if let Err(e) = app
        .store()
        .console()
        .create_oauth_state(
            &sha256(state.as_bytes()),
            &binding,
            &flow,
            now,
            now + STATE_TTL,
        )
        .await
    {
        return super::view::internal_error(app, ctx, &e).await;
    }
    let url = match kind {
        IdentityKind::Discord => {
            let oauth = &app.deps.oauth;
            let mut url = match url::Url::parse(&oauth.authorize_url) {
                Ok(u) => u,
                Err(e) => return super::view::internal_error(app, ctx, &e).await,
            };
            url.query_pairs_mut()
                .append_pair("response_type", "code")
                .append_pair("client_id", &oauth.client_id)
                .append_pair("scope", "identify")
                .append_pair("redirect_uri", discord_redirect_uri(app).as_str())
                .append_pair("state", &state)
                .append_pair("prompt", "none");
            url
        }
        IdentityKind::Line => {
            let Some(ll) = app.deps.line_login.as_ref() else {
                return super::view::not_found(app, ctx).await;
            };
            match ll.authorize_url(
                &line_redirect_uri(app),
                &state,
                &nonce,
                app.deps.line.is_some(),
            ) {
                Ok(u) => u,
                Err(e) => return super::view::internal_error(app, ctx, &e).await,
            }
        }
    };
    Redirect::to(url.as_str()).into_response()
}

#[derive(Deserialize)]
pub(crate) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// Why reading the identity failed (for logs; never contains secrets).
#[derive(Debug, thiserror::Error)]
enum DiscordError {
    #[error("token exchange failed: HTTP {0}")]
    Token(u16),
    #[error("user lookup failed: HTTP {0}")]
    User(u16),
    #[error("discord request failed: {0}")]
    Http(String),
    #[error("discord returned an invalid user id")]
    BadId,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

#[derive(Deserialize)]
struct DiscordUser {
    id: String,
    username: String,
    global_name: Option<String>,
}

/// Exchanges the code and reads the Discord user. The access token lives
/// only in this function.
async fn discord_profile(app: &App, code: &str) -> Result<IdentityProfile, DiscordError> {
    let oauth = &app.deps.oauth;
    let base = oauth.api_base.trim_end_matches('/');
    let redirect = discord_redirect_uri(app);
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("redirect_uri", redirect.as_str())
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
        .map_err(|e| DiscordError::Http(e.without_url().to_string()))?;
    if !resp.status().is_success() {
        return Err(DiscordError::Token(resp.status().as_u16()));
    }
    let token: TokenResponse = resp
        .json()
        .await
        .map_err(|e| DiscordError::Http(e.without_url().to_string()))?;
    let resp = app
        .http
        .get(format!("{base}/users/@me"))
        .bearer_auth(&token.access_token)
        .send()
        .await
        .map_err(|e| DiscordError::Http(e.without_url().to_string()))?;
    drop(token);
    if !resp.status().is_success() {
        return Err(DiscordError::User(resp.status().as_u16()));
    }
    let user: DiscordUser = resp
        .json()
        .await
        .map_err(|e| DiscordError::Http(e.without_url().to_string()))?;
    if !valid_snowflake(&user.id) {
        return Err(DiscordError::BadId);
    }
    Ok(IdentityProfile {
        kind: IdentityKind::Discord,
        display_name: user.global_name.unwrap_or_else(|| user.username.clone()),
        ext_id: user.id,
        username: user.username,
    })
}

/// Record a failed sign-in (no actor: the person is not known yet).
fn login_failed(app: &App, ctx: &ReqCtx, kind: IdentityKind, reason: LoginFailure) {
    app.security_event(
        NewSecurityEvent::new(SecurityEventKind::LoginFailed)
            .ip(ctx.client_ip)
            .detail(EventDetail {
                login_failure: Some(reason),
                identity_kind: Some(kind),
                ..EventDetail::default()
            }),
    );
}

fn valid_snowflake(id: &str) -> bool {
    (15..=21).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

/// `GET /console/auth/callback` (Discord).
pub(crate) async fn callback(
    State(app): State<App>,
    ctx: ReqCtx,
    Query(q): Query<CallbackQuery>,
) -> Response {
    callback_flow(&app, &ctx, q, IdentityKind::Discord).await
}

/// `GET /console/auth/line/callback`.
pub(crate) async fn line_callback(
    State(app): State<App>,
    ctx: ReqCtx,
    Query(q): Query<CallbackQuery>,
) -> Response {
    if app.deps.line_login.is_none() {
        return super::view::not_found(&app, &ctx).await;
    }
    callback_flow(&app, &ctx, q, IdentityKind::Line).await
}

/// Where a binding flow ends: the account page with a flash message.
async fn back_to_account(app: &App, session: &Session, flash: Flash) -> Response {
    set_flash(app, session, &flash).await;
    Redirect::to("/console/account").into_response()
}

async fn callback_flow(app: &App, ctx: &ReqCtx, q: CallbackQuery, kind: IdentityKind) -> Response {
    let tr = ctx.tr;
    let state_error = |ctx: &ReqCtx| {
        login_response(
            app,
            ctx,
            StatusCode::BAD_REQUEST,
            None,
            Some(tr.t("auth-error-state")),
        )
    };

    // Consume the state first, whatever else is wrong, so it can never be
    // used twice.
    let state = q.state.as_deref().filter(|s| !s.is_empty());
    let consumed = match state {
        Some(state) => match app
            .store()
            .console()
            .consume_oauth_state(&sha256(state.as_bytes()))
            .await
        {
            Ok(v) => v,
            Err(e) => return super::view::internal_error(app, ctx, &e).await,
        },
        None => None,
    };
    let pending: PendingOAuth = match consumed {
        Some(p)
            if p.flow.provider == kind
                && matches!(p.flow.intent, OAuthIntent::Login | OAuthIntent::Bind) =>
        {
            p
        }
        _ => {
            if q.error.is_some() {
                login_failed(app, ctx, kind, LoginFailure::OAuthError);
                return Redirect::to("/console/login?reason=denied").into_response();
            }
            tracing::info!(
                provider = kind.as_str(),
                "console sign-in rejected: unknown or used state"
            );
            login_failed(app, ctx, kind, LoginFailure::StateInvalid);
            return state_error(ctx);
        }
    };
    let expired = app.now() >= pending.expires_at;
    match pending.flow.intent {
        OAuthIntent::Bind => {
            let Some(session) = ctx.session() else {
                return ctx.login_redirect();
            };
            let same_session = ct_eq(&session.id_hash, &pending.binding_hash)
                && pending
                    .flow
                    .session_hash
                    .as_deref()
                    .is_some_and(|h| ct_eq(h, &session.id_hash));
            if !same_session || expired {
                tracing::info!(
                    provider = kind.as_str(),
                    "identity binding rejected: other session or expired"
                );
                return back_to_account(
                    app,
                    session,
                    Flash::danger(Message::new("account-error-state")),
                )
                .await;
            }
            if q.error.is_some() {
                // `access_denied`: the person cancelled at the provider.
                return back_to_account(
                    app,
                    session,
                    Flash::info(Message::new("account-flash-cancelled")),
                )
                .await;
            }
            let profile = match read_profile(app, &q, &pending, kind).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(provider = kind.as_str(), error = %e, "identity binding: provider request failed");
                    return back_to_account(
                        app,
                        session,
                        Flash::danger(Message::new(provider_error_key(kind))),
                    )
                    .await;
                }
            };
            bind(app, ctx, session, &profile).await
        }
        _ => {
            if q.error.is_some() {
                // e.g. `access_denied` when the user cancels at the provider.
                login_failed(app, ctx, kind, LoginFailure::OAuthError);
                return Redirect::to("/console/login?reason=denied").into_response();
            }
            let same_browser = ctx
                .pre
                .as_deref()
                .is_some_and(|pre| ct_eq(&pre_session_binding(pre), &pending.binding_hash));
            if !same_browser || expired {
                tracing::info!(
                    provider = kind.as_str(),
                    "console sign-in rejected: state bound to another browser or expired"
                );
                let reason = if same_browser {
                    LoginFailure::Expired
                } else {
                    LoginFailure::OtherBrowser
                };
                login_failed(app, ctx, kind, reason);
                return state_error(ctx);
            }
            let profile = match read_profile(app, &q, &pending, kind).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(provider = kind.as_str(), error = %e, "console sign-in: provider request failed");
                    let reason = if e.invalid_token {
                        LoginFailure::IdTokenInvalid
                    } else {
                        LoginFailure::OAuthError
                    };
                    login_failed(app, ctx, kind, reason);
                    if e.missing_code {
                        return state_error(ctx);
                    }
                    return login_response(
                        app,
                        ctx,
                        StatusCode::SERVICE_UNAVAILABLE,
                        None,
                        Some(tr.t(provider_error_key(kind))),
                    );
                }
            };
            sign_in(app, ctx, &profile).await
        }
    }
}

fn provider_error_key(kind: IdentityKind) -> &'static str {
    match kind {
        IdentityKind::Discord => "auth-error-discord",
        IdentityKind::Line => "auth-error-line",
    }
}

/// Why the identity could not be read, for logs and the failure kind.
#[derive(Debug)]
struct ProfileError {
    message: String,
    /// The provider sent a token that did not verify (LINE ID token).
    invalid_token: bool,
    /// The callback carried no code.
    missing_code: bool,
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Reads the identity the callback's code stands for.
async fn read_profile(
    app: &App,
    q: &CallbackQuery,
    pending: &PendingOAuth,
    kind: IdentityKind,
) -> Result<IdentityProfile, ProfileError> {
    let Some(code) = q.code.as_deref().filter(|c| !c.is_empty()) else {
        return Err(ProfileError {
            message: "no code".into(),
            invalid_token: false,
            missing_code: true,
        });
    };
    match kind {
        IdentityKind::Discord => discord_profile(app, code).await.map_err(|e| ProfileError {
            message: e.to_string(),
            invalid_token: false,
            missing_code: false,
        }),
        IdentityKind::Line => {
            let Some(ll) = app.deps.line_login.as_ref() else {
                return Err(ProfileError {
                    message: "LINE sign-in is not configured".into(),
                    invalid_token: false,
                    missing_code: false,
                });
            };
            // The state is present: the flow was found by it.
            let nonce = oidc_nonce(q.state.as_deref().unwrap_or_default());
            if !pending
                .flow
                .nonce_hash
                .as_deref()
                .is_some_and(|h| ct_eq(h, &sha256(nonce.as_bytes())))
            {
                return Err(ProfileError {
                    message: "nonce does not match the flow".into(),
                    invalid_token: true,
                    missing_code: false,
                });
            }
            let profile = ll
                .verify_code(&app.http, code, &line_redirect_uri(app), &nonce)
                .await
                .map_err(|e| ProfileError {
                    invalid_token: e.is_invalid_token(),
                    message: e.to_string(),
                    missing_code: false,
                })?;
            Ok(IdentityProfile {
                kind: IdentityKind::Line,
                display_name: if profile.name.is_empty() {
                    "LINE".to_owned()
                } else {
                    profile.name
                },
                ext_id: profile.user_id,
                username: String::new(),
            })
        }
    }
}

/// Enters the identity's person (creating it when new): with a fresh
/// session, or, when the person has 2FA on, with a sign-in challenge for the
/// second step (console-totp-2fa D2).
async fn sign_in(app: &App, ctx: &ReqCtx, profile: &IdentityProfile) -> Response {
    let now = app.now();
    let person = match app.store().accounts().sign_in(profile, now).await {
        Ok(s) => s.person,
        Err(e) => return super::view::internal_error(app, ctx, &e).await,
    };
    match app.store().mfa().is_enabled(&person).await {
        Ok(true) => return super::mfa::begin_challenge(app, ctx, &person, profile.kind).await,
        Ok(false) => {}
        Err(e) => return super::view::internal_error(app, ctx, &e).await,
    }
    match start_session(app, ctx, &person, profile.kind).await {
        Ok((resp, _)) => resp,
        Err(resp) => *resp,
    }
}

/// Signs `person` in (OAuth, or OAuth and the 2FA second step): replaces
/// the request's session (never reusing a session id), records
/// `login_succeeded` and redirects to `/console` with the new session
/// cookie, clearing the pre-session and challenge cookies. Returns the new
/// session too, e.g. for a flash message.
pub(crate) async fn start_session(
    app: &App,
    ctx: &ReqCtx,
    person: &PersonId,
    kind: IdentityKind,
) -> Result<(Response, Session), Box<Response>> {
    let now = app.now();
    let console = app.store().console();
    // Never reuse a session id across sign-ins.
    if let Some(old) = ctx.session().map(|s| s.id_hash.clone()) {
        let _ = console.delete_session(&old).await;
    }
    let session_id = random_token();
    let csrf = random_token();
    let id_hash = sha256(session_id.as_bytes());
    if let Err(e) = console
        .create_session(
            &id_hash,
            person.as_str(),
            &csrf,
            now,
            now + SESSION_ABSOLUTE,
        )
        .await
    {
        return Err(Box::new(super::view::internal_error(app, ctx, &e).await));
    }
    tracing::info!(person = %person, provider = kind.as_str(), "console sign-in");
    app.security_event(
        NewSecurityEvent::new(SecurityEventKind::LoginSucceeded)
            .actor(person.as_str())
            .ip(ctx.client_ip)
            .detail(EventDetail {
                identity_kind: Some(kind),
                ..EventDetail::default()
            }),
    );
    let resp = Redirect::to("/console").into_response();
    let resp = with_cookie(
        resp,
        &secret_cookie(SESSION_COOKIE, &session_id, SESSION_ABSOLUTE.num_seconds()),
    );
    let resp = with_cookie(resp, &clear_cookie(PRE_COOKIE));
    let resp = if ctx.challenge().is_some() {
        with_cookie(resp, &clear_cookie(MFA_COOKIE))
    } else {
        resp
    };
    Ok((
        resp,
        Session {
            id_hash,
            user_id: person.as_str().to_owned(),
            csrf,
        },
    ))
}

/// Attaches the identity to the session's person; never merges persons.
async fn bind(app: &App, ctx: &ReqCtx, session: &Session, profile: &IdentityProfile) -> Response {
    let person = PersonId::from_stored(session.user_id.as_str());
    let outcome = match app
        .store()
        .accounts()
        .bind_identity(&person, profile, app.now())
        .await
    {
        Ok(o) => o,
        Err(e) => return super::view::internal_error(app, ctx, &e).await,
    };
    let event = |kind: SecurityEventKind| {
        NewSecurityEvent::new(kind)
            .actor(person.as_str())
            .ip(ctx.client_ip)
            .detail(EventDetail {
                identity_kind: Some(profile.kind),
                ..EventDetail::default()
            })
    };
    let flash = match outcome {
        BindOutcome::Bound => {
            tracing::info!(person = %person, provider = profile.kind.as_str(), "identity bound");
            app.security_event(event(SecurityEventKind::IdentityBound));
            Flash::success(Message::new(match profile.kind {
                IdentityKind::Discord => "account-flash-bound-discord",
                IdentityKind::Line => "account-flash-bound-line",
            }))
        }
        BindOutcome::AlreadyYours => Flash::info(Message::new("account-flash-already")),
        BindOutcome::OwnedByOther => {
            tracing::info!(person = %person, provider = profile.kind.as_str(), "identity binding refused: owned by another person");
            app.security_event(event(SecurityEventKind::IdentityBindRefused));
            Flash::danger(Message::new(match profile.kind {
                IdentityKind::Discord => "account-error-owned-discord",
                IdentityKind::Line => "account-error-owned-line",
            }))
        }
        BindOutcome::KindTaken => Flash::danger(Message::new("account-error-kind-taken")),
    };
    back_to_account(app, session, flash).await
}

/// `POST /console/logout`.
pub(crate) async fn logout(State(app): State<App>, ctx: ReqCtx) -> Response {
    // Leaving the second step of a 2FA sign-in (console-totp-2fa).
    if let Some(c) = ctx.challenge() {
        if let Err(e) = app.store().mfa().delete_challenge(&c.id_hash).await {
            return super::view::internal_error(&app, &ctx, &e).await;
        }
        let resp = Redirect::to("/console/login?reason=signed-out").into_response();
        return with_cookie(resp, &clear_cookie(MFA_COOKIE));
    }
    if let Some(s) = ctx.session() {
        if let Err(e) = app.store().console().delete_session(&s.id_hash).await {
            return super::view::internal_error(&app, &ctx, &e).await;
        }
        app.security_event(
            NewSecurityEvent::new(SecurityEventKind::Logout)
                .actor(s.user_id.clone())
                .ip(ctx.client_ip),
        );
    }
    let resp = Redirect::to("/console/login?reason=signed-out").into_response();
    with_cookie(resp, &clear_cookie(SESSION_COOKIE))
}
