//! LINE page (line-shared-oa; `docs/console-ux.md` §7.16): the workspace's
//! groups on the platform shared LINE official account, and where the
//! signed-in person's LINE 1:1 comes from (their account's LINE identity,
//! bound on the account page since console-line-login).
//!
//! * Group claim codes (admins and owners): shown once on the response of
//!   the generating POST, with the add-friend link and the steps; hidden
//!   behind a capacity notice when the OA holds `max_groups` claims or the
//!   workspace `max_groups_per_tenant`. While a code is shown the page polls
//!   `line/groups.json` (`static/line.js`) and reloads when a group appears.
//! * Claimed groups: bind / change / unbind the agent through the same store
//!   binding API as Discord's `/agent bind` (channel kind `line`, channel key
//!   the group id); only enabled agents of this workspace are accepted.
//!   Release needs a confirmation page and then asks the LINE side to leave.
//! * Group trigger keyword (admins and owners; line-group-keyword-trigger):
//!   the workspace's keyword that, followed by a space, addresses the OA in
//!   its groups instead of a mention; empty goes back to the default `oma`.
//! * LINE 1:1: whether the signed-in person's account has a LINE identity
//!   (the OA's 1:1 then reaches them), with a link to the account page.
//!
//! Every route answers the shared 404 page when the platform runs no LINE
//! OA (`ConsoleDeps::line` is `None`). CSRF and the per-session rate limit
//! of the POSTs are applied by the session layer, as for every console POST.

use std::sync::Arc;

use agents_core::AgentId;
use agents_store::{
    CreatedLineCode, DEFAULT_LINE_KEYWORD, KeywordError, LineCodeKind, LineGroupClaim,
    NewSecurityEvent, SkillEditMode, StoreError,
};
use askama::Template;
use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::view::{self, Flash, FormErrors, Shell, render};
use super::workspace::Ws;
use super::{LineConsole, Message};

/// The LINE channel kind of `channel_bindings` (channel key: group id).
pub const LINE_CHANNEL_KIND: &str = "line";

/// A one-time code as shown once.
pub struct CodeView {
    pub code: String,
    /// "Valid for 10 minutes, until 2026-11-10 09:10 UTC."
    pub expires: String,
}

/// A claimed group.
pub struct GroupRow {
    pub id: String,
    pub name: String,
    pub claimed_at: String,
    /// The bound agent's slug (the select's current value).
    pub agent_slug: String,
    /// Select options: (slug, label); enabled agents, plus the bound agent
    /// when it is disabled.
    pub options: Vec<(String, String)>,
    /// The group's skill edit mode is `auto` (line-group-skill-edit-mode).
    pub auto: bool,
    /// The bound agent has "allow skill changes in chat" off.
    pub chat_edits_off: bool,
}

/// Message id of a skill edit mode's label.
pub fn mode_key(mode: SkillEditMode) -> &'static str {
    match mode {
        SkillEditMode::OwnerOnly => "line-mode-owner-only",
        SkillEditMode::Auto => "line-mode-auto",
    }
}

/// The signed-in person's LINE identity (the OA's 1:1 reaches them).
pub struct IdentityView {
    pub display_name: String,
}

#[derive(Template)]
#[template(path = "console/line.html")]
pub struct LinePage {
    pub shell: Shell,
    pub ws_url: String,
    pub oa_name: String,
    pub add_friend_url: String,
    /// The OA's basic id, searchable in the LINE app (the add-friend link
    /// shows only a QR code in a desktop browser).
    pub basic_id: Option<String>,
    /// The OA holds `max_groups` claims: no new claim code.
    pub capacity_full: bool,
    /// The workspace holds `max_groups_per_tenant` claims.
    pub tenant_full: bool,
    pub max_per_tenant: u32,
    pub claim_code: Option<CodeView>,
    pub groups: Vec<GroupRow>,
    pub owner: bool,
    pub identity: Option<IdentityView>,
    /// The platform offers binding LINE on the account page.
    pub line_login: bool,
    /// The group trigger keyword in effect (the custom one or `oma`).
    pub keyword: String,
    /// Whether `keyword` is the workspace's own (not the default).
    pub keyword_custom: bool,
    /// The keyword input's value: what was submitted on a refused save,
    /// otherwise the custom keyword (empty while on the default).
    pub keyword_input: String,
    pub errors: FormErrors,
}

