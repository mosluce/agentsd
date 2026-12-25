//! Deleting a workspace (`docs/console-ux.md` §7.13): owners only, confirmed
//! by typing the workspace name.
//!
//! Order of operations: mark the tenant `deleting` (every console page and
//! new run now treats it as gone), drop its agents from the directory
//! (cancels runs, removes files), delete its rows in one transaction (usage
//! is kept; the store logs `deleted`) and publish
//! [`TenantEvent::Deleted`], on which the supervisor takes the bot offline.

use agents_tenancy::TenantEvent;
use askama::Template;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::view::{FormErrors, Shell, render, set_flash};
use super::workspace::Ws;
use super::{ConsoleEvent, Message};
use crate::console::view::Flash;

#[derive(Template)]
#[template(path = "console/workspace_delete.html")]
pub struct DeletePage {
    pub shell: Shell,
    pub ws_url: String,
    pub name: String,
    pub owner: bool,
    pub errors: FormErrors,
    pub confirm: String,
}

async fn render_page(ws: &Ws, status: StatusCode, errors: FormErrors, confirm: String) -> Response {
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("settings", &st).await;
    render(
        status,
        &DeletePage {
            shell,
            ws_url: ws.url(""),
            name: ws.tenant.name.clone(),
            owner: ws.is_owner(),
            errors,
            confirm,
        },
    )
}

async fn owner_only(ws: &Ws) -> Response {
    let mut errors = FormErrors::default();
    errors.add("confirm_name", Message::new("common-error-owner-only"));
    render_page(ws, StatusCode::FORBIDDEN, errors, String::new()).await
}

/// `GET /console/w/{ws}/delete` (owner only).
pub(crate) async fn page(ws: Ws) -> Response {
    if !ws.is_owner() {
        return owner_only(&ws).await;
    }
    render_page(&ws, StatusCode::OK, FormErrors::default(), String::new()).await
}

#[derive(Deserialize)]
pub(crate) struct DeleteForm {
    #[serde(default)]
    confirm_name: String,
}

/// `POST /console/w/{ws}/delete` (owner only): the typed name must match
/// exactly (case-sensitive; surrounding spaces ignored).
pub(crate) async fn delete(ws: Ws, axum::Form(form): axum::Form<DeleteForm>) -> Response {
    if !ws.is_owner() {
        return owner_only(&ws).await;
    }
    let name = ws.tenant.name.clone();
    if form.confirm_name.trim() != name.trim() {
        let mut errors = FormErrors::default();
        errors.add(
            "confirm_name",
            Message::new("delete-error-mismatch").text("name", &name),
        );
        return render_page(
            &ws,
            StatusCode::UNPROCESSABLE_ENTITY,
            errors,
            form.confirm_name,
        )
        .await;
    }
    let tenant = ws.tenant.id;
    let operator = ws.app.store().operator();
    if let Err(e) = operator.mark_deleting(tenant).await {
        return ws.internal_error(&e).await;
    }
    let dropped = ws.app.deps.directory.remove_tenant(tenant).await;
    if let Err(e) = ws.app.store().tenant(tenant).delete_tenant().await {
        return ws.internal_error(&e).await;
    }
    ws.app
        .emit(ConsoleEvent::Tenant(TenantEvent::Deleted {
            tenant_id: tenant,
        }))
        .await;
    tracing::info!(tenant = %tenant, agents = dropped.len(), user = %ws.session.user_id, "console deleted workspace");
    set_flash(
        &ws.app,
        &ws.session,
        &Flash::success(Message::new("delete-flash-done").text("name", &name)),
    )
    .await;
    Redirect::to("/console").into_response()
}
