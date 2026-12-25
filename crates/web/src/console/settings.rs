//! Workspace settings (`docs/console-ux.md` §7.12): owners rename the
//! workspace; everyone sees the id, creation date and the limits set by the
//! operator. Deleting the workspace (§7.13) is linked from the danger zone
//! and implemented with the other stage B pages.

use agents_store::{KeyProvider, KeyStatus, ModelKeyInfo, NewModelKey, SecretString};
use askama::Template;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::view::{self, Flash, FormErrors, Shell, render};
use super::workspace::Ws;
use super::workspaces::{WORKSPACE_NAME_MAX, validate_workspace_name};
use super::{KeyValidation, Message};

#[derive(Template)]
#[template(path = "console/settings.html")]
pub struct SettingsPage {
    pub shell: Shell,
    pub ws_url: String,
    pub owner: bool,
    pub errors: FormErrors,
    pub name: String,
    pub max: usize,
    pub ws_id: String,
    pub created: String,
    pub quota: String,
    pub concurrency: u32,
    /// Display name of the person whose billing account pays.
    pub payer_name: String,
    /// The signed-in user pays for this workspace.
    pub is_payer: bool,
    /// The signed-in owner may take over paying.
    pub can_take_over: bool,
    /// The paying account pays for other workspaces too.
    pub shared: bool,
    pub keys: Vec<KeyRowView>,
    /// Name of the default agent, if one is set.
    pub default_agent: Option<String>,
    /// Slug of the agent to preselect in the owner's select (empty: none).
    pub dm_selected: String,
    /// `(slug, label)` of every agent of the workspace, for the select.
    pub dm_options: Vec<(String, String)>,
    /// The workspace time zone, if set (workspace-timezone D6).
    pub timezone: Option<String>,
    /// The signed-in member may change the time zone (owners and admins;
    /// timezone-admin-editable D2).
    pub can_edit_timezone: bool,
    /// Every IANA zone, for the select.
    pub timezones: Vec<&'static str>,
}

/// One provider's row in the "model API keys" section. Never holds the key.
pub struct KeyRowView {
    /// URL segment and form field suffix (`anthropic` / `openai`).
    pub slug: &'static str,
    pub name: String,
    pub registered: bool,
    pub hint: String,
    pub by: String,
    pub at: String,
    pub valid: bool,
    pub reason: Option<String>,
}

pub(crate) fn provider_name(p: KeyProvider) -> &'static str {
    match p {
        KeyProvider::Anthropic => "Anthropic",
        KeyProvider::OpenAi => "OpenAI",
    }
}

async fn display_name(ws: &Ws, user: &str) -> String {
    ws.app
        .person_name(user)
        .await
        .unwrap_or_else(|| user.to_owned())
}

async fn key_rows(ws: &Ws) -> Result<Vec<KeyRowView>, agents_store::StoreError> {
    let infos = ws.store().model_keys().await?;
    let mut rows = Vec::new();
    for provider in KeyProvider::ALL {
        let info: Option<&ModelKeyInfo> = infos.iter().find(|k| k.provider == provider);
        let mut row = KeyRowView {
            slug: provider.as_str(),
            name: provider_name(provider).to_owned(),
            registered: info.is_some(),
            hint: String::new(),
            by: String::new(),
            at: String::new(),
            valid: true,
            reason: None,
        };
        if let Some(k) = info {
            row.hint = k.hint.clone();
            row.by = display_name(ws, &k.created_by).await;
            row.at = k.updated_at.format("%Y-%m-%d %H:%M UTC").to_string();
            row.valid = k.status == KeyStatus::Valid;
            row.reason = k.status_reason.clone();
        }
        rows.push(row);
    }
    Ok(rows)
}

/// The default agent's name and slug plus the select's options.
async fn dm_view(
    ws: &Ws,
) -> Result<(Option<String>, String, Vec<(String, String)>), agents_store::StoreError> {
    let current = ws.store().default_agent().await?;
    let tr = ws.tr();
    let mut agents = ws.app.deps.directory.list(ws.tenant.id);
    agents.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    let chosen = current.and_then(|k| agents.iter().find(|a| a.key == k));
    let name = chosen.map(|a| a.name.clone());
    let selected = chosen.map(|a| a.id.to_string()).unwrap_or_default();
    let options = agents
        .iter()
        .map(|a| {
            let label = if a.disabled {
                tr.t1("settings-dm-option-disabled", "name", a.name.as_str())
            } else {
                a.name.clone()
            };
            (a.id.to_string(), label)
        })
        .collect();
    Ok((name, selected, options))
}