#[derive(Template)]
#[template(path = "console/line_release.html")]
pub struct ReleasePage {
    pub shell: Shell,
    pub ws_url: String,
    pub id: String,
    pub name: String,
}

#[derive(Template)]
#[template(path = "console/line_skill_edits.html")]
pub struct SkillEditsPage {
    pub shell: Shell,
    pub ws_url: String,
    pub id: String,
    pub name: String,
}

/// What the page shows besides the stored state.
#[derive(Default)]
struct Extra {
    claim_code: Option<CodeView>,
    /// The refused keyword, shown again in the input.
    keyword_input: Option<String>,
    errors: FormErrors,
}

fn line_of(ws: &Ws) -> Option<Arc<dyn LineConsole>> {
    ws.app.deps.line.clone()
}

fn time(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn code_view(ws: &Ws, c: CreatedLineCode) -> CodeView {
    CodeView {
        expires: ws.tr().t1("line-code-expires", "time", time(c.expires_at)),
        code: c.code,
    }
}

/// The workspace's capacity state: (OA full, workspace full, per-tenant max).
async fn capacity(
    ws: &Ws,
    line: &dyn LineConsole,
    claims: usize,
) -> Result<(bool, bool, u32), StoreError> {
    let (max_groups, max_per_tenant) = line.group_limits();
    let total = ws.app.store().operator().line_group_count().await?;
    let tenant_full = u32::try_from(claims).unwrap_or(u32::MAX) >= max_per_tenant;
    Ok((total >= max_groups, tenant_full, max_per_tenant))
}

async fn group_rows(ws: &Ws, claims: &[LineGroupClaim]) -> Result<Vec<GroupRow>, StoreError> {
    let tr = ws.tr();
    let agents = ws.app.deps.directory.list(ws.tenant.id);
    let enabled: Vec<(String, String)> = agents
        .iter()
        .filter(|a| !a.disabled)
        .map(|a| (a.id.to_string(), a.name.clone()))
        .collect();
    let ts = ws.store();
    let mut rows = Vec::with_capacity(claims.len());
    for c in claims {
        let binding = ts.channel_binding(LINE_CHANNEL_KIND, &c.group_id).await?;
        let bound = binding
            .as_ref()
            .and_then(|b| ws.app.deps.directory.get_in(ws.tenant.id, b.agent_key));
        let mut options = enabled.clone();
        let agent_slug = match &bound {
            Some(spec) => {
                if spec.disabled {
                    let label = tr.t1("line-agent-disabled", "name", &spec.name);
                    options.push((spec.id.to_string(), label));
                }
                spec.id.to_string()
            }
            None => String::new(),
        };
        let chat_edits_off = match &bound {
            Some(spec) => ts.chat_skill_edits_enabled(spec.key).await? == Some(false),
            None => false,
        };
        rows.push(GroupRow {
            id: c.group_id.clone(),
            name: c.group_name.clone(),
            claimed_at: view::date(c.claimed_at),
            agent_slug,
            options,
            auto: c.skill_edits == SkillEditMode::Auto,
            chat_edits_off,
        });
    }
    Ok(rows)
}

async fn render_page(
    ws: &Ws,
    line: &dyn LineConsole,
    status: StatusCode,
    extra: Extra,
) -> Response {
    let ts = ws.store();
    let claims = match ts.line_group_claims().await {
        Ok(c) => c,
        Err(e) => return ws.internal_error(&e).await,
    };
    let (capacity_full, tenant_full, max_per_tenant) = match capacity(ws, line, claims.len()).await
    {
        Ok(c) => c,
        Err(e) => return ws.internal_error(&e).await,
    };
    let groups = match group_rows(ws, &claims).await {
        Ok(g) => g,
        Err(e) => return ws.internal_error(&e).await,
    };
    let custom = match ts.line_trigger_keyword().await {
        Ok(k) => k,
        Err(e) => return ws.internal_error(&e).await,
    };
    let keyword_custom = custom.is_some();
    let keyword_input = extra
        .keyword_input
        .unwrap_or_else(|| custom.clone().unwrap_or_default());
    let keyword = custom.unwrap_or_else(|| DEFAULT_LINE_KEYWORD.to_owned());
    let owner = ws.is_owner();
    let identity = match ws
        .app
        .store()
        .accounts()
        .identity_of(
            &agents_store::PersonId::from_stored(ws.session.user_id.as_str()),
            agents_store::IdentityKind::Line,
        )
        .await
    {
        Ok(i) => i.map(|i| IdentityView {
            display_name: i.display_name,
        }),
        Err(e) => return ws.internal_error(&e).await,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("line", &st).await;
    render(
        status,
        &LinePage {
            shell,
            ws_url: ws.url(""),
            oa_name: line.oa_name(),
            add_friend_url: line.add_friend_url(),
            basic_id: line.basic_id(),
            capacity_full,
            tenant_full,
            max_per_tenant,
            claim_code: extra.claim_code,
            groups,
            owner,
            identity,
            line_login: ws.app.deps.line_login.is_some(),
            keyword,
            keyword_custom,
            keyword_input,
            errors: extra.errors,
        },
    )
}

/// `GET /console/w/{ws}/line`.
pub(crate) async fn page(ws: Ws) -> Response {
    let Some(line) = line_of(&ws) else {
        return ws.not_found().await;
    };
    render_page(&ws, line.as_ref(), StatusCode::OK, Extra::default()).await
}

/// `POST /console/w/{ws}/line/claim-code`: a new group claim code, shown
/// once on this response (admins and owners). Refused with 409 when no
/// group can be added.
pub(crate) async fn claim_code(ws: Ws) -> Response {
    let Some(line) = line_of(&ws) else {
        return ws.not_found().await;
    };
    let ts = ws.store();
    let claims = match ts.line_group_claims().await {
        Ok(c) => c.len(),
        Err(e) => return ws.internal_error(&e).await,
    };
    match capacity(&ws, line.as_ref(), claims).await {
        Ok((false, false, _)) => {}
        Ok(_) => {
            let mut errors = FormErrors::default();
            errors.add("claim", Message::new("line-error-full"));
            let extra = Extra {
                errors,
                ..Extra::default()
            };
            return render_page(&ws, line.as_ref(), StatusCode::CONFLICT, extra).await;
        }
        Err(e) => return ws.internal_error(&e).await,
    }
    let code = match ts
        .create_line_code(LineCodeKind::Group, &ws.session.user_id, ws.app.now())
        .await
    {
        Ok(c) => c,
        Err(e) => return ws.internal_error(&e).await,
    };
    tracing::info!(tenant = %ws.tenant.id, "console created LINE group claim code");
    let extra = Extra {
        claim_code: Some(code_view(&ws, code)),
        ..Extra::default()
    };
    render_page(&ws, line.as_ref(), StatusCode::OK, extra).await
}

/// `GET /console/w/{ws}/line/groups.json`: `{"count":n}`, polled by
/// `static/line.js` while a claim code is shown.
pub(crate) async fn groups_json(ws: Ws) -> Response {
    #[derive(serde::Serialize)]
    struct Groups {
        count: usize,
    }
    if line_of(&ws).is_none() {
        return ws.not_found().await;
    }
    match ws.store().line_group_claims().await {
        Ok(c) => (
            [(header::CACHE_CONTROL, "no-store")],
            axum::Json(Groups { count: c.len() }),
        )
            .into_response(),
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Deserialize)]
pub(crate) struct KeywordForm {
    #[serde(default)]
    keyword: String,
}

/// `POST /console/w/{ws}/line/keyword`: sets the workspace's group trigger
/// keyword (line-group-keyword-trigger), or goes back to the default `oma`
/// (`keyword` empty or blank). An invalid keyword is refused with 422 and
/// the setting is unchanged.
pub(crate) async fn set_keyword(ws: Ws, axum::Form(form): axum::Form<KeywordForm>) -> Response {
    let Some(line) = line_of(&ws) else {
        return ws.not_found().await;
    };
    let input = form.keyword.trim();
    let keyword = (!input.is_empty()).then_some(input);
    let saved = match ws
        .store()
        .set_line_trigger_keyword(keyword, &ws.session.user_id, ws.app.now())
        .await
    {
        Ok(r) => r,
        Err(e) => return ws.internal_error(&e).await,
    };
    match saved {
        Ok(()) => {
            tracing::info!(tenant = %ws.tenant.id, custom = keyword.is_some(), "console set LINE trigger keyword");
            let message = match keyword {
                Some(k) => Message::new("line-flash-keyword").text("keyword", k),
                None => Message::new("line-flash-keyword-default"),
            };
            ws.redirect_with("/line", Flash::success(message)).await
        }
        Err(err) => {
            let key = match err {
                KeywordError::Empty => "line-error-keyword-empty",
                KeywordError::TooLong => "line-error-keyword-long",
                KeywordError::Whitespace => "line-error-keyword-space",
                KeywordError::ReservedPrefix => "line-error-keyword-prefix",
            };
            let mut errors = FormErrors::default();
            errors.add("keyword", Message::new(key));
            let extra = Extra {
                errors,
                keyword_input: Some(form.keyword),
                ..Extra::default()
            };
            render_page(&ws, line.as_ref(), StatusCode::UNPROCESSABLE_ENTITY, extra).await
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct AgentForm {
    #[serde(default)]
    agent: String,
}

/// `POST /console/w/{ws}/line/groups/{group}/agent`: binds the group to an
/// enabled agent of this workspace, or unbinds it (`agent` empty). Any
/// other agent id is refused with 422 and the binding is unchanged.
pub(crate) async fn set_agent(
    ws: Ws,
    Path((_, group)): Path<(String, String)>,
    axum::Form(form): axum::Form<AgentForm>,
) -> Response {
    let Some(line) = line_of(&ws) else {
        return ws.not_found().await;
    };
    let ts = ws.store();
    let claim = match ts.line_group_claim(&group).await {
        Ok(Some(c)) => c,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let slug = form.agent.trim();
    if slug.is_empty() {
        return match ts.unbind_channel(LINE_CHANNEL_KIND, &group).await {
            Ok(_) => {
                tracing::info!(tenant = %ws.tenant.id, "console unbound LINE group");
                ws.redirect_with(
                    "/line",
                    Flash::success(
                        Message::new("line-flash-unbound").text("group", &claim.group_name),
                    ),
                )
                .await
            }
            Err(e) => ws.internal_error(&e).await,
        };
    }
    let current = match ts.channel_binding(LINE_CHANNEL_KIND, &group).await {
        Ok(b) => b.map(|b| b.agent_key),
        Err(e) => return ws.internal_error(&e).await,
    };
    // Only this workspace's agents resolve; a disabled one only when it is
    // already the bound agent (saving the form unchanged).
    let spec = AgentId::new(slug)
        .ok()
        .and_then(|id| ws.app.deps.directory.by_slug(ws.tenant.id, &id))
        .filter(|s| s.tenant_id == ws.tenant.id)
        .filter(|s| !s.disabled || current == Some(s.key));
    let Some(spec) = spec else {
        tracing::info!(tenant = %ws.tenant.id, "LINE group binding to an unknown agent refused");
        let mut errors = FormErrors::default();
        errors.add(
            &format!("agent-{group}"),
            Message::new("line-error-agent-unknown"),
        );
        let extra = Extra {
            errors,
            ..Extra::default()
        };
        return render_page(&ws, line.as_ref(), StatusCode::UNPROCESSABLE_ENTITY, extra).await;
    };
    match ts
        .bind_channel(LINE_CHANNEL_KIND, &group, spec.key, &ws.session.user_id)
        .await
    {
        Ok(_) => {
            tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, "console bound LINE group");
            ws.redirect_with(
                "/line",
                Flash::success(
                    Message::new("line-flash-bound")
                        .text("group", &claim.group_name)
                        .text("agent", &spec.name),
                ),
            )
            .await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}

/// `GET /console/w/{ws}/line/groups/{group}/release`: confirmation.
pub(crate) async fn release_page(ws: Ws, Path((_, group)): Path<(String, String)>) -> Response {
    if line_of(&ws).is_none() {
        return ws.not_found().await;
    }
    let claim = match ws.store().line_group_claim(&group).await {
        Ok(Some(c)) => c,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("line", &st).await;
    render(
        StatusCode::OK,
        &ReleasePage {
            shell,
            ws_url: ws.url(""),
            id: claim.group_id,
            name: claim.group_name,
        },
    )
}

/// `POST /console/w/{ws}/line/groups/{group}/release`: releases the claim
/// (the binding is kept). The OA stays in the group; it is just unclaimed.
pub(crate) async fn release(ws: Ws, Path((_, group)): Path<(String, String)>) -> Response {
    if line_of(&ws).is_none() {
        return ws.not_found().await;
    }
    match ws.store().release_line_group(&group).await {
        Ok(true) => {
            tracing::info!(tenant = %ws.tenant.id, "console released LINE group");
            ws.redirect_with("/line", Flash::success(Message::new("line-flash-released")))
                .await
        }
        Ok(false) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Deserialize)]
pub(crate) struct SkillEditsForm {
    #[serde(default)]
    mode: String,
    #[serde(default)]
    confirm: String,
}

/// `GET /console/w/{ws}/line/groups/{group}/skill-edits`: the confirmation
/// of switching the group to `auto` (line-group-skill-edit-mode D7).
pub(crate) async fn skill_edits_page(ws: Ws, Path((_, group)): Path<(String, String)>) -> Response {
    if line_of(&ws).is_none() {
        return ws.not_found().await;
    }
    let claim = match ws.store().line_group_claim(&group).await {
        Ok(Some(c)) => c,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("line", &st).await;
    render(
        StatusCode::OK,
        &SkillEditsPage {
            shell,
            ws_url: ws.url(""),
            id: claim.group_id,
            name: claim.group_name,
        },
    )
}

/// `POST /console/w/{ws}/line/groups/{group}/skill-edits`: sets the group's
/// skill edit mode (owners and admins). `owner_only` applies at once;
/// `auto` needs `confirm=1` (without it the confirmation page is shown).
/// A group of another workspace answers 404; an unknown mode 422.
pub(crate) async fn set_skill_edits(
    ws: Ws,
    Path((_, group)): Path<(String, String)>,
    axum::Form(form): axum::Form<SkillEditsForm>,
) -> Response {
    if line_of(&ws).is_none() {
        return ws.not_found().await;
    }
    let ts = ws.store();
    let claim = match ts.line_group_claim(&group).await {
        Ok(Some(c)) => c,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let Some(mode) = SkillEditMode::parse(form.mode.trim()) else {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    };
    if mode == SkillEditMode::Auto && form.confirm != "1" {
        return axum::response::Redirect::to(&ws.url(&format!("/line/groups/{group}/skill-edits")))
            .into_response();
    }
    match ts.set_line_group_skill_edits(&group, mode).await {
        Ok(true) => {}
        Ok(false) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    }
    tracing::info!(tenant = %ws.tenant.id, mode = mode.as_str(), "console set LINE group skill edit mode");
    ws.record(
        NewSecurityEvent::line_group_skill_edits_changed(&claim.group_name, mode)
            .tenant(ws.tenant.id)
            .actor(ws.session.user_id.clone())
            .ip(ws.ctx.client_ip),
    );
    let message = Message::new("line-flash-skill-edits")
        .text("group", &claim.group_name)
        .text("mode", ws.tr().t(mode_key(mode)));
    ws.redirect_with("/line", Flash::success(message)).await
}

/// LINE facts of the setup checklist. `None` when the platform runs no
/// LINE OA.
pub(crate) struct LineSetupFacts {
    /// Claimed groups.
    pub groups: usize,
    /// Claimed groups bound to an agent.
    pub bound: usize,
    /// Every `line` channel binding of the workspace (also of released
    /// groups): not counted as Discord channels.
    pub bindings: u64,
}

pub(crate) async fn setup_facts(
    app: &super::App,
    tenant: agents_core::TenantId,
) -> Result<Option<LineSetupFacts>, StoreError> {
    if app.deps.line.is_none() {
        return Ok(None);
    }
    let ts = app.store().tenant(tenant);
    let claims = ts.line_group_claims().await?;
    let mut bound_groups = std::collections::HashSet::new();
    let mut bindings = 0;
    for agent in app.deps.directory.list(tenant) {
        for b in ts.list_channel_bindings(agent.key).await? {
            if b.channel_kind == LINE_CHANNEL_KIND {
                bindings += 1;
                bound_groups.insert(b.channel_key);
            }
        }
    }
    let bound = claims
        .iter()
        .filter(|c| bound_groups.contains(&c.group_id))
        .count();
    Ok(Some(LineSetupFacts {
        groups: claims.len(),
        bound,
        bindings,
    }))
}
