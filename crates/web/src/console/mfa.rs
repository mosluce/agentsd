//! Console two-factor authentication (console-totp-2fa, console-two-factor
//! spec).
//!
//! * Signing in: [`super::auth`] hands a person with 2FA to
//!   [`begin_challenge`] instead of creating a session. The challenge cookie
//!   reaches only `/console/2fa` (the session layer redirects everything
//!   else there), where `POST` checks a TOTP or recovery code and then
//!   creates the session ([`super::auth::start_session`]).
//! * The account page's section ([`MfaView`]) turns 2FA on (start, scan,
//!   confirm with a code; the recovery codes are shown once in the response,
//!   never stored or redirected), regenerates the recovery codes (TOTP only)
//!   and turns 2FA off (TOTP or recovery code). Turning it on or off signs
//!   the person out everywhere else and gives this browser a new session id.
//!
//! Codes and secrets never reach the log, the security events or a flash
//! message.

use agents_store::{
    ConfirmSetup, EventDetail, Guarded, IdentityKind, MfaStatus, NewSecurityEvent, PersonId,
    SecurityEventKind, StoreError, Via,
};
use askama::Template;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::auth::{start_session, with_cookie};
use super::security::{
    MFA_COOKIE, SESSION_COOKIE, clear_cookie, random_token, secret_cookie, sha256,
};
use super::session::{Auth, MFA_PATH, ReqCtx, SESSION_ABSOLUTE, Session};
use super::view::{self, Flash, Shell, render, set_flash};
use super::{App, Message};

/// Where the account page's 2FA section is.
const ACCOUNT_MFA: &str = "/console/account#mfa";

// ----- second step -------------------------------------------------------------

/// Starts the second step for `person`, who passed OAuth with `kind`: no
/// session, a challenge cookie (5 minutes) and a redirect to `/console/2fa`.
pub(crate) async fn begin_challenge(
    app: &App,
    ctx: &ReqCtx,
    person: &PersonId,
    kind: IdentityKind,
) -> Response {
    let now = app.now();
    // A session of this browser (another person, or this one again) ends.
    if let Some(old) = ctx.session()
        && let Err(e) = app.store().console().delete_session(&old.id_hash).await
    {
        return view::internal_error(app, ctx, &e).await;
    }
    let value = random_token();
    let csrf = random_token();
    if let Err(e) = app
        .store()
        .mfa()
        .create_challenge(&sha256(value.as_bytes()), person, &csrf, kind, now)
        .await
    {
        return view::internal_error(app, ctx, &e).await;
    }
    tracing::info!(person = %person, provider = kind.as_str(), "console sign-in: second step");
    app.security_event(
        NewSecurityEvent::new(SecurityEventKind::MfaChallengeIssued)
            .actor(person.as_str())
            .ip(ctx.client_ip)
            .detail(identity(kind)),
    );
    let resp = Redirect::to(MFA_PATH).into_response();
    let resp = with_cookie(
        resp,
        &secret_cookie(
            MFA_COOKIE,
            &value,
            agents_store::MFA_CHALLENGE_TTL.num_seconds(),
        ),
    );
    let resp = with_cookie(resp, &clear_cookie(super::security::PRE_COOKIE));
    if ctx.session().is_some() {
        with_cookie(resp, &clear_cookie(SESSION_COOKIE))
    } else {
        resp
    }
}

fn identity(kind: IdentityKind) -> EventDetail {
    EventDetail {
        identity_kind: Some(kind),
        ..EventDetail::default()
    }
}

#[derive(Template)]
#[template(path = "console/mfa.html")]
pub struct MfaPage {
    pub shell: Shell,
    pub error: Option<String>,
}

fn challenge_page(ctx: &ReqCtx, status: StatusCode, error: Option<String>) -> Response {
    let mut shell = Shell::new(ctx, None);
    shell.path = MFA_PATH.to_owned();
    render(status, &MfaPage { shell, error })
}

/// `GET /console/2fa`.
pub(crate) async fn page(ctx: ReqCtx) -> Response {
    match &ctx.auth {
        Auth::MfaPending(_) => challenge_page(&ctx, StatusCode::OK, None),
        Auth::Active(_) => Redirect::to("/console").into_response(),
        Auth::None | Auth::Expired => ctx.login_redirect(),
    }
}

