//! Workspace entry: the console home redirect, the workspace picker (with
//! the person's direct-message workspace, shared by Discord DMs to the
//! shared bot and LINE 1:1; console-line-login D6) and creating a workspace
//! with an invite code.

use agents_core::{TenantId, TenantRole, TenantStatus};
use agents_store::{
    DmWorkspaceError, InviteFailure, Membership, NewSecurityEvent, SecurityEventKind, StoreError,
};
use askama::Template;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::session::ReqCtx;
use super::view::{Flash, FormErrors, Shell, render, set_flash};
use super::workspace::{BotBadge, bot_badge};
use super::{App, Message};

/// Longest workspace name (Unicode characters), `docs/console-ux.md` §7.3.
pub const WORKSPACE_NAME_MAX: usize = 60;

/// `GET /console`: sends the user where they most likely want to go.
pub(crate) async fn home(State(app): State<App>, ctx: ReqCtx) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    let memberships = match app
        .store()
        .operator()
        .tenants_of_user(&session.user_id)
        .await
    {
        Ok(m) => m,
        Err(e) => return super::view::internal_error(&app, &ctx, &e).await,
    };
    let visible: Vec<_> = memberships
        .iter()
        .filter(|m| m.tenant.status != TenantStatus::Deleting)
        .collect();
    match visible.as_slice() {
        [] => Redirect::to("/console/workspaces/new").into_response(),
        [one] => Redirect::to(&format!("/console/w/{}", one.tenant.id)).into_response(),
        _ => Redirect::to("/console/workspaces").into_response(),
    }
}

pub struct WorkspaceRow {
    pub id: String,
    pub name: String,
    pub role: String,
    pub role_tone: &'static str,
    pub bot: BotBadge,
    pub suspended: bool,
}

#[derive(Template)]
#[template(path = "console/workspaces.html")]
pub struct WorkspacesPage {
    pub shell: Shell,
    pub rows: Vec<WorkspaceRow>,
    /// The direct-message workspace selector; only for people who own two
    /// or more candidate workspaces.
    pub dm: Option<DmChoice>,
}

/// The person's direct-message workspace choice (Discord DMs to the shared
/// bot and LINE 1:1 share it).
pub struct DmChoice {
    /// Candidates (id, name): workspaces the person owns and that are
    /// active; with LINE off, only `shared` mode ones (the shared bot is
    /// then the only DM channel).
    pub options: Vec<(String, String)>,
    /// The chosen workspace, if it is still a candidate.
    pub current: Option<String>,
}

impl DmChoice {
    pub fn is_current(&self, id: &str) -> bool {
        self.current.as_deref() == Some(id)
    }
}

/// The workspaces a person may choose for direct messages: every active
/// workspace they own when the platform runs LINE (LINE 1:1 reaches any of
/// them), else only `shared` mode ones (the shared bot is the only DM
/// channel). Empty without either channel.
async fn dm_candidates(app: &App, user_id: &str) -> Result<Vec<TenantId>, StoreError> {
    if app.deps.line.is_some() {
        app.store()
            .accounts()
            .owner_tenants(&agents_store::PersonId::from_stored(user_id))
            .await
    } else if app.deps.bot_status.shared().is_some_and(|s| s.enabled()) {
        app.store().operator().dm_candidate_tenants(user_id).await
    } else {
        Ok(Vec::new())
    }
}

/// The person's direct-message workspace selector, or `None` when it would
/// have fewer than two options or the platform has no DM channel (neither
/// the shared bot nor LINE).
pub(crate) async fn dm_choice(
    app: &App,
    user_id: &str,
    memberships: &[Membership],
) -> Result<Option<DmChoice>, StoreError> {
    let operator = app.store().operator();
    let candidates = dm_candidates(app, user_id).await?;
    if candidates.len() < 2 {
        return Ok(None);
    }
    let name = |id: &TenantId| {
        memberships
            .iter()
            .find(|m| m.tenant.id == *id)
            .map_or_else(|| id.to_string(), |m| m.tenant.name.clone())
    };
    let current = operator
        .dm_workspace(user_id)
        .await?
        .filter(|t| candidates.contains(t))
        .map(|t| t.to_string());
    Ok(Some(DmChoice {
        options: candidates
            .iter()
            .map(|id| (id.to_string(), name(id)))
            .collect(),
        current,
    }))
}

