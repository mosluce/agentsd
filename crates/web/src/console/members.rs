//! Members page (`docs/console-ux.md` §7.11): owners add admins, change
//! roles and remove members; admins see a read-only list. The store keeps
//! at least one owner; admins cannot remove anyone, including themselves.

use agents_core::TenantRole;
use agents_store::{
    EventDetail, IdentityKind, Member, MemberRoleName, PersonId, SecurityEventKind, StoreError,
};
use askama::Template;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::view::{self, Flash, FormErrors, Shell, render};
use super::workspace::Ws;
use super::{Message, Tr};

pub struct MemberRow {
    /// The member's person id (routes for role changes and removal).
    pub user_id: String,
    pub name: String,
    /// `@username` of the bound Discord identity, if any.
    pub username: String,
    /// The Discord user id of the bound Discord identity, if any.
    pub discord_id: Option<String>,
    /// The person has a bound LINE identity.
    pub line: bool,
    pub initials: String,
    pub owner: bool,
    pub joined: String,
    pub is_self: bool,
    /// The only owner, who therefore cannot be removed or demoted.
    pub last_owner: bool,
    /// Pays for the workspace (billing-accounts): cannot be removed or
    /// demoted until another owner takes over paying.
    pub payer: bool,
}

#[derive(Template)]
#[template(path = "console/members.html")]
pub struct MembersPage {
    pub shell: Shell,
    pub ws_url: String,
    pub owner: bool,
    pub rows: Vec<MemberRow>,
    pub errors: FormErrors,
    pub user_id_value: String,
}

/// The security-log name of a member role.
fn role_name(role: TenantRole) -> MemberRoleName {
    match role {
        TenantRole::Owner => MemberRoleName::Owner,
        TenantRole::Admin => MemberRoleName::Admin,
    }
}

/// A member event about `user` with its new `role`, if any.
fn member_event(
    ws: &Ws,
    kind: SecurityEventKind,
    user: &str,
    role: Option<TenantRole>,
) -> agents_store::NewSecurityEvent {
    ws.event(kind).subject(user).detail(EventDetail {
        role: role.map(role_name),
        ..EventDetail::default()
    })
}

async fn rows(ws: &Ws, tr: Tr) -> Result<Vec<MemberRow>, StoreError> {
    let members = ws.store().members().await?;
    let owners = members
        .iter()
        .filter(|m| m.role == TenantRole::Owner)
        .count();
    let payer = ws
        .app
        .store()
        .billing()
        .payer(ws.tenant.id)
        .await?
        .map(|p| p.account.owner_person_id);
    let accounts = ws.app.store().accounts();
    let ids: Vec<String> = members.iter().map(|m| m.user_id.clone()).collect();
    let persons = accounts.persons(&ids).await?;
    let mut identities = std::collections::HashMap::new();
    for id in &ids {
        identities.insert(
            id.clone(),
            accounts
                .identities_of(&PersonId::from_stored(id.as_str()))
                .await?,
        );
    }
    Ok(members
        .into_iter()
        .map(|m| {
            // Never signed in (added by Discord user id): no name yet.
            let signed_in = persons
                .get(&m.user_id)
                .filter(|p| p.last_login_at.is_some());
            let name = signed_in
                .map(|p| p.display_name.clone())
                .unwrap_or_else(|| tr.t("members-not-signed-in"));
            let ids = identities.remove(&m.user_id).unwrap_or_default();
            let discord = ids.iter().find(|i| i.kind == IdentityKind::Discord);
            MemberRow {
                initials: if signed_in.is_some() {
                    view::initials(&name)
                } else {
                    "?".into()
                },
                username: discord
                    .filter(|d| !d.username.is_empty())
                    .map(|d| format!("@{}", d.username))
                    .unwrap_or_default(),
                discord_id: discord.map(|d| d.ext_id.clone()),
                line: ids.iter().any(|i| i.kind == IdentityKind::Line),
                owner: m.role == TenantRole::Owner,
                joined: view::date(m.created_at),
                is_self: m.user_id == ws.session.user_id,
                last_owner: m.role == TenantRole::Owner && owners == 1,
                payer: payer.as_deref() == Some(m.user_id.as_str()),
                user_id: m.user_id,
                name,
            }
        })
        .collect())
}