#[derive(Deserialize)]
pub(crate) struct CodeForm {
    #[serde(default)]
    code: String,
}

/// Minutes until `until`, rounded up, at least 1.
pub(crate) fn minutes_left(now: DateTime<Utc>, until: DateTime<Utc>) -> i64 {
    let secs = (until - now).num_seconds().max(0);
    ((secs + 59) / 60).max(1)
}

/// Records a failed code check (and the lockout it started, if any).
pub(crate) fn failed_events(
    app: &App,
    ctx: &ReqCtx,
    person: &str,
    kind: Option<IdentityKind>,
    locked: Option<DateTime<Utc>>,
) {
    let detail = EventDetail {
        identity_kind: kind,
        ..EventDetail::default()
    };
    app.security_event(
        NewSecurityEvent::new(SecurityEventKind::MfaFailed)
            .actor(person)
            .ip(ctx.client_ip)
            .detail(detail.clone()),
    );
    if locked.is_some() {
        tracing::info!(person, "2FA locked after repeated wrong codes");
        app.security_event(
            NewSecurityEvent::new(SecurityEventKind::MfaLocked)
                .actor(person)
                .ip(ctx.client_ip)
                .detail(detail),
        );
    }
}

/// `POST /console/2fa`: the second step.
pub(crate) async fn verify(
    State(app): State<App>,
    ctx: ReqCtx,
    axum::Form(form): axum::Form<CodeForm>,
) -> Response {
    let Some(challenge) = ctx.challenge().cloned() else {
        return match ctx.auth {
            Auth::Active(_) => Redirect::to("/console").into_response(),
            _ => ctx.login_redirect(),
        };
    };
    let person = PersonId::from_stored(challenge.person_id.as_str());
    let now = app.now();
    let outcome = match app
        .store()
        .mfa()
        .verify_login(&app.deps.master_key, &person, &form.code, now)
        .await
    {
        Ok(o) => o,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    match outcome {
        Guarded::Done(via) => {
            if let Err(e) = app.store().mfa().delete_challenge(&challenge.id_hash).await {
                return view::internal_error(&app, &ctx, &e).await;
            }
            if let Via::RecoveryCode { .. } = via {
                app.security_event(
                    NewSecurityEvent::new(SecurityEventKind::MfaRecoveryCodeUsed)
                        .actor(person.as_str())
                        .ip(ctx.client_ip)
                        .detail(identity(challenge.login_kind)),
                );
            }
            let (resp, session) =
                match start_session(&app, &ctx, &person, challenge.login_kind).await {
                    Ok(v) => v,
                    Err(resp) => return *resp,
                };
            if let Via::RecoveryCode { remaining } = via {
                set_flash(
                    &app,
                    &session,
                    &Flash::warning(
                        Message::new("mfa-flash-recovery-used").num("count", i64::from(remaining)),
                    ),
                )
                .await;
            }
            resp
        }
        Guarded::Failed { locked_until } => {
            failed_events(
                &app,
                &ctx,
                person.as_str(),
                Some(challenge.login_kind),
                locked_until,
            );
            let error = match locked_until {
                Some(until) => ctx.tr.msg(
                    &Message::new("mfa-error-locked").num("minutes", minutes_left(now, until)),
                ),
                None => ctx.tr.t("mfa-error-wrong"),
            };
            challenge_page(&ctx, StatusCode::UNPROCESSABLE_ENTITY, Some(error))
        }
        Guarded::Locked(until) => {
            let error = ctx
                .tr
                .msg(&Message::new("mfa-error-locked").num("minutes", minutes_left(now, until)));
            challenge_page(&ctx, StatusCode::TOO_MANY_REQUESTS, Some(error))
        }
        // 2FA was turned off or reset meanwhile: start over.
        Guarded::NotEnabled => {
            let _ = app.store().mfa().delete_challenge(&challenge.id_hash).await;
            let resp = Redirect::to("/console/login?reason=expired").into_response();
            with_cookie(resp, &clear_cookie(MFA_COOKIE))
        }
    }
}

// ----- account page section ------------------------------------------------------

/// The 2FA section of the account page.
pub struct MfaView {
    /// `off`, `pending` or `on`.
    pub state: &'static str,
    /// Pending: the QR code of the otpauth URI, inline SVG.
    pub qr_svg: String,
    /// Pending: the secret in groups of four, for manual entry.
    pub secret: String,
    /// On: the date it was turned on.
    pub enabled: String,
    /// On: unused recovery codes.
    pub codes_left: u32,
}

impl MfaView {
    fn new(state: &'static str) -> Self {
        Self {
            state,
            qr_svg: String::new(),
            secret: String::new(),
            enabled: String::new(),
            codes_left: 0,
        }
    }
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
fn uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The `otpauth://` URI authenticator apps scan (D3): issuer is the
/// console's host, the label the account's name.
pub(crate) fn otpauth_uri(issuer: &str, account: &str, secret: &str) -> String {
    let issuer = uri_component(issuer);
    format!(
        "otpauth://totp/{issuer}:{}?secret={secret}&issuer={issuer}",
        uri_component(account)
    )
}

/// `data` as an inline SVG QR code (no XML declaration).
fn qr_svg(data: &str) -> Option<String> {
    use qrcode::render::svg;
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let svg = code
        .render::<svg::Color<'_>>()
        .min_dimensions(200, 200)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .build();
    let start = svg.find("<svg")?;
    Some(svg[start..].to_owned())
}

/// `ABCDEFGH…` as `ABCD EFGH …`.
fn grouped(secret: &str) -> String {
    secret
        .as_bytes()
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The section for `person` (`name` labels the authenticator entry).
pub(crate) async fn section(
    app: &App,
    person: &PersonId,
    name: &str,
) -> Result<MfaView, StoreError> {
    let now = app.now();
    let mfa = app.store().mfa();
    Ok(match mfa.status(person, now).await? {
        MfaStatus::Off => MfaView::new("off"),
        MfaStatus::On {
            enabled_at,
            recovery_codes_left,
        } => MfaView {
            enabled: view::date(enabled_at),
            codes_left: recovery_codes_left,
            ..MfaView::new("on")
        },
        MfaStatus::Pending { .. } => {
            match mfa
                .pending_secret(&app.deps.master_key, person, now)
                .await?
            {
                Some(secret) => {
                    let issuer = app.deps.public_url.host_str().unwrap_or("console");
                    let uri = otpauth_uri(issuer, name, secret.expose());
                    MfaView {
                        qr_svg: qr_svg(&uri).unwrap_or_default(),
                        secret: grouped(secret.expose()),
                        ..MfaView::new("pending")
                    }
                }
                None => MfaView::new("off"),
            }
        }
    })
}

#[derive(Template)]
#[template(path = "console/mfa_codes.html")]
pub struct CodesPage {
    pub shell: Shell,
    /// `account-mfa-codes-enabled` or `account-mfa-codes-regenerated`.
    pub intro: String,
    pub codes: Vec<String>,
}

/// The one-time page listing new recovery codes, never cached.
async fn codes_page(
    app: &App,
    ctx: &ReqCtx,
    session: &Session,
    intro: &str,
    codes: Vec<String>,
) -> Response {
    let shell = Shell::signed_in(app, ctx, session).await;
    let mut resp = render(
        StatusCode::OK,
        &CodesPage {
            intro: ctx.tr.t(intro),
            shell,
            codes,
        },
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// Gives the signed-in browser a new session id (after 2FA was turned on
/// or off; the store already deleted the person's other sessions). Returns
/// the new session and the request context that uses it.
async fn rotate(
    app: &App,
    ctx: &ReqCtx,
    old: &Session,
) -> Result<(Session, ReqCtx, String), StoreError> {
    let now = app.now();
    let console = app.store().console();
    let value = random_token();
    let csrf = random_token();
    let id_hash = sha256(value.as_bytes());
    console
        .create_session(&id_hash, &old.user_id, &csrf, now, now + SESSION_ABSOLUTE)
        .await?;
    console.delete_session(&old.id_hash).await?;
    let session = Session {
        id_hash,
        user_id: old.user_id.clone(),
        csrf,
    };
    let mut ctx = ctx.clone();
    ctx.auth = Auth::Active(session.clone());
    let cookie = secret_cookie(SESSION_COOKIE, &value, SESSION_ABSOLUTE.num_seconds());
    Ok((session, ctx, cookie))
}

async fn back(app: &App, session: &Session, flash: Flash) -> Response {
    set_flash(app, session, &flash).await;
    Redirect::to(ACCOUNT_MFA).into_response()
}

/// The flash of a failed code check on the account page.
fn failure_flash(now: DateTime<Utc>, locked: Option<DateTime<Utc>>) -> Flash {
    Flash::danger(match locked {
        Some(until) => Message::new("mfa-error-locked").num("minutes", minutes_left(now, until)),
        None => Message::new("mfa-error-wrong"),
    })
}

/// `POST /console/account/2fa/setup`: starts (or restarts) setting up 2FA.
pub(crate) async fn setup(State(app): State<App>, ctx: ReqCtx) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    if super::view::is_test_session(&ctx) {
        return super::view::test_account_refused(&app, &ctx).await;
    }
    let person = PersonId::from_stored(session.user_id.as_str());
    match app
        .store()
        .mfa()
        .start_setup(&app.deps.master_key, &person, app.now())
        .await
    {
        Ok(_) => Redirect::to(ACCOUNT_MFA).into_response(),
        Err(StoreError::Conflict(_)) => {
            back(
                &app,
                session,
                Flash::info(Message::new("account-mfa-error-already-on")),
            )
            .await
        }
        Err(e) => view::internal_error(&app, &ctx, &e).await,
    }
}

/// `POST /console/account/2fa/enable`: confirms the setup with a code.
pub(crate) async fn enable(
    State(app): State<App>,
    ctx: ReqCtx,
    axum::Form(form): axum::Form<CodeForm>,
) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    if super::view::is_test_session(&ctx) {
        return super::view::test_account_refused(&app, &ctx).await;
    }
    let person = PersonId::from_stored(session.user_id.as_str());
    let outcome = match app
        .store()
        .mfa()
        .confirm_setup(
            &app.deps.master_key,
            &person,
            &form.code,
            Some(&session.id_hash),
            app.now(),
        )
        .await
    {
        Ok(o) => o,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    match outcome {
        ConfirmSetup::Enabled { recovery_codes } => {
            tracing::info!(person = %person, "2FA turned on");
            app.security_event(
                NewSecurityEvent::new(SecurityEventKind::MfaEnabled)
                    .actor(person.as_str())
                    .ip(ctx.client_ip),
            );
            let (new, ctx2, cookie) = match rotate(&app, &ctx, session).await {
                Ok(v) => v,
                Err(e) => return view::internal_error(&app, &ctx, &e).await,
            };
            let resp = codes_page(
                &app,
                &ctx2,
                &new,
                "account-mfa-codes-enabled",
                recovery_codes,
            )
            .await;
            with_cookie(resp, &cookie)
        }
        ConfirmSetup::WrongCode => {
            back(
                &app,
                session,
                Flash::danger(Message::new("mfa-error-wrong")),
            )
            .await
        }
        ConfirmSetup::NoSetup => {
            back(
                &app,
                session,
                Flash::danger(Message::new("account-mfa-error-setup-expired")),
            )
            .await
        }
    }
}

/// `POST /console/account/2fa/disable`: turns 2FA off after a TOTP or
/// recovery code.
pub(crate) async fn disable(
    State(app): State<App>,
    ctx: ReqCtx,
    axum::Form(form): axum::Form<CodeForm>,
) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    if super::view::is_test_session(&ctx) {
        return super::view::test_account_refused(&app, &ctx).await;
    }
    let person = PersonId::from_stored(session.user_id.as_str());
    let mfa = app.store().mfa();
    // An operator must keep 2FA (console-operator-tools D4).
    let operator_flash = || Flash::danger(Message::new("account-mfa-error-operator"));
    match mfa.disable_blockers(&person).await {
        Ok(b) if b.is_empty() => {}
        Ok(b) if b.contains(&agents_store::DisableBlocker::Operator) => {
            return back(&app, session, operator_flash()).await;
        }
        Ok(_) => {
            return back(
                &app,
                session,
                Flash::danger(Message::new("account-mfa-error-cannot-disable")),
            )
            .await;
        }
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    }
    let now = app.now();
    let outcome = match mfa
        .disable(
            &app.deps.master_key,
            &person,
            &form.code,
            Some(&session.id_hash),
            now,
        )
        .await
    {
        Ok(o) => o,
        // Granted between the check above and here.
        Err(StoreError::Conflict(_)) => return back(&app, session, operator_flash()).await,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    match outcome {
        Guarded::Done(_) => {
            tracing::info!(person = %person, "2FA turned off");
            app.security_event(
                NewSecurityEvent::new(SecurityEventKind::MfaDisabled)
                    .actor(person.as_str())
                    .ip(ctx.client_ip),
            );
            let (new, _, cookie) = match rotate(&app, &ctx, session).await {
                Ok(v) => v,
                Err(e) => return view::internal_error(&app, &ctx, &e).await,
            };
            let resp = back(
                &app,
                &new,
                Flash::success(Message::new("account-mfa-flash-disabled")),
            )
            .await;
            with_cookie(resp, &cookie)
        }
        Guarded::Failed { locked_until } => {
            failed_events(&app, &ctx, person.as_str(), None, locked_until);
            back(&app, session, failure_flash(now, locked_until)).await
        }
        Guarded::Locked(until) => back(&app, session, failure_flash(now, Some(until))).await,
        Guarded::NotEnabled => {
            back(
                &app,
                session,
                Flash::info(Message::new("account-mfa-error-off")),
            )
            .await
        }
    }
}

/// `POST /console/account/2fa/recovery-codes`: new recovery codes after a
/// TOTP code (recovery codes are not accepted here).
pub(crate) async fn regenerate(
    State(app): State<App>,
    ctx: ReqCtx,
    axum::Form(form): axum::Form<CodeForm>,
) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    if super::view::is_test_session(&ctx) {
        return super::view::test_account_refused(&app, &ctx).await;
    }
    let person = PersonId::from_stored(session.user_id.as_str());
    let now = app.now();
    let outcome = match app
        .store()
        .mfa()
        .regenerate_recovery_codes(&app.deps.master_key, &person, &form.code, now)
        .await
    {
        Ok(o) => o,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    match outcome {
        Guarded::Done(codes) => {
            tracing::info!(person = %person, "2FA recovery codes regenerated");
            app.security_event(
                NewSecurityEvent::new(SecurityEventKind::MfaRecoveryCodesRegenerated)
                    .actor(person.as_str())
                    .ip(ctx.client_ip),
            );
            codes_page(&app, &ctx, session, "account-mfa-codes-regenerated", codes).await
        }
        Guarded::Failed { locked_until } => {
            failed_events(&app, &ctx, person.as_str(), None, locked_until);
            back(&app, session, failure_flash(now, locked_until)).await
        }
        Guarded::Locked(until) => back(&app, session, failure_flash(now, Some(until))).await,
        Guarded::NotEnabled => {
            back(
                &app,
                session,
                Flash::info(Message::new("account-mfa-error-off")),
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otpauth_uri_escapes_issuer_and_label() {
        assert_eq!(
            otpauth_uri("console.example.com", "Mei Chen", "ABCDEF234567"),
            "otpauth://totp/console.example.com:Mei%20Chen?secret=ABCDEF234567&issuer=console.example.com"
        );
        assert_eq!(
            otpauth_uri("a.test", "x:y&z=1?", "S"),
            "otpauth://totp/a.test:x%3Ay%26z%3D1%3F?secret=S&issuer=a.test"
        );
        assert!(otpauth_uri("a.test", "陳", "S").contains("%E9%99%B3"));
    }

    #[test]
    fn qr_is_an_inline_svg() {
        let svg = qr_svg("otpauth://totp/a:b?secret=ABC&issuer=a").unwrap();
        assert!(svg.starts_with("<svg"), "{}", &svg[..40]);
        assert!(!svg.contains("<?xml"));
        assert!(!svg.contains("<script"));
    }

    #[test]
    fn secrets_are_grouped_by_four() {
        assert_eq!(grouped("ABCDEFGHIJ"), "ABCD EFGH IJ");
    }

    #[test]
    fn minutes_round_up() {
        let t = chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap();
        assert_eq!(minutes_left(t, t + chrono::Duration::seconds(61)), 2);
        assert_eq!(minutes_left(t, t), 1);
    }
}
