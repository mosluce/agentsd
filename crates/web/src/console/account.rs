//! Account page (console-line-login D4): the signed-in person's Discord and
//! LINE identities, binding the other kind, unbinding one while another
//! remains, their two-step verification (console-totp-2fa, handled in
//! [`super::mfa`]) and their direct-message workspace (chosen on the
//! workspaces page).
//!
//! Binding starts in [`super::auth`] (`POST /console/account/bind/*`) and
//! comes back here with a flash message.

use agents_core::TenantStatus;
use agents_store::{
    EventDetail, IdentityKind, NewSecurityEvent, PersonId, SecurityEventKind, UnbindOutcome,
};
use askama::Template;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::session::ReqCtx;
use super::view::{self, Flash, Shell, render, set_flash};
use super::{App, Message};

/// The product name of an identity kind (not translated).
pub fn identity_label(kind: IdentityKind) -> &'static str {
    match kind {
        IdentityKind::Discord => "Discord",
        IdentityKind::Line => "LINE",
    }
}

pub struct IdentityRow {
    /// `discord` or `line` (form value of the unbind button).
    pub kind: &'static str,
    pub label: &'static str,
    pub name: String,
    /// `@username` (Discord), empty otherwise.
    pub username: String,
    pub bound: String,
}

#[derive(Template)]
#[template(path = "console/account.html")]
pub struct AccountPage {
    pub shell: Shell,
    pub identities: Vec<IdentityRow>,
    /// Unbinding is offered only while another identity remains.
    pub can_unbind: bool,
    /// Kinds that can still be bound: (form path segment, label).
    pub bindable: Vec<(&'static str, &'static str)>,
    /// The chosen direct-message workspace's name, if any and still owned.
    pub dm_workspace: Option<String>,
    /// The person owns two or more workspaces, so the choice matters.
    pub dm_choice: bool,
    /// The two-step verification section.
    pub mfa: super::mfa::MfaView,
    /// A test account (staging-e2e-session D5): no identities to bind and
    /// no two-step verification.
    pub test_account: bool,
}

/// `GET /console/account`.
pub(crate) async fn page(State(app): State<App>, ctx: ReqCtx) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    let person = PersonId::from_stored(session.user_id.as_str());
    let accounts = app.store().accounts();
    let identities = match accounts.identities_of(&person).await {
        Ok(i) => i,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    let mut bindable = Vec::new();
    for kind in IdentityKind::ALL {
        let offered = match kind {
            IdentityKind::Discord => true,
            IdentityKind::Line => app.deps.line_login.is_some(),
        };
        if offered && !person.is_test() && !identities.iter().any(|i| i.kind == kind) {
            bindable.push((kind.as_str(), identity_label(kind)));
        }
    }
    let owned = match accounts.owner_tenants(&person).await {
        Ok(t) => t,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    let chosen = match accounts.dm_workspace(&person).await {
        Ok(t) => t.filter(|t| owned.contains(t)),
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    let dm_workspace = match chosen {
        Some(t) => match app.store().operator().tenant(t).await {
            Ok(Some(tenant)) if tenant.status != TenantStatus::Deleting => Some(tenant.name),
            Ok(_) => None,
            Err(e) => return view::internal_error(&app, &ctx, &e).await,
        },
        None => None,
    };
    let rows = identities
        .iter()
        .map(|i| IdentityRow {
            kind: i.kind.as_str(),
            label: identity_label(i.kind),
            name: i.display_name.clone(),
            username: if i.username.is_empty() {
                String::new()
            } else {
                format!("@{}", i.username)
            },
            bound: view::date(i.bound_at),
        })
        .collect();
    let name = app
        .person_name(&session.user_id)
        .await
        .unwrap_or_else(|| session.user_id.clone());
    let mfa = match super::mfa::section(&app, &person, &name).await {
        Ok(m) => m,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    let shell = Shell::signed_in(&app, &ctx, session).await;
    render(
        StatusCode::OK,
        &AccountPage {
            shell,
            can_unbind: identities.len() > 1,
            identities: rows,
            bindable,
            dm_workspace,
            dm_choice: owned.len() > 1,
            mfa,
            test_account: person.is_test(),
        },
    )
}

#[derive(Deserialize)]
pub(crate) struct UnbindForm {
    #[serde(default)]
    kind: String,
}

/// `POST /console/account/unbind`: removes one of the person's identities,
/// unless it is their last. The current session stays valid.
pub(crate) async fn unbind(
    State(app): State<App>,
    ctx: ReqCtx,
    axum::Form(form): axum::Form<UnbindForm>,
) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    let Some(kind) = IdentityKind::parse(form.kind.trim()) else {
        set_flash(
            &app,
            session,
            &Flash::danger(Message::new("account-error-not-bound")),
        )
        .await;
        return Redirect::to("/console/account").into_response();
    };
    let person = PersonId::from_stored(session.user_id.as_str());
    let flash = match app.store().accounts().unbind_identity(&person, kind).await {
        Ok(UnbindOutcome::Unbound) => {
            tracing::info!(person = %person, provider = kind.as_str(), "identity unbound");
            app.security_event(
                NewSecurityEvent::new(SecurityEventKind::IdentityUnbound)
                    .actor(person.as_str())
                    .ip(ctx.client_ip)
                    .detail(EventDetail {
                        identity_kind: Some(kind),
                        ..EventDetail::default()
                    }),
            );
            Flash::success(Message::new(match kind {
                IdentityKind::Discord => "account-flash-unbound-discord",
                IdentityKind::Line => "account-flash-unbound-line",
            }))
        }
        Ok(UnbindOutcome::LastIdentity) => Flash::danger(Message::new("account-error-last")),
        Ok(UnbindOutcome::NotBound) => Flash::danger(Message::new("account-error-not-bound")),
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    set_flash(&app, session, &flash).await;
    Redirect::to("/console/account").into_response()
}
