//! Servers & roles page (`docs/console-ux.md` §7.9): the servers (guilds)
//! the bot may respond in, compared with the servers the bot is actually in
//! (from the supervisor's guild set), and the Discord roles allowed to run
//! admin commands.
//!
//! In `shared` mode (shared-discord-bot D9) the page lists the servers
//! claimed on the platform shared bot instead, with the "Join Discord"
//! button (or the capacity notice) and a release confirmation; there is no
//! guild-id form and posting one is refused with 400.

use std::collections::HashMap;

use agents_store::{AdminRole, SecurityEventKind};
use askama::Template;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;

use super::bot::invite_url;
use super::members::is_snowflake;
use super::view::{self, Flash, FormErrors, Shell, render};
use super::workspace::{SharedState, Ws, WsStatus};
use super::{ConsoleEvent, Message};

/// Most allowed servers per workspace (design D13).
pub const MAX_SERVERS: usize = 20;

pub struct AllowedRow {
    pub id: String,
    pub name: Option<String>,
    pub present: bool,
    /// Invite link preselecting this server (bot registered but absent).
    pub invite: Option<String>,
}

pub struct GuildRow {
    pub id: String,
    pub name: String,
}

pub struct RoleRow {
    pub role_id: String,
    pub server: String,
}

#[derive(Template)]
#[template(path = "console/servers.html")]
pub struct ServersPage {
    pub shell: Shell,
    pub ws_url: String,
    pub allowed: Vec<AllowedRow>,
    pub unallowed: Vec<GuildRow>,
    pub roles: Vec<RoleRow>,
    /// Allowed servers for the role form's server select (id, label).
    pub role_servers: Vec<(String, String)>,
    pub errors: FormErrors,
    pub guild_value: String,
    pub role_value: String,
    pub role_guild_value: String,
}

/// A server claimed on the shared bot.
pub struct ClaimRow {
    pub id: String,
    pub name: String,
    /// The shared bot is currently in the server.
    pub present: bool,
    pub claimed_at: String,
}

#[derive(Template)]
#[template(path = "console/servers_shared.html")]
pub struct SharedServersPage {
    pub shell: Shell,
    pub ws_url: String,
    pub claims: Vec<ClaimRow>,
    /// No free capacity: the page offers the own bot instead.
    pub capacity_full: bool,
    pub roles: Vec<RoleRow>,
    pub role_servers: Vec<(String, String)>,
    pub errors: FormErrors,
    pub role_value: String,
    pub role_guild_value: String,
}

async fn render_shared(
    ws: &Ws,
    st: WsStatus,
    shared: &SharedState,
    status: StatusCode,
    errors: FormErrors,
    kept: Kept,
) -> Response {
    let roles = match ws.store().admin_roles().await {
        Ok(r) => r,
        Err(e) => return ws.internal_error(&e).await,
    };
    let tr = ws.tr();
    let server_name = |id: &str| {
        shared
            .claims
            .iter()
            .find(|c| c.guild_id == id)
            .map_or_else(|| tr.t("servers-name-unknown"), |c| c.guild_name.clone())
    };
    let roles = roles
        .iter()
        .map(|r| RoleRow {
            role_id: r.role_id.clone(),
            server: server_name(&r.guild_id),
        })
        .collect();
    let role_servers = shared
        .claims
        .iter()
        .map(|c| {
            (
                c.guild_id.clone(),
                format!("{} ({})", c.guild_name, c.guild_id),
            )
        })
        .collect();
    let claims = shared
        .claims
        .iter()
        .map(|c| ClaimRow {
            id: c.guild_id.clone(),
            name: c.guild_name.clone(),
            present: shared.present(&c.guild_id),
            claimed_at: view::date(c.claimed_at),
        })
        .collect();
    let shell = ws.shell("servers", &st).await;
    render(
        status,
        &SharedServersPage {
            shell,
            ws_url: ws.url(""),
            claims,
            capacity_full: shared.capacity_full,
            roles,
            role_servers,
            errors,
            role_value: kept.role,
            role_guild_value: kept.role_guild,
        },
    )
}