/// The workspace's paying account as the settings page shows it.
struct BillingView {
    quota: Option<u64>,
    concurrency: Option<u32>,
    payer_name: String,
    is_payer: bool,
    shared: bool,
}

async fn billing_view(ws: &Ws) -> Result<BillingView, agents_store::StoreError> {
    let store = ws.app.store();
    let Some(payer) = store.billing().payer(ws.tenant.id).await? else {
        return Ok(BillingView {
            quota: None,
            concurrency: None,
            payer_name: String::new(),
            is_payer: false,
            shared: false,
        });
    };
    let owner = agents_store::PersonId::from_stored(payer.account.owner_person_id.clone());
    let payer_name = store
        .accounts()
        .person(&owner)
        .await?
        .map(|p| p.display_name)
        .unwrap_or_default();
    let shared = store.billing().tenants_of(payer.account.id).await?.len() > 1;
    Ok(BillingView {
        quota: payer.account.monthly_quota_micros,
        concurrency: payer.account.max_concurrent_runs,
        payer_name,
        is_payer: payer.account.owner_person_id == ws.session.user_id,
        shared,
    })
}

async fn render_page(ws: &Ws, status: StatusCode, errors: FormErrors, name: String) -> Response {
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let defaults = &ws.app.deps.tenants;
    let keys = match key_rows(ws).await {
        Ok(k) => k,
        Err(e) => return ws.internal_error(&e).await,
    };
    let (default_agent, dm_selected, dm_options) = match dm_view(ws).await {
        Ok(v) => v,
        Err(e) => return ws.internal_error(&e).await,
    };
    let billing = match billing_view(ws).await {
        Ok(b) => b,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("settings", &st).await;
    render(
        status,
        &SettingsPage {
            default_agent,
            dm_selected,
            dm_options,
            shell,
            ws_url: ws.url(""),
            owner: ws.is_owner(),
            errors,
            name,
            max: WORKSPACE_NAME_MAX,
            ws_id: ws.tenant.id.to_string(),
            created: view::date(ws.tenant.created_at),
            quota: view::usd(
                billing
                    .quota
                    .unwrap_or_else(|| super::workspace::default_quota(defaults)),
            ),
            keys,
            concurrency: billing
                .concurrency
                .unwrap_or(defaults.default_max_concurrent_runs),
            can_take_over: ws.is_owner() && !billing.is_payer,
            payer_name: billing.payer_name,
            is_payer: billing.is_payer,
            shared: billing.shared,
            timezone: ws.tenant.timezone.clone(),
            can_edit_timezone: true,
            timezones: chrono_tz::TZ_VARIANTS.iter().map(|t| t.name()).collect(),
        },
    )
}

/// `GET /console/w/{ws}/settings`.
pub(crate) async fn page(ws: Ws) -> Response {
    let name = ws.tenant.name.clone();
    render_page(&ws, StatusCode::OK, FormErrors::default(), name).await
}

#[derive(Deserialize)]
pub(crate) struct SettingsForm {
    #[serde(default)]
    name: String,
}

/// `POST /console/w/{ws}/settings`: rename (owner only).
pub(crate) async fn save(ws: Ws, axum::Form(form): axum::Form<SettingsForm>) -> Response {
    if !ws.is_owner() {
        let mut errors = FormErrors::default();
        errors.add("ws-name", Message::new("common-error-owner-only"));
        let name = ws.tenant.name.clone();
        return render_page(&ws, StatusCode::FORBIDDEN, errors, name).await;
    }
    let mut errors = FormErrors::default();
    let name = validate_workspace_name(&form.name, "ws-name", &mut errors);
    if !errors.is_empty() {
        return render_page(&ws, StatusCode::UNPROCESSABLE_ENTITY, errors, name).await;
    }
    match ws.store().rename(&name).await {
        Ok(true) => {
            ws.redirect_with(
                "/settings",
                Flash::success(Message::new("settings-flash-saved")),
            )
            .await
        }
        Ok(false) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Deserialize)]
pub(crate) struct DmAgentForm {
    /// Agent slug; empty clears the setting.
    #[serde(default)]
    agent: String,
}

/// `POST /console/w/{ws}/settings/default-agent`: sets or clears the agent that
/// answers the owners' direct messages (owner only).
pub(crate) async fn save_default_agent(
    ws: Ws,
    axum::Form(form): axum::Form<DmAgentForm>,
) -> Response {
    if !ws.is_owner() {
        let mut errors = FormErrors::default();
        errors.add("default-agent", Message::new("common-error-owner-only"));
        let name = ws.tenant.name.clone();
        return render_page(&ws, StatusCode::FORBIDDEN, errors, name).await;
    }
    let slug = form.agent.trim();
    let target = if slug.is_empty() {
        None
    } else {
        match super::agents::find(&ws, slug) {
            Some(a) => Some(a.key),
            None => {
                return ws
                    .redirect_with(
                        "/settings#default-agent",
                        Flash::danger(Message::new("settings-dm-flash-unknown")),
                    )
                    .await;
            }
        }
    };
    match ws.store().set_default_agent(target).await {
        Ok(()) => {
            tracing::info!(tenant = %ws.tenant.id, "console set default agent");
            let key = if target.is_some() {
                "settings-dm-flash-saved"
            } else {
                "settings-dm-flash-cleared"
            };
            ws.redirect_with("/settings#default-agent", Flash::success(Message::new(key)))
                .await
        }
        Err(agents_store::StoreError::NotFound(_)) => {
            ws.redirect_with(
                "/settings#default-agent",
                Flash::danger(Message::new("settings-dm-flash-unknown")),
            )
            .await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Deserialize)]
pub(crate) struct TimezoneForm {
    /// IANA name; empty clears the setting.
    #[serde(default)]
    timezone: String,
}

/// `POST /console/w/{ws}/settings/timezone`: sets or clears the workspace
/// time zone (any member: owners and admins; timezone-admin-editable D1).
pub(crate) async fn save_timezone(ws: Ws, axum::Form(form): axum::Form<TimezoneForm>) -> Response {
    let name = ws.tenant.name.clone();
    let raw = form.timezone.trim();
    let target = if raw.is_empty() {
        None
    } else if raw.parse::<chrono_tz::Tz>().is_ok() {
        Some(raw)
    } else {
        let mut errors = FormErrors::default();
        errors.add(
            "timezone",
            Message::new("settings-tz-error-invalid").text("timezone", raw),
        );
        return render_page(&ws, StatusCode::UNPROCESSABLE_ENTITY, errors, name).await;
    };
    match ws.store().set_timezone(target).await {
        Ok(true) => {
            tracing::info!(tenant = %ws.tenant.id, timezone = target.unwrap_or("-"), "console set workspace time zone");
            let key = if target.is_some() {
                "settings-tz-flash-saved"
            } else {
                "settings-tz-flash-cleared"
            };
            ws.redirect_with("/settings#timezone", Flash::success(Message::new(key)))
                .await
        }
        Ok(false) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

// ----- model API keys (tenant-byok-providers design D6) ---------------------

fn parse_provider(raw: &str) -> Option<KeyProvider> {
    KeyProvider::parse(raw)
}

#[derive(Deserialize)]
pub(crate) struct KeyForm {
    #[serde(default)]
    key: String,
}

/// `POST /console/w/{ws}/settings/model-keys/{provider}`: validates with the
/// provider, then registers or replaces the key. The key is only read from
/// the form: never echoed, logged or put in a flash message.
pub(crate) async fn save_key(
    ws: Ws,
    Path((_, provider)): Path<(String, String)>,
    axum::Form(form): axum::Form<KeyForm>,
) -> Response {
    let Some(provider) = parse_provider(&provider) else {
        return ws.not_found().await;
    };
    let field = format!("key-{}", provider.as_str());
    let key = form.key.trim();
    let mut errors = FormErrors::default();
    if key.is_empty() {
        errors.add(&field, Message::new("settings-key-error-required"));
    } else {
        match ws.app.deps.key_validator.validate(provider, key).await {
            KeyValidation::Valid => {}
            KeyValidation::Invalid(reason) => {
                errors.add(
                    &field,
                    Message::new("settings-key-error-invalid")
                        .text("provider", provider_name(provider))
                        .text("reason", safe_reason(&reason, key)),
                );
            }
            KeyValidation::Unavailable(reason) => {
                errors.add(
                    &field,
                    Message::new("settings-key-error-unavailable")
                        .text("provider", provider_name(provider))
                        .text("reason", safe_reason(&reason, key)),
                );
            }
        }
    }
    if !errors.is_empty() {
        let name = ws.tenant.name.clone();
        return render_page(&ws, StatusCode::UNPROCESSABLE_ENTITY, errors, name).await;
    }
    let new = NewModelKey {
        provider,
        key: SecretString::new(key.to_owned()),
        created_by: ws.session.user_id.clone(),
    };
    match ws
        .store()
        .set_model_key(&ws.app.deps.master_key, &new)
        .await
    {
        Ok(_) => {
            tracing::info!(tenant = %ws.tenant.id, provider = provider.as_str(), "console registered model key");
            ws.redirect_with(
                "/settings#model-keys",
                Flash::success(
                    Message::new("settings-key-flash-saved")
                        .text("provider", provider_name(provider)),
                ),
            )
            .await
        }
        Err(agents_store::StoreError::NotFound(_)) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

/// A validator reason with any copy of the key removed (defense in depth).
fn safe_reason(reason: &str, key: &str) -> String {
    reason.replace(key, "…")
}

#[derive(Template)]
#[template(path = "console/model_key_remove.html")]
pub struct KeyRemovePage {
    pub shell: Shell,
    pub ws_url: String,
    pub slug: &'static str,
    pub name: String,
    pub hint: String,
    /// Agents that switch to the platform model afterwards.
    pub affected: Vec<(String, String)>,
}

/// Names and IDs of the enabled agents that run with `provider`'s key:
/// their model is of its family. Without the key they run on the platform
/// model and count toward the quota (platform-fixed-model D5).
fn affected_agents(ws: &Ws, provider: KeyProvider) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = ws
        .app
        .deps
        .directory
        .list(ws.tenant.id)
        .into_iter()
        .filter(|a| !a.disabled)
        .filter(|a| {
            ws.app
                .deps
                .models
                .iter()
                .any(|m| m.id == a.model && m.family.key_provider() == provider)
        })
        .map(|a| (a.name.clone(), a.id.to_string()))
        .collect();
    out.sort();
    out
}

/// `GET /console/w/{ws}/settings/model-keys/{provider}/remove`: confirmation,
/// listing the agents that would switch to the platform model.
pub(crate) async fn remove_key_page(
    ws: Ws,
    Path((_, provider)): Path<(String, String)>,
) -> Response {
    let Some(provider) = parse_provider(&provider) else {
        return ws.not_found().await;
    };
    let info = match ws.store().model_key(provider).await {
        Ok(Some(i)) => i,
        Ok(None) => return Redirect::to(&ws.url("/settings#model-keys")).into_response(),
        Err(e) => return ws.internal_error(&e).await,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("settings", &st).await;
    render(
        StatusCode::OK,
        &KeyRemovePage {
            shell,
            ws_url: ws.url(""),
            slug: provider.as_str(),
            name: provider_name(provider).to_owned(),
            hint: info.hint,
            affected: affected_agents(&ws, provider),
        },
    )
}

/// `POST /console/w/{ws}/settings/model-keys/{provider}/remove`.
pub(crate) async fn remove_key(ws: Ws, Path((_, provider)): Path<(String, String)>) -> Response {
    let Some(provider) = parse_provider(&provider) else {
        return ws.not_found().await;
    };
    match ws.store().remove_model_key(provider).await {
        Ok(true) => {
            tracing::info!(tenant = %ws.tenant.id, provider = provider.as_str(), "console removed model key");
            ws.redirect_with(
                "/settings#model-keys",
                Flash::success(
                    Message::new("settings-key-flash-removed")
                        .text("provider", provider_name(provider)),
                ),
            )
            .await
        }
        Ok(false) => Redirect::to(&ws.url("/settings#model-keys")).into_response(),
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Deserialize)]
pub(crate) struct TakeOverForm {
    #[serde(default)]
    confirm: String,
}

/// `POST /console/w/{ws}/settings/payer`: the signed-in owner takes over
/// paying for the workspace with their own billing account
/// (billing-accounts "更換付費者"). Requires the confirmation checkbox.
pub(crate) async fn take_over_payment(
    ws: Ws,
    axum::Form(form): axum::Form<TakeOverForm>,
) -> Response {
    if !ws.is_owner() {
        let mut errors = FormErrors::default();
        errors.add("payer", Message::new("common-error-owner-only"));
        let name = ws.tenant.name.clone();
        return render_page(&ws, StatusCode::FORBIDDEN, errors, name).await;
    }
    if form.confirm != "yes" {
        let mut errors = FormErrors::default();
        errors.add("payer", Message::new("settings-payer-error-confirm"));
        let name = ws.tenant.name.clone();
        return render_page(&ws, StatusCode::UNPROCESSABLE_ENTITY, errors, name).await;
    }
    let person = agents_store::PersonId::from_stored(ws.session.user_id.clone());
    match ws
        .app
        .store()
        .billing()
        .take_over_payment(ws.tenant.id, &person)
        .await
    {
        Ok(Ok(account)) => {
            tracing::info!(tenant = %ws.tenant.id, account = %account, "console payer changed");
            ws.redirect_with(
                "/settings#limits-h",
                Flash::success(Message::new("settings-payer-flash-taken")),
            )
            .await
        }
        Ok(Err(_)) => {
            let mut errors = FormErrors::default();
            errors.add("payer", Message::new("common-error-owner-only"));
            let name = ws.tenant.name.clone();
            render_page(&ws, StatusCode::FORBIDDEN, errors, name).await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}