/// `GET /console/workspaces`.
pub(crate) async fn list(State(app): State<App>, ctx: ReqCtx) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    let memberships = match app
        .store()
        .operator()
        .tenants_of_user(&session.user_id)
        .await
    {
        Ok(m) => m,
        Err(e) => return super::view::internal_error(&app, &ctx, &e).await,
    };
    let tr = ctx.tr;
    let mut rows = Vec::new();
    for m in memberships
        .iter()
        .filter(|m| m.tenant.status != TenantStatus::Deleting)
    {
        let bot = match bot_badge(&app, &m.tenant, tr).await {
            Ok(b) => b,
            Err(e) => return super::view::internal_error(&app, &ctx, &e).await,
        };
        let (role, role_tone) = match m.role {
            TenantRole::Owner => (tr.t("workspaces-role-owner"), "info"),
            TenantRole::Admin => (tr.t("workspaces-role-admin"), "neutral"),
        };
        rows.push(WorkspaceRow {
            id: m.tenant.id.to_string(),
            name: m.tenant.name.clone(),
            role,
            role_tone,
            bot,
            suspended: m.tenant.status == TenantStatus::Suspended,
        });
    }
    if rows.is_empty() {
        return Redirect::to("/console/workspaces/new").into_response();
    }
    let dm = match dm_choice(&app, &session.user_id, &memberships).await {
        Ok(d) => d,
        Err(e) => return super::view::internal_error(&app, &ctx, &e).await,
    };
    let shell = Shell::signed_in(&app, &ctx, session).await;
    render(StatusCode::OK, &WorkspacesPage { shell, rows, dm })
}

#[derive(Deserialize)]
pub(crate) struct DmForm {
    #[serde(default)]
    workspace: String,
}

/// `POST /console/workspaces/dm`: chooses the workspace that receives the
/// person's direct messages (Discord shared bot and LINE 1:1). Only active
/// workspaces the person owns are accepted (the store checks); the choice is
/// the person's own and never affects other owners.
pub(crate) async fn set_dm_workspace(
    State(app): State<App>,
    ctx: ReqCtx,
    axum::Form(form): axum::Form<DmForm>,
) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    let candidates = match dm_candidates(&app, &session.user_id).await {
        Ok(c) => c,
        Err(e) => return super::view::internal_error(&app, &ctx, &e).await,
    };
    let owned = match app
        .store()
        .accounts()
        .owner_tenants(&agents_store::PersonId::from_stored(
            session.user_id.as_str(),
        ))
        .await
    {
        Ok(o) => o,
        Err(e) => return super::view::internal_error(&app, &ctx, &e).await,
    };
    let result = match form.workspace.trim().parse::<TenantId>() {
        // An active workspace the person owns but the selector does not
        // offer (an own-bot one while the shared bot is the only DM
        // channel). Anything else not owned or suspended is refused by the
        // store with its own reason.
        Ok(tenant) if !candidates.contains(&tenant) && owned.contains(&tenant) => {
            set_flash(
                &app,
                session,
                &Flash::danger(Message::new("workspaces-dm-error-unavailable")),
            )
            .await;
            return Redirect::to("/console/workspaces#dm-workspace").into_response();
        }
        Ok(tenant) => app
            .store()
            .accounts()
            .set_dm_workspace(
                &agents_store::PersonId::from_stored(session.user_id.as_str()),
                tenant,
                app.now(),
            )
            .await
            .map(|()| tenant),
        Err(_) => Err(DmWorkspaceError::NotOwner),
    };
    let flash = match result {
        Ok(tenant) => {
            tracing::info!(user_id = %session.user_id, tenant = %tenant, "console set DM workspace");
            Flash::success(Message::new("workspaces-dm-flash-saved"))
        }
        Err(DmWorkspaceError::NotOwner) => {
            Flash::danger(Message::new("workspaces-dm-error-not-owner"))
        }
        Err(DmWorkspaceError::Suspended) => {
            Flash::danger(Message::new("workspaces-dm-error-suspended"))
        }
        Err(DmWorkspaceError::Store(e)) => {
            return super::view::internal_error(&app, &ctx, &e).await;
        }
    };
    set_flash(&app, session, &flash).await;
    Redirect::to("/console/workspaces#dm-workspace").into_response()
}

#[derive(Template)]
#[template(path = "console/workspace_new.html")]
pub struct NewWorkspacePage {
    pub shell: Shell,
    pub errors: FormErrors,
    pub name: String,
    pub max: usize,
}

/// `GET /console/workspaces/new`.
pub(crate) async fn new_form(State(app): State<App>, ctx: ReqCtx) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    let shell = Shell::signed_in(&app, &ctx, session).await;
    render(
        StatusCode::OK,
        &NewWorkspacePage {
            shell,
            errors: FormErrors::default(),
            name: String::new(),
            max: WORKSPACE_NAME_MAX,
        },
    )
}