/// Values kept in the forms after a validation error.
#[derive(Default)]
struct Kept {
    guild: String,
    role: String,
    role_guild: String,
}

async fn render_page(ws: &Ws, status: StatusCode, errors: FormErrors, kept: Kept) -> Response {
    let tr = ws.tr();
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    if let Some(shared) = st.shared.clone() {
        return render_shared(ws, st, &shared, status, errors, kept).await;
    }
    let roles = match ws.store().admin_roles().await {
        Ok(r) => r,
        Err(e) => return ws.internal_error(&e).await,
    };
    let live = ws.app.deps.bot_status.status(ws.tenant.id);
    let names: HashMap<&str, &str> = live
        .guilds
        .iter()
        .map(|g| (g.id.as_str(), g.name.as_str()))
        .collect();
    let app_id = st.bot_info.as_ref().map(|b| b.application_id.clone());
    let allowed: Vec<AllowedRow> = st
        .allowed_guilds
        .iter()
        .map(|id| {
            let present = names.contains_key(id.as_str());
            AllowedRow {
                name: names.get(id.as_str()).map(|n| (*n).to_owned()),
                present,
                invite: (!present)
                    .then(|| app_id.as_deref().map(|a| invite_url(a, Some(id))))
                    .flatten(),
                id: id.clone(),
            }
        })
        .collect();
    let unallowed = live
        .guilds
        .iter()
        .filter(|g| !st.allowed_guilds.contains(&g.id))
        .map(|g| GuildRow {
            id: g.id.clone(),
            name: g.name.clone(),
        })
        .collect();
    let server_name = |id: &str| {
        names
            .get(id)
            .map_or_else(|| tr.t("servers-name-unknown"), |n| (*n).to_owned())
    };
    let roles = roles
        .iter()
        .map(|r| RoleRow {
            role_id: r.role_id.clone(),
            server: server_name(&r.guild_id),
        })
        .collect();
    let role_servers = st
        .allowed_guilds
        .iter()
        .map(|id| (id.clone(), format!("{} ({id})", server_name(id))))
        .collect();
    let shell = ws.shell("servers", &st).await;
    render(
        status,
        &ServersPage {
            shell,
            ws_url: ws.url(""),
            allowed,
            unallowed,
            roles,
            role_servers,
            errors,
            guild_value: kept.guild,
            role_value: kept.role,
            role_guild_value: kept.role_guild,
        },
    )
}

/// `GET /console/w/{ws}/servers`.
pub(crate) async fn page(ws: Ws) -> Response {
    render_page(&ws, StatusCode::OK, FormErrors::default(), Kept::default()).await
}

#[derive(Deserialize)]
pub(crate) struct GuildForm {
    #[serde(default)]
    guild_id: String,
}

/// The workspace's shared bot state, if it is shown in `shared` mode.
async fn shared_of(ws: &Ws) -> Result<Option<SharedState>, agents_store::StoreError> {
    super::workspace::shared_state(&ws.app, ws.tenant.id).await
}