async fn render_page(
    ws: &Ws,
    status: StatusCode,
    errors: FormErrors,
    user_id_value: String,
) -> Response {
    let tr = ws.tr();
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let rows = match rows(ws, tr).await {
        Ok(r) => r,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("members", &st).await;
    render(
        status,
        &MembersPage {
            shell,
            ws_url: ws.url(""),
            owner: ws.is_owner(),
            rows,
            errors,
            user_id_value,
        },
    )
}

/// 403 for owner-only actions attempted by an admin: the members page with
/// `common-error-owner-only`, nothing changed.
async fn owner_only(ws: &Ws) -> Response {
    let mut errors = FormErrors::default();
    errors.add("user_id", Message::new("common-error-owner-only"));
    render_page(ws, StatusCode::FORBIDDEN, errors, String::new()).await
}

/// `GET /console/w/{ws}/members`.
pub(crate) async fn page(ws: Ws) -> Response {
    render_page(&ws, StatusCode::OK, FormErrors::default(), String::new()).await
}

/// A Discord snowflake: 17-20 digits.
pub(crate) fn is_snowflake(v: &str) -> bool {
    (17..=20).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit())
}

/// A person id as members are keyed: a pre-accounts Discord snowflake or
/// `p_` + 26 base32 characters (console-line-login D1).
pub(crate) fn is_person_id(v: &str) -> bool {
    is_snowflake(v)
        || (v.len() == 28
            && v.starts_with("p_")
            && v[2..]
                .bytes()
                .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b)))
}

#[derive(Deserialize)]
pub(crate) struct AddForm {
    #[serde(default)]
    user_id: String,
}

/// `POST /console/w/{ws}/members`: add an admin (owner only).
pub(crate) async fn add(ws: Ws, axum::Form(form): axum::Form<AddForm>) -> Response {
    if !ws.is_owner() {
        return owner_only(&ws).await;
    }
    let user_id = form.user_id.trim().to_owned();
    let mut errors = FormErrors::default();
    if user_id.is_empty() {
        errors.add("user_id", Message::new("members-error-id-required"));
    } else if !is_snowflake(&user_id) {
        errors.add("user_id", Message::new("members-error-id-format"));
    } else {
        // The person bound to this Discord id, created (bound only to it)
        // when the user has never signed in (tenant-management).
        let person = match ws
            .app
            .store()
            .accounts()
            .ensure_person_for_discord(&user_id, ws.app.now())
            .await
        {
            Ok(p) => p,
            Err(e) => return ws.internal_error(&e).await,
        };
        match ws
            .store()
            .add_member(person.as_str(), TenantRole::Admin)
            .await
        {
            Ok(_) => {
                tracing::info!(tenant = %ws.tenant.id, member = %person, "console member added");
                ws.record(member_event(
                    &ws,
                    SecurityEventKind::MemberAdded,
                    person.as_str(),
                    Some(TenantRole::Admin),
                ));
                return ws
                    .redirect_with(
                        "/members",
                        Flash::success(Message::new("members-flash-added")),
                    )
                    .await;
            }
            Err(StoreError::Conflict(_)) => {
                errors.add("user_id", Message::new("members-error-already-member"));
            }
            Err(e) => return ws.internal_error(&e).await,
        }
    }
    render_page(&ws, StatusCode::UNPROCESSABLE_ENTITY, errors, user_id).await
}

async fn find_member(ws: &Ws, user: &str) -> Result<Option<Member>, StoreError> {
    if !is_person_id(user) {
        return Ok(None);
    }
    ws.store().member(user).await
}

async fn display_name(ws: &Ws, user: &str) -> String {
    ws.app
        .person_name(user)
        .await
        .unwrap_or_else(|| user.to_owned())
}

#[derive(Deserialize)]
pub(crate) struct RoleForm {
    #[serde(default)]
    role: String,
}