#[derive(Deserialize)]
pub(crate) struct CreateForm {
    #[serde(default)]
    code: String,
    #[serde(default)]
    name: String,
}

/// Validates a workspace name (shared with settings); returns the trimmed
/// name or adds an error for `field`.
pub(crate) fn validate_workspace_name(raw: &str, field: &str, errors: &mut FormErrors) -> String {
    let name = raw.trim().to_owned();
    if name.is_empty() {
        errors.add(field, Message::new("workspaces-error-name-required"));
    } else if name.chars().count() > WORKSPACE_NAME_MAX {
        errors.add(
            field,
            Message::new("workspaces-error-name-length").num("max", WORKSPACE_NAME_MAX as i64),
        );
    }
    name
}

/// Minutes until `until`, rounded up, at least 1.
fn minutes_left(now: chrono::DateTime<chrono::Utc>, until: chrono::DateTime<chrono::Utc>) -> i64 {
    let secs = (until - now).num_seconds().max(0);
    ((secs + 59) / 60).max(1)
}

/// `POST /console/workspaces`: redeem an invite code.
pub(crate) async fn create(
    State(app): State<App>,
    ctx: ReqCtx,
    axum::Form(form): axum::Form<CreateForm>,
) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    if super::view::is_test_session(&ctx) {
        return super::view::test_account_refused(&app, &ctx).await;
    }
    let console = app.store().console();
    let now = app.now();
    let mut errors = FormErrors::default();
    // Codes are pasted; whitespace anywhere is ignored. (Codes are
    // base64url, where `-` is significant, so dashes are kept.)
    let code: String = form.code.chars().filter(|c| !c.is_whitespace()).collect();
    let name = validate_workspace_name(&form.name, "name", &mut errors);

    let locked = match console.invite_locked_until(&session.user_id, now).await {
        Ok(l) => l,
        Err(e) => return super::view::internal_error(&app, &ctx, &e).await,
    };
    if let Some(until) = locked {
        errors.items.insert(
            0,
            super::view::FieldError {
                field: "code".into(),
                message: Message::new("workspaces-error-rate-limited")
                    .num("minutes", minutes_left(now, until)),
            },
        );
    } else if code.is_empty() {
        errors.items.insert(
            0,
            super::view::FieldError {
                field: "code".into(),
                message: Message::new("workspaces-error-code-required"),
            },
        );
    } else if errors.is_empty() {
        match app
            .store()
            .operator()
            .redeem_invite(&code, &name, &session.user_id)
            .await
        {
            Ok(tenant) => {
                if let Err(e) = console.clear_invite_failures(&session.user_id).await {
                    tracing::warn!(error = %e, "cannot reset invite failures");
                }
                tracing::info!(tenant = %tenant.id, user_id = %session.user_id, "workspace created from invite");
                set_flash(
                    &app,
                    session,
                    &Flash::success(
                        Message::new("workspaces-flash-created").text("name", &tenant.name),
                    ),
                )
                .await;
                return Redirect::to(&format!("/console/w/{}/setup", tenant.id)).into_response();
            }
            Err(StoreError::InvalidInvite) => {
                let message = match console.record_invite_failure(&session.user_id, now).await {
                    Ok(InviteFailure::LockedUntil(until)) => {
                        tracing::info!(user_id = %session.user_id, "invite redemption locked out");
                        app.security_event(
                            NewSecurityEvent::new(SecurityEventKind::InviteLocked)
                                .actor(session.user_id.clone())
                                .ip(ctx.client_ip),
                        );
                        Message::new("workspaces-error-rate-limited")
                            .num("minutes", minutes_left(now, until))
                    }
                    Ok(InviteFailure::Counted { .. }) => {
                        Message::new("workspaces-error-code-invalid")
                    }
                    Err(e) => return super::view::internal_error(&app, &ctx, &e).await,
                };
                errors.add("code", message);
            }
            Err(StoreError::InvalidArgument(_)) => {
                errors.add(
                    "name",
                    Message::new("workspaces-error-name-length")
                        .num("max", WORKSPACE_NAME_MAX as i64),
                );
            }
            Err(e) => return super::view::internal_error(&app, &ctx, &e).await,
        }
    }
    let shell = Shell::signed_in(&app, &ctx, session).await;
    render(
        StatusCode::UNPROCESSABLE_ENTITY,
        &NewWorkspacePage {
            shell,
            // The invite code is a secret and is never echoed back.
            errors,
            name,
            max: WORKSPACE_NAME_MAX,
        },
    )
}