/// `POST /console/w/{ws}/servers`: allow a server. Refused with 400 in
/// `shared` mode: servers are added with the one-click install only.
pub(crate) async fn add(ws: Ws, axum::Form(form): axum::Form<GuildForm>) -> Response {
    let guild = form.guild_id.trim().to_owned();
    let mut errors = FormErrors::default();
    match shared_of(&ws).await {
        Ok(Some(_)) => {
            tracing::info!(tenant = %ws.tenant.id, "guild-id form refused in shared mode");
            errors.add("guild_id", Message::new("servers-error-shared-mode"));
            return render_page(&ws, StatusCode::BAD_REQUEST, errors, Kept::default()).await;
        }
        Ok(None) => {}
        Err(e) => return ws.internal_error(&e).await,
    }
    if guild.is_empty() {
        errors.add("guild_id", Message::new("servers-error-id-required"));
    } else if !is_snowflake(&guild) {
        errors.add("guild_id", Message::new("servers-error-id-format"));
    } else {
        let current = match ws.store().guilds().await {
            Ok(g) => g,
            Err(e) => return ws.internal_error(&e).await,
        };
        if current.contains(&guild) {
            errors.add("guild_id", Message::new("servers-error-id-duplicate"));
        } else if current.len() >= MAX_SERVERS {
            errors.add(
                "guild_id",
                Message::new("servers-error-limit").num("max", MAX_SERVERS as i64),
            );
        }
    }
    if !errors.is_empty() {
        let kept = Kept {
            guild,
            ..Kept::default()
        };
        return render_page(&ws, StatusCode::UNPROCESSABLE_ENTITY, errors, kept).await;
    }
    match ws.store().allow_guild(&guild).await {
        Ok(added) => {
            ws.app.emit(ConsoleEvent::GuildsChanged(ws.tenant.id)).await;
            tracing::info!(tenant = %ws.tenant.id, guild = %guild, "console allowed server");
            if added {
                ws.record(
                    ws.event(SecurityEventKind::GuildAdded)
                        .subject(guild.clone()),
                );
            }
            ws.redirect_with(
                "/servers",
                Flash::success(Message::new("servers-flash-added")),
            )
            .await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Template)]
#[template(path = "console/server_remove.html")]
pub struct RemovePage {
    pub shell: Shell,
    pub ws_url: String,
    pub id: String,
    pub name: String,
}

#[derive(Template)]
#[template(path = "console/server_release.html")]
pub struct ReleasePage {
    pub shell: Shell,
    pub ws_url: String,
    pub id: String,
    pub name: String,
}

/// Whether `guild` is one the bot serves for the workspace: a claim in
/// `shared` mode, an allowed server otherwise.
async fn is_allowed(ws: &Ws, guild: &str) -> Result<bool, agents_store::StoreError> {
    if !is_snowflake(guild) {
        return Ok(false);
    }
    if let Some(shared) = shared_of(ws).await? {
        return Ok(shared.claimed(guild));
    }
    ws.store().is_guild_allowed(guild).await
}

/// `GET .../servers/{guild}/remove` in `shared` mode: release confirmation.
async fn release_page(ws: &Ws, shared: &SharedState, guild: &str) -> Response {
    let Some(claim) = shared.claims.iter().find(|c| c.guild_id == guild) else {
        return ws.not_found().await;
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("servers", &st).await;
    render(
        StatusCode::OK,
        &ReleasePage {
            shell,
            ws_url: ws.url(""),
            id: claim.guild_id.clone(),
            name: claim.guild_name.clone(),
        },
    )
}

/// `POST .../servers/{guild}/remove` in `shared` mode: releases the claim.
/// The supervisor then removes the guild's commands and the shared bot
/// leaves it (design D5).
async fn release(ws: &Ws, shared: &SharedState, guild: &str) -> Response {
    if !shared.claimed(guild) {
        return ws.not_found().await;
    }
    match ws.store().release_guild(guild).await {
        Ok(released) => {
            ws.app
                .emit(ConsoleEvent::SharedGuildsChanged(ws.tenant.id))
                .await;
            tracing::info!(tenant = %ws.tenant.id, guild = %guild, "console released shared bot server");
            if released {
                ws.record(
                    ws.event(SecurityEventKind::GuildRemoved)
                        .subject(guild.to_owned()),
                );
            }
            ws.redirect_with(
                "/servers",
                Flash::success(Message::new("servers-flash-released")),
            )
            .await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}

/// `GET /console/w/{ws}/servers/{guild}/remove`: confirmation.
pub(crate) async fn remove_page(ws: Ws, Path((_, guild)): Path<(String, String)>) -> Response {
    match shared_of(&ws).await {
        Ok(Some(shared)) => return release_page(&ws, &shared, &guild).await,
        Ok(None) => {}
        Err(e) => return ws.internal_error(&e).await,
    }
    match is_allowed(&ws, &guild).await {
        Ok(true) => {}
        Ok(false) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    }
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let tr = ws.tr();
    let name = ws
        .app
        .deps
        .bot_status
        .status(ws.tenant.id)
        .guilds
        .into_iter()
        .find(|g| g.id == guild)
        .map_or_else(|| tr.t("servers-name-unknown"), |g| g.name);
    let shell = ws.shell("servers", &st).await;
    render(
        StatusCode::OK,
        &RemovePage {
            shell,
            ws_url: ws.url(""),
            id: guild,
            name,
        },
    )
}

/// `POST /console/w/{ws}/servers/{guild}/remove`.
pub(crate) async fn remove(ws: Ws, Path((_, guild)): Path<(String, String)>) -> Response {
    match shared_of(&ws).await {
        Ok(Some(shared)) => return release(&ws, &shared, &guild).await,
        Ok(None) => {}
        Err(e) => return ws.internal_error(&e).await,
    }
    match is_allowed(&ws, &guild).await {
        Ok(true) => {}
        Ok(false) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    }
    match ws.store().disallow_guild(&guild).await {
        Ok(removed) => {
            ws.app.emit(ConsoleEvent::GuildsChanged(ws.tenant.id)).await;
            tracing::info!(tenant = %ws.tenant.id, guild = %guild, "console removed server");
            if removed {
                ws.record(
                    ws.event(SecurityEventKind::GuildRemoved)
                        .subject(guild.clone()),
                );
            }
            ws.redirect_with(
                "/servers",
                Flash::success(Message::new("servers-flash-removed")),
            )
            .await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Deserialize)]
pub(crate) struct RoleForm {
    #[serde(default)]
    role_id: String,
    #[serde(default)]
    guild_id: String,
}

/// `POST /console/w/{ws}/roles`: add an admin role of an allowed server.
pub(crate) async fn add_role(ws: Ws, axum::Form(form): axum::Form<RoleForm>) -> Response {
    let role = form.role_id.trim().to_owned();
    let guild = form.guild_id.trim().to_owned();
    let mut errors = FormErrors::default();
    let allowed = match is_allowed(&ws, &guild).await {
        Ok(a) => a,
        Err(e) => return ws.internal_error(&e).await,
    };
    if !allowed {
        errors.add("role-guild", Message::new("servers-error-id-required"));
    }
    if role.is_empty() {
        errors.add("role_id", Message::new("roles-error-id-required"));
    } else if !is_snowflake(&role) {
        errors.add("role_id", Message::new("roles-error-id-format"));
    } else {
        match ws.store().admin_roles().await {
            Ok(roles) if roles.iter().any(|r| r.role_id == role) => {
                errors.add("role_id", Message::new("roles-error-id-duplicate"));
            }
            Ok(_) => {}
            Err(e) => return ws.internal_error(&e).await,
        }
    }
    if !errors.is_empty() {
        let kept = Kept {
            role,
            role_guild: guild,
            ..Kept::default()
        };
        return render_page(&ws, StatusCode::UNPROCESSABLE_ENTITY, errors, kept).await;
    }
    match ws.store().add_admin_role(&guild, &role).await {
        Ok(added) => {
            if added {
                ws.record(
                    ws.event(SecurityEventKind::AdminRoleAdded)
                        .subject(format!("{guild}/{role}")),
                );
            }
            ws.redirect_with(
                "/servers",
                Flash::success(Message::new("roles-flash-added")),
            )
            .await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}

/// `POST /console/w/{ws}/roles/{role}/remove` (no confirmation: low risk).
pub(crate) async fn remove_role(ws: Ws, Path((_, role)): Path<(String, String)>) -> Response {
    let roles = match ws.store().admin_roles().await {
        Ok(r) => r,
        Err(e) => return ws.internal_error(&e).await,
    };
    let Some(AdminRole { guild_id, role_id }) = roles.into_iter().find(|r| r.role_id == role)
    else {
        return ws.not_found().await;
    };
    match ws.store().remove_admin_role(&guild_id, &role_id).await {
        Ok(removed) => {
            if removed {
                ws.record(
                    ws.event(SecurityEventKind::AdminRoleRemoved)
                        .subject(format!("{guild_id}/{role_id}")),
                );
            }
            ws.redirect_with(
                "/servers",
                Flash::success(Message::new("roles-flash-removed")),
            )
            .await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}