/// `POST /console/w/{ws}/members/{user}/role` (owner only).
pub(crate) async fn set_role(
    ws: Ws,
    Path((_, user)): Path<(String, String)>,
    axum::Form(form): axum::Form<RoleForm>,
) -> Response {
    if !ws.is_owner() {
        return owner_only(&ws).await;
    }
    match find_member(&ws, &user).await {
        Ok(Some(_)) => {}
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    }
    let role = match form.role.as_str() {
        "owner" => TenantRole::Owner,
        "admin" => TenantRole::Admin,
        _ => return ws.not_found().await,
    };
    match ws.store().set_member_role(&user, role).await {
        Ok(true) => {
            ws.record(member_event(
                &ws,
                SecurityEventKind::MemberRoleChanged,
                &user,
                Some(role),
            ));
            let tr = ws.tr();
            let role_label = tr.t(match role {
                TenantRole::Owner => "members-role-owner",
                TenantRole::Admin => "members-role-admin",
            });
            let name = display_name(&ws, &user).await;
            tracing::info!(tenant = %ws.tenant.id, member = %user, role = %role, "console member role changed");
            ws.redirect_with(
                "/members",
                Flash::success(
                    Message::new("members-flash-role-changed")
                        .text("name", name)
                        .text("role", role_label),
                ),
            )
            .await
        }
        Ok(false) => ws.not_found().await,
        Err(StoreError::LastOwner) => {
            let mut errors = FormErrors::default();
            errors.add(
                &format!("role-{user}"),
                Message::new("members-error-last-owner"),
            );
            render_page(&ws, StatusCode::UNPROCESSABLE_ENTITY, errors, String::new()).await
        }
        Err(StoreError::PayingMember) => {
            let mut errors = FormErrors::default();
            errors.add(&format!("role-{user}"), Message::new("members-error-payer"));
            render_page(&ws, StatusCode::UNPROCESSABLE_ENTITY, errors, String::new()).await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Template)]
#[template(path = "console/member_remove.html")]
pub struct RemovePage {
    pub shell: Shell,
    pub ws_url: String,
    pub user_id: String,
    pub name: String,
    pub is_self: bool,
    pub last_owner: bool,
    pub errors: FormErrors,
}

async fn remove_view(ws: &Ws, user: &str, status: StatusCode, errors: FormErrors) -> Response {
    let member = match find_member(ws, user).await {
        Ok(Some(m)) => m,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let owners = match ws.store().members().await {
        Ok(ms) => ms.iter().filter(|m| m.role == TenantRole::Owner).count(),
        Err(e) => return ws.internal_error(&e).await,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("members", &st).await;
    render(
        status,
        &RemovePage {
            shell,
            ws_url: ws.url(""),
            name: display_name(ws, user).await,
            is_self: member.user_id == ws.session.user_id,
            last_owner: member.role == TenantRole::Owner && owners == 1,
            user_id: member.user_id,
            errors,
        },
    )
}

/// `GET /console/w/{ws}/members/{user}/remove`: confirmation (owner only).
pub(crate) async fn remove_page(ws: Ws, Path((_, user)): Path<(String, String)>) -> Response {
    if !ws.is_owner() {
        return owner_only(&ws).await;
    }
    remove_view(&ws, &user, StatusCode::OK, FormErrors::default()).await
}

/// `POST /console/w/{ws}/members/{user}/remove` (owner only).
pub(crate) async fn remove(ws: Ws, Path((_, user)): Path<(String, String)>) -> Response {
    if !ws.is_owner() {
        return owner_only(&ws).await;
    }
    match find_member(&ws, &user).await {
        Ok(Some(_)) => {}
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    }
    let name = display_name(&ws, &user).await;
    match ws.store().remove_member(&user).await {
        Ok(true) => {
            tracing::info!(tenant = %ws.tenant.id, member = %user, "console member removed");
            ws.record(member_event(
                &ws,
                SecurityEventKind::MemberRemoved,
                &user,
                None,
            ));
            let flash = Flash::success(Message::new("members-flash-removed").text("name", name));
            if user == ws.session.user_id {
                // Removed themselves: no access to this workspace any more.
                view::set_flash(&ws.app, &ws.session, &flash).await;
                Redirect::to("/console").into_response()
            } else {
                ws.redirect_with("/members", flash).await
            }
        }
        Ok(false) => ws.not_found().await,
        Err(StoreError::LastOwner) => {
            let mut errors = FormErrors::default();
            errors.add("remove", Message::new("members-error-last-owner"));
            remove_view(&ws, &user, StatusCode::UNPROCESSABLE_ENTITY, errors).await
        }
        Err(StoreError::PayingMember) => {
            let mut errors = FormErrors::default();
            errors.add("remove", Message::new("members-error-payer"));
            remove_view(&ws, &user, StatusCode::UNPROCESSABLE_ENTITY, errors).await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}
