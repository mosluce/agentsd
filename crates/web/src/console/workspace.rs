//! The request guard of every `/console/w/{ws}/...` route ([`Ws`]), the
//! workspace chrome (navigation, bot dot, setup progress) and the overview
//! and setup pages.

use std::collections::HashMap;

use agents_channel_discord::{BotConnectionState, BotStatusView};
use agents_core::sandbox::NetworkMode;
use agents_core::{TenantId, TenantRole, TenantStatus};
use agents_store::{
    BotInfo, BotMode, BotStatus, GuildClaim, Membership, NewSecurityEvent, SecurityEventKind,
    StoreError, Tenant, TenantStore,
};
use askama::Template;
use axum::Router;
use axum::extract::{FromRequestParts, Path, Query};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};

use super::session::{ReqCtx, Session};
use super::view::{self, Flash, NavItem, Shell, WsNav, render, set_flash};
use super::{
    App, SharedBotStatus, Tr, agents, bot, delete, github, google, install, line, members,
    schedules, search, security_log, servers, settings, skills, usage,
};

/// Every `/console/w/{ws}/...` route.
pub(crate) fn routes() -> Router<App> {
    Router::new()
        .merge(super::chat::routes())
        .route("/console/w/{ws}", get(overview))
        .route("/console/w/{ws}/", get(overview))
        .route("/console/w/{ws}/setup", get(setup))
        .route("/console/w/{ws}/setup/progress", get(setup_progress))
        .route("/console/w/{ws}/search", get(search::page))
        .route("/console/w/{ws}/search.json", get(search::json))
        .route(
            "/console/w/{ws}/agents",
            get(agents::list).post(agents::create),
        )
        .route("/console/w/{ws}/agents/new", get(agents::new_form))
        .route(
            "/console/w/{ws}/agents/{agent}",
            get(agents::edit).post(agents::save),
        )
        .route("/console/w/{ws}/agents/{agent}/tools", get(agents::tools))
        .route("/console/w/{ws}/agents/{agent}/github", get(github::page))
        .route(
            "/console/w/{ws}/agents/{agent}/github/connect",
            post(github::connect),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/github/disconnect",
            post(github::disconnect),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/github/repos/{repo_id}/remove",
            post(github::remove_repo),
        )
        .route("/console/w/{ws}/agents/{agent}/google", get(google::page))
        .route(
            "/console/w/{ws}/agents/{agent}/google/drive/connect",
            post(google::drive_connect),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/google/drive/pick",
            post(google::drive_pick),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/google/drive/remove",
            post(google::drive_remove),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/google/drive/link-sharing",
            post(google::drive_link_sharing),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/google/drive/disconnect",
            post(google::drive_disconnect),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/google/calendar/connect",
            post(google::calendar_connect),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/google/calendar/{calendar_id}/rename",
            post(google::calendar_rename),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/google/calendar/{calendar_id}/default",
            post(google::calendar_default),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/google/calendar/{calendar_id}/remove",
            post(google::calendar_remove),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/google/calendar/disconnect",
            post(google::calendar_disconnect),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/advanced",
            get(agents::advanced),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/disable",
            post(agents::disable),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/enable",
            post(agents::enable),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/delete",
            get(agents::delete_page).post(agents::delete),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/schedules",
            get(schedules::list).post(schedules::create),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/schedules/new",
            get(schedules::new_form),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/schedules/{schedule}",
            get(schedules::edit_form).post(schedules::update),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/schedules/{schedule}/pause",
            post(schedules::pause),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/schedules/{schedule}/resume",
            post(schedules::resume),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/schedules/{schedule}/run",
            post(schedules::run_now),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/schedules/{schedule}/delete",
            get(schedules::delete_page).post(schedules::delete),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/proposals/{proposal}/approve",
            post(schedules::approve),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/proposals/{proposal}/reject",
            post(schedules::reject),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/skills",
            get(skills::page).post(skills::create),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/skills/{skill}",
            post(skills::update),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/skills/{skill}/delete",
            get(skills::delete_page).post(skills::delete),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/skills/{skill}/history",
            get(skills::history),
        )
        .route(
            "/console/w/{ws}/agents/{agent}/skills/{skill}/revisions/{revision}/restore",
            post(skills::restore),
        )
        .route("/console/w/{ws}/discord/install", get(install::start))
        .route("/console/w/{ws}/bot", get(bot::page).post(bot::register))
        .route("/console/w/{ws}/bot/recheck", post(bot::recheck))
        .route(
            "/console/w/{ws}/bot/remove",
            get(bot::remove_page).post(bot::remove),
        )
        .route(
            "/console/w/{ws}/servers",
            get(servers::page).post(servers::add),
        )
        .route(
            "/console/w/{ws}/servers/{guild}/remove",
            get(servers::remove_page).post(servers::remove),
        )
        .route("/console/w/{ws}/roles", post(servers::add_role))
        .route(
            "/console/w/{ws}/roles/{role}/remove",
            post(servers::remove_role),
        )
        .route("/console/w/{ws}/usage", get(usage::page))
        .route("/console/w/{ws}/line", get(line::page))
        .route("/console/w/{ws}/line/claim-code", post(line::claim_code))
        .route("/console/w/{ws}/line/keyword", post(line::set_keyword))
        .route("/console/w/{ws}/line/groups.json", get(line::groups_json))
        .route(
            "/console/w/{ws}/line/groups/{group}/agent",
            post(line::set_agent),
        )
        .route(
            "/console/w/{ws}/line/groups/{group}/release",
            get(line::release_page).post(line::release),
        )
        .route(
            "/console/w/{ws}/line/groups/{group}/skill-edits",
            get(line::skill_edits_page).post(line::set_skill_edits),
        )
        .route(
            "/console/w/{ws}/delete",
            get(delete::page).post(delete::delete),
        )
        .route(
            "/console/w/{ws}/members",
            get(members::page).post(members::add),
        )
        .route(
            "/console/w/{ws}/members/{user}/role",
            post(members::set_role),
        )
        .route(
            "/console/w/{ws}/members/{user}/remove",
            get(members::remove_page).post(members::remove),
        )
        .route(
            "/console/w/{ws}/settings",
            get(settings::page).post(settings::save),
        )
        .route("/console/w/{ws}/security", get(security_log::page))
        .route(
            "/console/w/{ws}/settings/default-agent",
            post(settings::save_default_agent),
        )
        .route(
            "/console/w/{ws}/settings/timezone",
            post(settings::save_timezone),
        )
        .route(
            "/console/w/{ws}/settings/payer",
            post(settings::take_over_payment),
        )
        .route(
            "/console/w/{ws}/settings/model-keys/{provider}",
            post(settings::save_key),
        )
        .route(
            "/console/w/{ws}/settings/model-keys/{provider}/remove",
            get(settings::remove_key_page).post(settings::remove_key),
        )
}

/// A request inside a workspace the signed-in user is a member of.
///
/// Extracting it re-reads the user's memberships from the database (no
/// caching in the session), so a removed member loses access on the next
/// request. Rejections: not signed in → login redirect; malformed id,
/// unknown workspace, not a member or being deleted → the shared 404 page;
/// suspended → the suspension page (409 for POST).
pub(crate) struct Ws {
    pub app: App,
    pub ctx: ReqCtx,
    pub session: Session,
    pub tenant: Tenant,
    pub role: TenantRole,
    /// All workspaces of the user (for the switcher).
    pub memberships: Vec<Membership>,
}

impl FromRequestParts<App> for Ws {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Response> {
        let ctx = ReqCtx::from_request_parts(parts, app).await?;
        let Some(session) = ctx.session().cloned() else {
            return Err(ctx.login_redirect());
        };
        let params = Path::<HashMap<String, String>>::from_request_parts(parts, app)
            .await
            .map_err(|e| e.into_response())?;
        let tenant_id = params.get("ws").and_then(|v| v.parse::<TenantId>().ok());
        let Some(tenant_id) = tenant_id else {
            return Err(view::not_found(app, &ctx).await);
        };
        let memberships = match app
            .store()
            .operator()
            .tenants_of_user(&session.user_id)
            .await
        {
            Ok(m) => m,
            Err(e) => return Err(view::internal_error(app, &ctx, &e).await),
        };
        let Some(m) = memberships.iter().find(|m| m.tenant.id == tenant_id) else {
            return Err(view::not_found(app, &ctx).await);
        };
        let (tenant, role) = (m.tenant.clone(), m.role);
        match tenant.status {
            TenantStatus::Active => {}
            TenantStatus::Deleting => return Err(view::not_found(app, &ctx).await),
            TenantStatus::Suspended => {
                let status = if parts.method == Method::GET || parts.method == Method::HEAD {
                    StatusCode::OK
                } else {
                    StatusCode::CONFLICT
                };
                return Err(suspended(app, &ctx, &session, &tenant, status).await);
            }
        }
        Ok(Self {
            app: app.clone(),
            ctx,
            session,
            tenant,
            role,
            memberships,
        })
    }
}

impl Ws {
    pub fn tr(&self) -> Tr {
        self.ctx.tr
    }

    pub fn store(&self) -> TenantStore {
        self.app.store().tenant(self.tenant.id)
    }

    /// Providers this workspace has a model key for (any status).
    pub async fn key_providers(&self) -> Result<Vec<agents_store::KeyProvider>, StoreError> {
        Ok(self
            .store()
            .model_keys()
            .await?
            .into_iter()
            .map(|k| k.provider)
            .collect())
    }

    pub fn is_owner(&self) -> bool {
        self.role == TenantRole::Owner
    }

    /// A security event of this workspace by the signed-in user, from the
    /// request's client IP (security-hardening D6).
    pub fn event(&self, kind: SecurityEventKind) -> NewSecurityEvent {
        NewSecurityEvent::new(kind)
            .tenant(self.tenant.id)
            .actor(self.session.user_id.clone())
            .ip(self.ctx.client_ip)
    }

    /// Record `event` in the background (no-op without a security log).
    pub fn record(&self, event: NewSecurityEvent) {
        self.app.security_event(event);
    }

    /// Absolute path of a page of this workspace (`suffix` starts with `/`
    /// or is empty).
    pub fn url(&self, suffix: &str) -> String {
        format!("/console/w/{}{suffix}", self.tenant.id)
    }

    /// The shared 404 page.
    pub async fn not_found(&self) -> Response {
        view::not_found(&self.app, &self.ctx).await
    }

    pub async fn internal_error(&self, e: &(dyn std::fmt::Display + Send + Sync)) -> Response {
        view::internal_error(&self.app, &self.ctx, e).await
    }

    /// 303 to a page of this workspace with a one-time message.
    pub async fn redirect_with(&self, suffix: &str, flash: Flash) -> Response {
        set_flash(&self.app, &self.session, &flash).await;
        Redirect::to(&self.url(suffix)).into_response()
    }

    /// Live state used by the chrome and the overview.
    pub async fn status(&self) -> Result<WsStatus, StoreError> {
        WsStatus::load(&self.app, &self.tenant, self.tr()).await
    }

    /// The page chrome with `active` highlighted in the navigation.
    pub async fn shell(&self, active: &str, status: &WsStatus) -> Shell {
        let tr = self.tr();
        let mut shell = Shell::signed_in(&self.app, &self.ctx, &self.session).await;
        let setup = (!status.checklist.complete()).then(|| {
            tr.n2(
                "nav-setup-progress",
                "done",
                status.checklist.done(),
                "total",
                status.checklist.steps.len(),
            )
        });
        let mut items = Vec::new();
        let mut push = |key: &str, label_key: &str, path: &str| {
            items.push(NavItem {
                href: self.url(path),
                label: tr.t(label_key),
                current: key == active,
                progress: None,
                dot: None,
                alert: false,
                secondary: matches!(key, "members" | "settings" | "security"),
            });
        };
        push("overview", "nav-overview", "");
        if setup.is_some() {
            push("setup", "nav-setup", "/setup");
        }
        push("agents", "nav-agents", "/agents");
        // Only with the chat runtime (console-webchat).
        if self.app.deps.chat.is_some() {
            push("chat", "nav-chat", "/chat");
        }
        push("bot", "nav-bot", "/bot");
        push("servers", "nav-servers", "/servers");
        // Only when the platform runs the shared LINE OA (line-shared-oa).
        if self.app.deps.line.is_some() {
            push("line", "nav-line", "/line");
        }
        push("usage", "nav-usage", "/usage");
        push("members", "nav-members", "/members");
        push("settings", "nav-settings", "/settings");
        // Owners only (security-hardening D7).
        if self.is_owner() {
            push("security", "nav-security", "/security");
        }
        for item in &mut items {
            if item.href.ends_with("/setup") {
                item.progress = setup.clone();
            } else if item.href.ends_with("/bot") {
                item.dot = Some((status.bot.tone, status.bot.label.clone()));
            } else if item.href.ends_with("/usage") {
                item.alert = status.quota.exhausted;
            }
        }
        shell.ws = Some(WsNav {
            id: self.tenant.id.to_string(),
            name: self.tenant.name.clone(),
            role: match self.role {
                TenantRole::Owner => tr.t("workspaces-role-owner"),
                TenantRole::Admin => tr.t("workspaces-role-admin"),
            },
            others: self
                .memberships
                .iter()
                .filter(|m| {
                    m.tenant.id != self.tenant.id && m.tenant.status != TenantStatus::Deleting
                })
                .map(|m| (m.tenant.id.to_string(), m.tenant.name.clone()))
                .collect(),
            items,
        });
        shell
    }
}

// ----- bot badge ----------------------------------------------------------

/// The bot connection state as shown in the console.
#[derive(Debug, Clone)]
pub struct BotBadge {
    /// `None`: unknown, the ingress has not reported the connection for a
    /// minute (inbound-ingress-split D8).
    pub state: Option<BotConnectionState>,
    pub tone: &'static str,
    pub label: String,
}

/// Combines the stored registration with the live connection state.
pub fn effective_bot_state(
    tenant_status: TenantStatus,
    info: Option<&BotInfo>,
    live: &BotStatusView,
) -> BotConnectionState {
    if tenant_status == TenantStatus::Suspended {
        return BotConnectionState::Suspended;
    }
    let Some(info) = info else {
        return BotConnectionState::NotRegistered;
    };
    match (info.status, live.state) {
        (BotStatus::Invalid, _) | (_, BotConnectionState::Invalid) => BotConnectionState::Invalid,
        (BotStatus::IntentMissing, _) | (_, BotConnectionState::IntentMissing) => {
            BotConnectionState::IntentMissing
        }
        (_, BotConnectionState::Connected) => BotConnectionState::Connected,
        _ => BotConnectionState::Connecting,
    }
}

impl BotBadge {
    /// The `.status--*` modifier for the dot-and-text status
    /// (console-visual-redesign D8).
    pub fn status_class(&self) -> &'static str {
        status_class(self.tone)
    }
}

/// Maps a badge tone onto the `.status--*` modifier.
pub fn status_class(tone: &str) -> &'static str {
    match tone {
        "success" => "ok",
        "warning" => "warn",
        "danger" => "bad",
        _ => "idle",
    }
}

pub fn badge_for(state: BotConnectionState, tr: Tr) -> BotBadge {
    let (tone, key) = match state {
        BotConnectionState::Connected => ("success", "bot-status-connected"),
        BotConnectionState::Connecting => ("info", "bot-status-connecting"),
        BotConnectionState::Invalid => ("danger", "bot-status-invalid"),
        BotConnectionState::IntentMissing => ("warning", "bot-status-intent"),
        BotConnectionState::NotRegistered => ("neutral", "bot-status-none"),
        BotConnectionState::Suspended => ("warning", "workspaces-suspended"),
    };
    BotBadge {
        state: Some(state),
        tone,
        label: tr.t(key),
    }
}

/// The badge of a connection whose live state is unknown: never shown as
/// connected.
pub fn unknown_badge(tr: Tr) -> BotBadge {
    BotBadge {
        state: None,
        tone: "neutral",
        label: tr.t("bot-status-unknown"),
    }
}

/// The badge of an `own` mode workspace. States known from the database
/// (suspended, not registered, a token marked invalid or without intent)
/// show as they are; a live state whose report is stale (`unknown`) shows
/// as unknown.
pub fn own_badge(
    tenant_status: TenantStatus,
    info: Option<&BotInfo>,
    live: &BotStatusView,
    unknown: bool,
    tr: Tr,
) -> BotBadge {
    let state = effective_bot_state(tenant_status, info, live);
    let from_db = matches!(
        state,
        BotConnectionState::Suspended | BotConnectionState::NotRegistered
    ) || info
        .is_some_and(|i| matches!(i.status, BotStatus::Invalid | BotStatus::IntentMissing));
    if unknown && !from_db {
        unknown_badge(tr)
    } else {
        badge_for(state, tr)
    }
}

pub(crate) async fn bot_badge(app: &App, tenant: &Tenant, tr: Tr) -> Result<BotBadge, StoreError> {
    if let Some(shared) = shared_state(app, tenant.id).await? {
        return Ok(shared_badge(tenant.status, &shared, tr));
    }
    let info = app.store().tenant(tenant.id).bot().await?;
    let live = app.deps.bot_status.status(tenant.id);
    let unknown = app.deps.bot_status.status_unknown(tenant.id);
    Ok(own_badge(tenant.status, info.as_ref(), &live, unknown, tr))
}

// ----- shared bot mode ----------------------------------------------------------

/// A `shared` mode workspace served by the platform shared bot
/// (shared-discord-bot D1, D9).
#[derive(Debug, Clone)]
pub struct SharedState {
    pub bot: SharedBotStatus,
    /// The workspace's claimed servers, oldest first.
    pub claims: Vec<GuildClaim>,
    /// The shared bot holds `max_guilds` claims: no new install.
    pub capacity_full: bool,
}

impl SharedState {
    /// Whether the shared bot is currently in `guild_id`.
    pub fn present(&self, guild_id: &str) -> bool {
        self.bot.view.guilds.iter().any(|g| g.id == guild_id)
    }

    /// Whether `guild_id` is one of the workspace's claims.
    pub fn claimed(&self, guild_id: &str) -> bool {
        self.claims.iter().any(|c| c.guild_id == guild_id)
    }
}

/// The workspace's shared bot state when the console shows it in `shared`
/// mode: no bot of its own (design D1) and the platform's shared bot is
/// enabled. Otherwise `None`, and the pages show the own-bot flow (as
/// before the shared bot existed).
pub(crate) async fn shared_state(
    app: &App,
    tenant: TenantId,
) -> Result<Option<SharedState>, StoreError> {
    let Some(bot) = app
        .deps
        .bot_status
        .shared()
        .filter(SharedBotStatus::enabled)
    else {
        return Ok(None);
    };
    let ts = app.store().tenant(tenant);
    if ts.bot_mode().await? != BotMode::Shared {
        return Ok(None);
    }
    let claims = ts.guild_claims().await?;
    let total = app.store().operator().claim_count().await?;
    Ok(Some(SharedState {
        capacity_full: total >= bot.max_guilds,
        bot,
        claims,
    }))
}

/// The bot badge of a `shared` mode workspace: "not added yet" until it
/// claims a server, then the shared bot's connection state.
pub fn shared_badge(tenant_status: TenantStatus, shared: &SharedState, tr: Tr) -> BotBadge {
    if tenant_status == TenantStatus::Suspended {
        return badge_for(BotConnectionState::Suspended, tr);
    }
    if shared.claims.is_empty() {
        return BotBadge {
            state: Some(BotConnectionState::NotRegistered),
            tone: "neutral",
            label: tr.t("bot-status-shared-none"),
        };
    }
    shared_connection_badge(&shared.bot, tr)
}

/// The shared bot's own connection: connected, connecting, or unknown
/// when the ingress has not reported it for a minute.
pub fn shared_connection_badge(bot: &SharedBotStatus, tr: Tr) -> BotBadge {
    if bot.unknown {
        return unknown_badge(tr);
    }
    let state = match bot.view.state {
        BotConnectionState::Connected => BotConnectionState::Connected,
        _ => BotConnectionState::Connecting,
    };
    badge_for(state, tr)
}

// ----- setup checklist ------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    Done,
    Todo,
    Problem,
}

#[derive(Debug, Clone)]
pub struct Step {
    pub number: usize,
    pub state: StepState,
    pub title: String,
    pub status: String,
    pub action_label: String,
    pub action_href: String,
    pub current: bool,
}

impl Step {
    pub fn class(&self) -> String {
        let mut c = match self.state {
            StepState::Done => "step--done",
            StepState::Todo => "",
            StepState::Problem => "step--problem",
        }
        .to_owned();
        if self.current {
            if !c.is_empty() {
                c.push(' ');
            }
            c.push_str("step--current");
        }
        c
    }

    pub fn icon(&self) -> String {
        match self.state {
            StepState::Done => "✓".into(),
            StepState::Todo => self.number.to_string(),
            StepState::Problem => "!".into(),
        }
    }
}

/// The setup checklist (`docs/console-ux.md` §5.2), derived from
/// server-side data only: three items in `shared` mode, six in `own` mode
/// (shared-discord-bot D9).
///
/// With the shared LINE OA (line-shared-oa) the checklist also carries the
/// LINE path in `line_steps` (claim a group, create an agent, bind the
/// group); setup is complete when either path is. `done()` and `steps`
/// stay the Discord path's.
#[derive(Debug, Clone)]
pub struct Checklist {
    pub steps: Vec<Step>,
    /// The LINE path; empty when the platform runs no LINE OA.
    pub line_steps: Vec<Step>,
}

impl Checklist {
    pub fn done(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.state == StepState::Done)
            .count()
    }

    /// Completed steps of the LINE path.
    pub fn line_done(&self) -> usize {
        self.line_steps
            .iter()
            .filter(|s| s.state == StepState::Done)
            .count()
    }

    /// Whether the LINE path is complete (never without a LINE path).
    pub fn line_complete(&self) -> bool {
        !self.line_steps.is_empty() && self.line_done() == self.line_steps.len()
    }

    /// Completed steps of both paths: the live progress counter that
    /// `static/setup.js` compares with `setup/progress`.
    pub fn poll_done(&self) -> usize {
        self.done() + self.line_done()
    }

    /// Setup is complete when the Discord path or the LINE path is.
    pub fn complete(&self) -> bool {
        self.done() == self.steps.len() || self.line_complete()
    }

    pub fn progress(&self, tr: Tr) -> String {
        tr.n2(
            "setup-progress",
            "done",
            self.done(),
            "total",
            self.steps.len(),
        )
    }
}

/// Which steps the checklist lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SetupMode {
    /// The workspace's own bot: token, intent, invite, allow, agent, bind.
    #[default]
    Own,
    /// The platform shared bot: join Discord, agent, bind.
    Shared,
}

/// Inputs of the checklist.
#[derive(Debug, Clone, Default)]
pub struct SetupFacts {
    pub mode: SetupMode,
    pub bot: Option<BotStatus>,
    pub live_state: Option<BotConnectionState>,
    pub bot_guilds: Vec<String>,
    pub allowed_guilds: Vec<String>,
    /// Servers claimed on the shared bot (`shared` mode).
    pub claims: usize,
    /// The shared bot has no free capacity (`shared` mode).
    pub capacity_full: bool,
    pub agents: usize,
    pub bindings: u64,
    /// The LINE path's facts: `None` when the platform runs no LINE OA.
    pub line: Option<LineSetup>,
}

/// LINE facts of the setup checklist (line-shared-oa).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LineSetup {
    /// Groups the workspace claimed on the shared LINE OA.
    pub groups: usize,
    /// Claimed groups bound to an agent.
    pub bound: usize,
}

pub fn checklist(facts: &SetupFacts, ws_url: &str, tr: Tr) -> Checklist {
    let mut c = discord_checklist(facts, ws_url, tr);
    if let Some(line) = facts.line {
        c.line_steps = line_checklist(line, facts.agents, ws_url, tr);
    }
    c
}

/// The LINE path: claim a group, create an agent, bind the group.
fn line_checklist(line: LineSetup, agents: usize, ws_url: &str, tr: Tr) -> Vec<Step> {
    use StepState::*;
    let state = |done: bool| if done { Done } else { Todo };
    let defs = [
        (
            "setup-step-line-claim",
            "setup-step-line-claim-action",
            "/line#claim",
            state(line.groups > 0),
        ),
        (
            "setup-step-agent",
            "setup-step-agent-action",
            "/agents/new?from=setup",
            state(agents > 0),
        ),
        (
            "setup-step-line-bind",
            "setup-step-line-bind-action",
            "/line#groups",
            state(line.bound > 0),
        ),
    ];
    let current = defs.iter().position(|d| d.3 != Done);
    defs.into_iter()
        .enumerate()
        .map(|(i, (title, action, href, state))| Step {
            number: i + 1,
            state,
            title: tr.t(title),
            status: tr.t(match state {
                Done => "setup-status-done",
                _ => "setup-status-todo",
            }),
            action_label: tr.t(action),
            action_href: format!("{ws_url}{href}"),
            current: current == Some(i),
        })
        .collect()
}

fn discord_checklist(facts: &SetupFacts, ws_url: &str, tr: Tr) -> Checklist {
    use StepState::*;
    if facts.mode == SetupMode::Shared {
        return shared_checklist(facts, ws_url, tr);
    }
    let token = match facts.bot {
        None => Todo,
        Some(BotStatus::Invalid) => Problem,
        Some(_) if facts.live_state == Some(BotConnectionState::Invalid) => Problem,
        Some(_) => Done,
    };
    let intent = match facts.bot {
        None => Todo,
        Some(BotStatus::IntentMissing) => Problem,
        Some(_) if facts.live_state == Some(BotConnectionState::IntentMissing) => Problem,
        Some(_) => Done,
    };
    let invite = if facts.bot_guilds.is_empty() {
        Todo
    } else {
        Done
    };
    let allow = if facts
        .allowed_guilds
        .iter()
        .any(|g| facts.bot_guilds.contains(g))
    {
        Done
    } else {
        Todo
    };
    let agent = if facts.agents > 0 { Done } else { Todo };
    let bind = if facts.bindings > 0 { Done } else { Todo };
    let defs = [
        ("setup-step-token", "setup-step-token-action", "/bot", token),
        (
            "setup-step-intent",
            "setup-step-intent-action",
            "/bot#intent",
            intent,
        ),
        (
            "setup-step-invite",
            "setup-step-invite-action",
            "/setup#invite",
            invite,
        ),
        (
            "setup-step-allow",
            "setup-step-allow-action",
            "/servers",
            allow,
        ),
        (
            "setup-step-agent",
            "setup-step-agent-action",
            "/agents/new?from=setup",
            agent,
        ),
        (
            "setup-step-bind",
            "setup-step-bind-action",
            "/setup#bind",
            bind,
        ),
    ];
    let current = defs.iter().position(|d| d.3 != Done);
    let steps = defs
        .into_iter()
        .enumerate()
        .map(|(i, (title, action, href, state))| {
            // A step that broke after it was done needs a repair, not the
            // first-time action (same wording as the overview alerts).
            let (action, href) = match (i, state) {
                (0, Problem) => ("alert-bot-invalid-action", "/bot#token"),
                (1, Problem) => ("alert-intent-missing-action", "/setup#intent"),
                _ => (action, href),
            };
            (i, title, action, href, state)
        })
        .map(|(i, title, action, href, state)| Step {
            number: i + 1,
            state,
            title: tr.t(title),
            status: tr.t(match state {
                Done => "setup-status-done",
                Todo => "setup-status-todo",
                Problem => "setup-status-problem",
            }),
            action_label: tr.t(action),
            action_href: format!("{ws_url}{href}"),
            current: current == Some(i),
        })
        .collect();
    Checklist {
        steps,
        line_steps: Vec::new(),
    }
}

/// The three `shared` mode items: join Discord (at least one claimed
/// server), create an agent, connect a channel. With the shared bot full
/// and nothing claimed, the first item points to the own-bot guide.
fn shared_checklist(facts: &SetupFacts, ws_url: &str, tr: Tr) -> Checklist {
    use StepState::*;
    let join = if facts.claims > 0 {
        Done
    } else if facts.capacity_full {
        Problem
    } else {
        Todo
    };
    let agent = if facts.agents > 0 { Done } else { Todo };
    let bind = if facts.bindings > 0 { Done } else { Todo };
    let (join_action, join_href) = if join == Problem {
        ("setup-step-join-full-action", "/setup?mode=own")
    } else {
        ("setup-step-join-action", "/discord/install")
    };
    let defs = [
        ("setup-step-join", join_action, join_href, join),
        (
            "setup-step-agent",
            "setup-step-agent-action",
            "/agents/new?from=setup",
            agent,
        ),
        (
            "setup-step-bind",
            "setup-step-bind-action",
            "/setup#bind",
            bind,
        ),
    ];
    let current = defs.iter().position(|d| d.3 != Done);
    let steps = defs
        .into_iter()
        .enumerate()
        .map(|(i, (title, action, href, state))| Step {
            number: i + 1,
            state,
            title: tr.t(title),
            status: tr.t(match state {
                Done => "setup-status-done",
                Todo => "setup-status-todo",
                Problem => "setup-status-full",
            }),
            action_label: tr.t(action),
            action_href: format!("{ws_url}{href}"),
            current: current == Some(i),
        })
        .collect();
    Checklist {
        steps,
        line_steps: Vec::new(),
    }
}

// ----- quota ------------------------------------------------------------------

/// The paying account's spending this cycle against its quota and top-up
/// balance, with this workspace's share and sub-limit (tenant-quota-topup
/// design D2/D6, billing-accounts).
#[derive(Debug, Clone)]
pub struct Quota {
    /// The account's platform spend this cycle (all its workspaces).
    pub spent_micros: u64,
    pub quota_micros: u64,
    /// Settled top-up balance (this cycle's overflow not taken out).
    pub topup_micros: u64,
    /// The account has ever topped up (shows the top-up line).
    pub has_topups: bool,
    /// This workspace's platform spend this cycle.
    pub tenant_spent_micros: u64,
    /// The payer's per-cycle cap for this workspace.
    pub sublimit_micros: Option<u64>,
    /// This workspace reached its sub-limit.
    pub sublimit_reached: bool,
    /// The account pays for other workspaces too.
    pub shared: bool,
    /// Whole percent of the monthly quota used (may exceed 100).
    pub percent: u64,
    /// Monthly quota and top-up balance both spent, or the sub-limit
    /// reached: no runs.
    pub exhausted: bool,
    /// Monthly quota spent, top-up balance left.
    pub on_topup: bool,
    /// At least 80 % of the monthly quota used, not yet spent.
    pub warning: bool,
    pub reset: String,
}

/// What [`Quota::from_parts`] needs.
#[derive(Debug, Clone, Copy)]
pub struct QuotaParts {
    pub spent: u64,
    pub quota: u64,
    pub topup: agents_store::TopupBalance,
    pub tenant_spent: u64,
    pub sublimit: Option<u64>,
    pub shared: bool,
    pub cycle_end: chrono::DateTime<chrono::Utc>,
}

impl Quota {
    /// Without a top-up, one workspace, calendar month (tests).
    #[cfg(test)]
    pub fn new(spent: u64, quota: u64, now: chrono::DateTime<chrono::Utc>) -> Self {
        Self::from_parts(QuotaParts {
            spent,
            quota,
            topup: agents_store::TopupBalance::default(),
            tenant_spent: spent,
            sublimit: None,
            shared: false,
            cycle_end: agents_store::usage::next_month_start(now),
        })
    }

    pub fn from_parts(p: QuotaParts) -> Self {
        let QuotaParts {
            spent,
            quota,
            topup,
            tenant_spent,
            sublimit,
            shared,
            cycle_end,
        } = p;
        let percent = if quota == 0 {
            100
        } else {
            u64::try_from(u128::from(spent) * 100 / u128::from(quota)).unwrap_or(u64::MAX)
        };
        let topup_micros = topup.balance_micros;
        let sublimit_reached = sublimit.is_some_and(|cap| tenant_spent >= cap);
        let exhausted = spent >= quota.saturating_add(topup_micros) || sublimit_reached;
        let on_topup = spent >= quota && !exhausted;
        Self {
            spent_micros: spent,
            quota_micros: quota,
            topup_micros,
            has_topups: topup.has_entries,
            tenant_spent_micros: tenant_spent,
            sublimit_micros: sublimit,
            sublimit_reached,
            shared,
            percent,
            exhausted,
            on_topup,
            warning: !exhausted && !on_topup && percent >= 80,
            reset: view::date(cycle_end),
        }
    }

    /// What is left of the top-up balance after this month's overflow.
    pub fn topup_remaining_micros(&self) -> u64 {
        let over = self.spent_micros.saturating_sub(self.quota_micros);
        self.topup_micros.saturating_sub(over)
    }

    /// The meter tone class suffix.
    pub fn tone(&self) -> &'static str {
        if self.exhausted {
            "danger"
        } else if self.on_topup {
            "info"
        } else if self.warning {
            "warning"
        } else {
            ""
        }
    }

    pub fn width(&self) -> u64 {
        self.percent.min(100)
    }
}

/// Pre-translated quota block (overview card; the usage page reuses it).
#[derive(Debug, Clone)]
pub struct QuotaView {
    pub big: String,
    pub label: String,
    pub remaining: String,
    pub resets: String,
    pub tone: &'static str,
    pub width: u64,
    /// "Top-up left: $x" for an account that has ever topped up.
    pub topup: Option<String>,
    /// "Shared with other workspaces" when the account pays for several.
    pub shared: Option<String>,
    /// "This workspace: $x" with the sub-limit when one is set, or when the
    /// quota is shared.
    pub workspace: Option<String>,
}

impl QuotaView {
    pub fn new(q: &Quota, tr: Tr) -> Self {
        let label = tr.n("usage-quota-percent", "percent", q.percent);
        let account_exhausted = q.spent_micros >= q.quota_micros.saturating_add(q.topup_micros);
        let remaining = if q.sublimit_reached && !account_exhausted {
            tr.t("usage-quota-sublimit-reached")
        } else if q.exhausted {
            tr.t1(
                "usage-quota-over",
                "amount",
                view::usd(
                    q.spent_micros
                        .saturating_sub(q.quota_micros.saturating_add(q.topup_micros)),
                ),
            )
        } else if q.on_topup {
            tr.t("usage-quota-on-topup")
        } else {
            tr.t1(
                "usage-quota-remaining",
                "remaining",
                view::usd(q.quota_micros.saturating_sub(q.spent_micros)),
            )
        };
        Self {
            big: tr.t2(
                "usage-quota-used",
                "amount",
                view::usd(q.spent_micros),
                "quota",
                view::usd(q.quota_micros),
            ),
            label,
            remaining,
            resets: tr.t1("usage-quota-resets", "resetDate", &q.reset),
            tone: q.tone(),
            width: q.width(),
            topup: q.has_topups.then(|| {
                tr.t1(
                    "usage-quota-topup-remaining",
                    "remaining",
                    view::usd(q.topup_remaining_micros()),
                )
            }),
            shared: q.shared.then(|| tr.t("usage-quota-shared")),
            workspace: match q.sublimit_micros {
                Some(cap) => Some(tr.t2(
                    "usage-quota-workspace-sublimit",
                    "amount",
                    view::usd(q.tenant_spent_micros),
                    "limit",
                    view::usd(cap),
                )),
                None => q.shared.then(|| {
                    tr.t1(
                        "usage-quota-workspace",
                        "amount",
                        view::usd(q.tenant_spent_micros),
                    )
                }),
            },
        }
    }
}

/// The quota state of `tenant`'s paying account in its current cycle, with
/// the tenant's share and sub-limit. Closed cycles are settled first so the
/// top-up balance is current (idempotent).
pub async fn load_quota(
    store: &agents_store::Store,
    tenant: agents_core::TenantId,
    default_quota_micros: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Quota, agents_store::StoreError> {
    let billing = store.billing();
    let payer = billing
        .payer(tenant)
        .await?
        .ok_or_else(|| agents_store::StoreError::NotFound(format!("payer of {tenant}")))?;
    let account = payer.account.id;
    let quota = payer
        .account
        .monthly_quota_micros
        .unwrap_or(default_quota_micros);
    let cycle = billing.current_cycle(account, now).await?;
    billing.settle_closed_cycles(account, now, quota).await?;
    let topup = billing.topup_balance(account).await?;
    let by_tenant = billing
        .spend_by_tenant(account, cycle.starts_at, cycle.ends_at)
        .await?;
    let spent = by_tenant.iter().map(|s| s.spent_micros).sum();
    let tenant_spent = by_tenant
        .iter()
        .find(|s| s.tenant == tenant)
        .map_or(0, |s| s.spent_micros);
    let shared = billing.tenants_of(account).await?.len() > 1;
    Ok(Quota::from_parts(QuotaParts {
        spent,
        quota,
        topup,
        tenant_spent,
        sublimit: payer.sublimit_micros,
        shared,
        cycle_end: cycle.ends_at,
    }))
}

/// The platform default monthly quota in micro-dollars.
pub fn default_quota(t: &agents_core::config::TenantsConfig) -> u64 {
    u64::try_from(t.default_monthly_quota_micros()).unwrap_or(0)
}

// ----- status ---------------------------------------------------------------

/// What a banner is about (pages show the banners relevant to them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertKind {
    Bot,
    Quota,
    Model,
    Egress,
}

/// Pre-translated banner.
#[derive(Debug, Clone)]
pub struct AlertView {
    pub kind: AlertKind,
    pub tone: &'static str,
    pub icon: &'static str,
    pub title: String,
    pub body: String,
    pub action: Option<(String, String)>,
}

impl AlertView {
    /// Whether this is the "quota used up" alert, which carries the
    /// support link when one is configured.
    pub fn quota_exhausted(&self) -> bool {
        matches!(self.kind, AlertKind::Quota) && self.tone == "danger"
    }
}

/// An agent in the overview's "recently updated" list.
#[derive(Debug, Clone)]
pub struct RecentAgent {
    pub name: String,
    pub slug: String,
    pub model: String,
    pub unavailable: bool,
    pub disabled: bool,
}

impl RecentAgent {
    /// `(.status--* modifier, message id)` of the agent's state.
    pub fn status(&self) -> (&'static str, &'static str) {
        if self.disabled {
            ("idle", "agents-status-disabled")
        } else if self.unavailable {
            ("bad", "agents-status-key-invalid")
        } else {
            ("ok", "agents-status-active")
        }
    }
}

/// Everything the chrome and overview derive from live data.
pub struct WsStatus {
    pub bot_info: Option<BotInfo>,
    pub bot: BotBadge,
    pub allowed_guilds: Vec<String>,
    pub agents_active: usize,
    pub agents_disabled: usize,
    /// Most recently updated agents.
    pub recent_agents: Vec<RecentAgent>,
    /// IDs of enabled agents whose model is not available, sorted.
    pub unavailable: Vec<String>,
    /// Number of enabled agents with internet access.
    pub egress_agents: usize,
    /// The platform disabled internet access for every agent (its egress
    /// probe failed, gvisor-sandbox D7).
    pub egress_unavailable: bool,
    pub checklist: Checklist,
    /// The inputs of `checklist` (the setup page derives the own-bot
    /// checklist of a `shared` mode workspace from them).
    pub facts: SetupFacts,
    pub quota: Quota,
    /// Set when the workspace is shown in `shared` mode.
    pub shared: Option<SharedState>,
}

impl WsStatus {
    /// Servers the bot serves for the workspace: claims in `shared` mode,
    /// allowed servers otherwise.
    pub fn server_count(&self) -> usize {
        self.shared
            .as_ref()
            .map_or(self.allowed_guilds.len(), |s| s.claims.len())
    }

    /// The bot name the overview shows: the platform's for a `shared` mode
    /// workspace once it claimed a server.
    pub fn bot_name(&self) -> Option<String> {
        match &self.shared {
            Some(s) => (!s.claims.is_empty()).then(|| super::PRODUCT_NAME.to_owned()),
            None => self.bot_info.as_ref().map(|b| b.bot_name.clone()),
        }
    }

    pub async fn load(app: &App, tenant: &Tenant, tr: Tr) -> Result<Self, StoreError> {
        let ts = app.store().tenant(tenant.id);
        let bot_info = ts.bot().await?;
        let live = app.deps.bot_status.status(tenant.id);
        let live_unknown = app.deps.bot_status.status_unknown(tenant.id);
        let shared = shared_state(app, tenant.id).await?;
        let allowed_guilds = ts.guilds().await?;
        let mut agents = ts.list_agents().await?;
        let agents_disabled = agents.iter().filter(|a| a.definition.disabled).count();
        let agents_active = agents.len() - agents_disabled;
        let key_infos = ts.model_keys().await?;
        let keys: Vec<agents_store::KeyProvider> = key_infos.iter().map(|k| k.provider).collect();
        // Needs attention: runs with a workspace key marked invalid
        // (platform-fixed-model D5). Without a key, agents use the platform
        // model and need nothing.
        let broken = |a: &agents_store::AgentRecord| {
            !a.definition.disabled
                && app
                    .invalid_key_for(&a.definition.model, &key_infos)
                    .is_some()
        };
        let mut unavailable: Vec<String> = agents
            .iter()
            .filter(|a| broken(a))
            .map(|a| a.slug().to_string())
            .collect();
        unavailable.sort();
        let egress_agents = agents
            .iter()
            .filter(|a| !a.definition.disabled && a.definition.network == NetworkMode::Egress)
            .count();
        let egress_unavailable = app.deps.egress.egress_status().is_unavailable();
        agents.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        let recent_agents = agents
            .iter()
            .take(3)
            .map(|a| RecentAgent {
                name: a.definition.name.clone(),
                slug: a.slug().to_string(),
                model: app
                    .effective(&a.definition.model, a.definition.effort, &keys)
                    .model
                    .to_owned(),
                unavailable: broken(a),
                disabled: a.definition.disabled,
            })
            .collect();
        let line_facts = line::setup_facts(app, tenant.id).await?;
        let facts = SetupFacts {
            mode: if shared.is_some() {
                SetupMode::Shared
            } else {
                SetupMode::Own
            },
            bot: bot_info.as_ref().map(|b| b.status),
            // A stale report is no live state: no step is marked from it.
            live_state: (!live_unknown).then_some(live.state),
            bot_guilds: live.guilds.iter().map(|g| g.id.clone()).collect(),
            allowed_guilds: allowed_guilds.clone(),
            claims: shared.as_ref().map_or(0, |s| s.claims.len()),
            capacity_full: shared.as_ref().is_some_and(|s| s.capacity_full),
            agents: agents.len(),
            // LINE groups are the LINE path's channels, not Discord's.
            bindings: ts
                .count_channel_bindings()
                .await?
                .saturating_sub(line_facts.as_ref().map_or(0, |l| l.bindings)),
            line: line_facts.map(|l| LineSetup {
                groups: l.groups,
                bound: l.bound,
            }),
        };
        let ws_url = format!("/console/w/{}", tenant.id);
        let now = app.now();
        // Only the platform's credentials count toward the quota (BYOK D7);
        // the quota is the paying account's (billing-accounts).
        let quota = load_quota(
            app.store(),
            tenant.id,
            default_quota(&app.deps.tenants),
            now,
        )
        .await?;
        let bot = match &shared {
            Some(s) => shared_badge(tenant.status, s, tr),
            None => own_badge(tenant.status, bot_info.as_ref(), &live, live_unknown, tr),
        };
        Ok(Self {
            bot,
            bot_info,
            allowed_guilds,
            agents_active,
            agents_disabled,
            recent_agents,
            unavailable,
            egress_agents,
            egress_unavailable,
            checklist: checklist(&facts, &ws_url, tr),
            facts,
            quota,
            shared,
        })
    }

    /// Banners by severity, at most three (`docs/console-ux.md` §7.4).
    pub fn alerts(&self, ws_url: &str, tr: Tr) -> Vec<AlertView> {
        let mut out = Vec::new();
        match self.bot.state {
            Some(BotConnectionState::Invalid) => out.push(AlertView {
                kind: AlertKind::Bot,
                tone: "danger",
                icon: "!",
                title: tr.t("alert-bot-invalid-title"),
                body: tr.t("alert-bot-invalid"),
                action: Some((
                    tr.t("alert-bot-invalid-action"),
                    format!("{ws_url}/bot#token"),
                )),
            }),
            Some(BotConnectionState::IntentMissing) => out.push(AlertView {
                kind: AlertKind::Bot,
                tone: "warning",
                icon: "!",
                title: tr.t("alert-intent-missing-title"),
                body: tr.t("alert-intent-missing"),
                action: Some((
                    tr.t("alert-intent-missing-action"),
                    format!("{ws_url}/setup#intent"),
                )),
            }),
            _ => {}
        }
        let q = &self.quota;
        let account_exhausted = q.spent_micros >= q.quota_micros.saturating_add(q.topup_micros);
        if q.sublimit_reached && !account_exhausted {
            out.push(AlertView {
                kind: AlertKind::Quota,
                tone: "danger",
                icon: "!",
                title: tr.t("alert-quota-sublimit-title"),
                body: tr.t2(
                    "alert-quota-sublimit",
                    "limit",
                    view::usd(q.sublimit_micros.unwrap_or(0)),
                    "resetDate",
                    &q.reset,
                ),
                action: Some((tr.t("overview-usage-view"), format!("{ws_url}/usage"))),
            });
        } else if q.exhausted {
            out.push(AlertView {
                kind: AlertKind::Quota,
                tone: "danger",
                icon: "!",
                title: tr.t("alert-quota-exhausted-title"),
                body: tr.t2(
                    if q.has_topups {
                        "alert-quota-exhausted-topup"
                    } else {
                        "alert-quota-exhausted"
                    },
                    "quota",
                    view::usd(q.quota_micros),
                    "resetDate",
                    &q.reset,
                ),
                action: Some((tr.t("overview-usage-view"), format!("{ws_url}/usage"))),
            });
        } else if q.on_topup {
            out.push(AlertView {
                kind: AlertKind::Quota,
                tone: "info",
                icon: "i",
                title: tr.t("alert-quota-on-topup-title"),
                body: tr.t3(
                    "alert-quota-on-topup",
                    "quota",
                    view::usd(q.quota_micros),
                    "remaining",
                    view::usd(q.topup_remaining_micros()),
                    "resetDate",
                    &q.reset,
                ),
                action: Some((tr.t("overview-usage-view"), format!("{ws_url}/usage"))),
            });
        } else if q.warning {
            out.push(AlertView {
                kind: AlertKind::Quota,
                tone: "warning",
                icon: "!",
                title: tr.n("alert-quota-warning-title", "percent", q.percent),
                body: tr.t3(
                    "alert-quota-warning",
                    "remaining",
                    view::usd(q.quota_micros - q.spent_micros),
                    "quota",
                    view::usd(q.quota_micros),
                    "resetDate",
                    &q.reset,
                ),
                action: Some((tr.t("overview-usage-view"), format!("{ws_url}/usage"))),
            });
        }
        if self.egress_unavailable && self.egress_agents > 0 {
            out.push(AlertView {
                kind: AlertKind::Egress,
                tone: "warning",
                icon: "!",
                title: tr.t("alert-egress-unavailable-title"),
                body: tr.n("alert-egress-unavailable", "count", self.egress_agents),
                action: Some((
                    tr.t("alert-egress-unavailable-action"),
                    format!("{ws_url}/agents"),
                )),
            });
        }
        if !self.unavailable.is_empty() {
            let count = self.unavailable.len();
            out.push(AlertView {
                kind: AlertKind::Model,
                tone: "danger",
                icon: "!",
                title: tr.n("alert-key-invalid-title", "count", count),
                body: tr.n("alert-key-invalid", "count", count),
                action: Some((
                    tr.t("alert-key-invalid-action"),
                    format!("{ws_url}/settings#model-keys"),
                )),
            });
        }
        out.truncate(3);
        out
    }
}

// ----- pages ------------------------------------------------------------------

#[derive(Template)]
#[template(path = "console/overview.html")]
pub struct OverviewPage {
    pub shell: Shell,
    pub ws_url: String,
    pub alerts: Vec<AlertView>,
    pub checklist: Option<Checklist>,
    pub progress: String,
    pub bot: BotBadge,
    pub bot_name: Option<String>,
    pub servers: usize,
    pub agents_active: usize,
    pub agents_disabled: usize,
    /// Enabled agents whose model is not available.
    pub agents_unavailable: usize,
    pub recent_agents: Vec<RecentAgent>,
    pub quota: QuotaView,
    /// This month's spending and the quota, formatted.
    pub quota_spent: String,
    pub quota_total: String,
    pub support_url: Option<String>,
    /// Every pending schedule proposal of the workspace, oldest first.
    pub proposals: Vec<schedules::OverviewProposal>,
    /// The soonest runs of enabled agents' unpaused schedules.
    pub upcoming: Vec<schedules::UpcomingRow>,
}

impl OverviewPage {
    /// Nothing needs attention: no banner, setup done, no proposal.
    pub fn all_good(&self) -> bool {
        self.alerts.is_empty() && self.checklist.is_none() && self.pending_total() == 0
    }

    /// Pending schedule proposals (skill changes apply directly,
    /// skill-direct-apply D7).
    pub fn pending_total(&self) -> usize {
        self.proposals.len()
    }

    /// The agents summary links to the "needs attention" filter when an
    /// enabled agent runs with an invalid workspace key.
    pub fn agents_href(&self) -> String {
        if self.agents_unavailable > 0 {
            format!("{}/agents?filter=attention", self.ws_url)
        } else {
            format!("{}/agents", self.ws_url)
        }
    }
}

/// Most upcoming schedules on the overview.
pub const UPCOMING_LIMIT: usize = 5;

/// `GET /console/w/{ws}`.
pub(crate) async fn overview(ws: Ws) -> Response {
    let status = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let tr = ws.tr();
    let ws_url = ws.url("");
    let proposals = match schedules::overview_proposals(&ws).await {
        Ok(p) => p,
        Err(e) => return ws.internal_error(&e).await,
    };
    let upcoming = match schedules::upcoming(&ws, UPCOMING_LIMIT).await {
        Ok(u) => u,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("overview", &status).await;
    let page = OverviewPage {
        proposals,
        upcoming,
        alerts: status.alerts(&ws_url, tr),
        checklist: (!status.checklist.complete()).then(|| status.checklist.clone()),
        progress: status.checklist.progress(tr),
        bot: status.bot.clone(),
        bot_name: status.bot_name(),
        servers: status.server_count(),
        agents_active: status.agents_active,
        agents_disabled: status.agents_disabled,
        agents_unavailable: status.unavailable.len(),
        recent_agents: status.recent_agents.clone(),
        quota: QuotaView::new(&status.quota, tr),
        quota_spent: view::usd(status.quota.spent_micros),
        quota_total: view::usd(status.quota.quota_micros),
        support_url: status
            .quota
            .exhausted
            .then(|| ws.app.deps.support_url.clone())
            .flatten(),
        ws_url,
        shell,
    };
    render(StatusCode::OK, &page)
}

/// Heading state of a guide section (`docs/console-ux.md` §5.3).
#[derive(Debug, Clone)]
pub struct GuideStep {
    pub class: &'static str,
    pub icon: String,
    pub status: String,
    pub tone: &'static str,
}

impl GuideStep {
    fn new(number: usize, step: &Step) -> Self {
        let (class, icon, tone) = match step.state {
            StepState::Done => ("step--done", "✓".to_owned(), "success"),
            StepState::Todo => ("", number.to_string(), "neutral"),
            StepState::Problem => ("step--problem", "!".to_owned(), "danger"),
        };
        Self {
            class,
            icon,
            status: step.status.clone(),
            tone,
        }
    }
}

#[derive(Template)]
#[template(path = "console/setup.html")]
pub struct SetupPage {
    pub shell: Shell,
    pub ws_url: String,
    pub checklist: Checklist,
    pub progress: String,
    /// Headings of the seven guide sections.
    pub guide_steps: Vec<GuideStep>,
    pub bot: BotBadge,
    pub bot_name: Option<String>,
    pub intent_on: bool,
    /// Servers the bot is in but that are not allowed (id, name).
    pub unallowed: Vec<(String, String)>,
    /// ID used in the `/agent bind` example.
    pub bind_slug: String,
    // Parameters of the shared token form and invite section.
    pub invite_url: Option<String>,
    pub permissions: Vec<String>,
    pub guide: bool,
    pub registered: bool,
    pub from_setup: bool,
    pub errors: super::view::FormErrors,
    /// Load `static/setup.js` (live progress) while unfinished. Off for the
    /// own-bot guide shown to a `shared` workspace (`?mode=own`), whose six
    /// steps differ from the progress endpoint's checklist.
    pub live_progress: bool,
}

impl SetupPage {
    pub fn step(&self, i: usize) -> &GuideStep {
        &self.guide_steps[i]
    }

    /// Heading state of the shared invite section (guide section 4).
    pub fn invite_step(&self) -> Option<&GuideStep> {
        self.guide_steps.get(3)
    }
}

/// The three-section guide of a `shared` mode workspace (shared-discord-bot
/// D9): join Discord, create an agent, connect a channel.
#[derive(Template)]
#[template(path = "console/setup_shared.html")]
pub struct SharedSetupPage {
    pub shell: Shell,
    pub ws_url: String,
    pub checklist: Checklist,
    pub progress: String,
    pub guide_steps: Vec<GuideStep>,
    pub shared: SharedState,
    pub bind_slug: String,
}

impl SharedSetupPage {
    pub fn step(&self, i: usize) -> &GuideStep {
        &self.guide_steps[i]
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct SetupQuery {
    /// `own`: a `shared` mode workspace looks at the own-bot guide (the
    /// shared bot is full, or the admin prefers their own bot).
    mode: Option<String>,
}

fn bind_slug(ws: &Ws) -> String {
    ws.app
        .deps
        .directory
        .list(ws.tenant.id)
        .first()
        .map_or_else(|| "writer".to_owned(), |a| a.id.to_string())
}

/// `GET /console/w/{ws}/setup`: the checklist and the step-by-step guide
/// with the token form, invite link and one-click "allow" buttons inline;
/// in `shared` mode the three-step guide with the "Join Discord" button.
/// `GET /console/w/{ws}/setup/progress`: the setup checklist's progress as
/// JSON (`{"done":n,"total":m}`), polled by `static/setup.js` so the guide
/// updates when a step completes elsewhere (e.g. `/agent bind` in Discord).
pub(crate) async fn setup_progress(ws: Ws) -> Response {
    #[derive(serde::Serialize)]
    struct Progress {
        done: usize,
        total: usize,
    }
    let status = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    // Both paths count, so a step done on LINE also updates the guide.
    let c = &status.checklist;
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        axum::Json(Progress {
            done: c.poll_done(),
            total: c.steps.len() + c.line_steps.len(),
        }),
    )
        .into_response()
}

pub(crate) async fn setup(ws: Ws, Query(q): Query<SetupQuery>) -> Response {
    let mut status = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let tr = ws.tr();
    let own_guide = q.mode.as_deref() == Some("own");
    let shell = ws.shell("setup", &status).await;
    if let Some(shared) = status.shared.clone() {
        if !own_guide {
            let steps = &status.checklist.steps;
            let guide_steps = (0..steps.len())
                .map(|i| GuideStep::new(i + 1, &steps[i]))
                .collect();
            return render(
                StatusCode::OK,
                &SharedSetupPage {
                    shell,
                    ws_url: ws.url(""),
                    progress: status.checklist.progress(tr),
                    guide_steps,
                    shared,
                    bind_slug: bind_slug(&ws),
                    checklist: status.checklist,
                },
            );
        }
        // The own-bot guide of a `shared` mode workspace: its six steps.
        let facts = SetupFacts {
            mode: SetupMode::Own,
            ..status.facts.clone()
        };
        status.checklist = checklist(&facts, &ws.url(""), tr);
    }
    let live = ws.app.deps.bot_status.status(ws.tenant.id);
    let unallowed = live
        .guilds
        .iter()
        .filter(|g| !status.allowed_guilds.contains(&g.id))
        .map(|g| (g.id.clone(), g.name.clone()))
        .collect();
    let bind_slug = bind_slug(&ws);
    // Guide sections 1-7 onto checklist items: 1 and 3 → item 1, 2 → 2,
    // 4-7 → 3-6.
    let steps = &status.checklist.steps;
    let guide_steps = [0, 1, 0, 2, 3, 4, 5]
        .iter()
        .enumerate()
        .map(|(i, item)| GuideStep::new(i + 1, &steps[*item]))
        .collect();
    render(
        StatusCode::OK,
        &SetupPage {
            shell,
            ws_url: ws.url(""),
            progress: status.checklist.progress(tr),
            guide_steps,
            intent_on: status.bot.state != Some(BotConnectionState::IntentMissing),
            bot_name: status.bot_info.as_ref().map(|b| b.bot_name.clone()),
            invite_url: status
                .bot_info
                .as_ref()
                .map(|b| bot::invite_url(&b.application_id, None)),
            registered: status.bot_info.is_some(),
            permissions: bot::invite_permissions(tr),
            guide: true,
            from_setup: true,
            errors: super::view::FormErrors::default(),
            live_progress: status.shared.is_none() && !status.checklist.complete(),
            bot: status.bot.clone(),
            checklist: status.checklist,
            unallowed,
            bind_slug,
        },
    )
}

#[derive(Template)]
#[template(path = "console/suspended.html")]
pub struct SuspendedPage {
    pub shell: Shell,
    pub ws_id: String,
    pub support_url: Option<String>,
}

async fn suspended(
    app: &App,
    ctx: &ReqCtx,
    session: &Session,
    tenant: &Tenant,
    status: StatusCode,
) -> Response {
    let shell = Shell::signed_in(app, ctx, session).await;
    render(
        status,
        &SuspendedPage {
            shell,
            ws_id: tenant.id.to_string(),
            support_url: app.deps.support_url.clone(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::super::Lang;
    use super::*;

    fn facts() -> SetupFacts {
        SetupFacts::default()
    }

    #[test]
    fn checklist_empty_workspace() {
        let c = checklist(&facts(), "/w", Tr::new(Lang::En));
        assert_eq!(c.done(), 0);
        assert!(c.steps[0].current);
        assert!(!c.complete());
    }

    #[test]
    fn checklist_complete_and_degraded() {
        let mut f = SetupFacts {
            bot: Some(BotStatus::Active),
            live_state: Some(BotConnectionState::Connected),
            bot_guilds: vec!["1".into()],
            allowed_guilds: vec!["1".into()],
            agents: 1,
            bindings: 1,
            ..SetupFacts::default()
        };
        let tr = Tr::new(Lang::En);
        assert!(checklist(&f, "/w", tr).complete());
        f.bot = Some(BotStatus::Invalid);
        let c = checklist(&f, "/w", tr);
        assert_eq!(c.steps[0].state, StepState::Problem);
        assert!(c.steps[0].current);
        // A broken step offers the repair, not the first-time action.
        assert_eq!(c.steps[0].action_href, "/w/bot#token");
        assert_eq!(c.steps[0].action_label, tr.t("alert-bot-invalid-action"));
        f.bot = Some(BotStatus::IntentMissing);
        let c = checklist(&f, "/w", tr);
        assert_eq!(c.steps[1].state, StepState::Problem);
        assert_eq!(c.steps[1].action_href, "/w/setup#intent");
        f.bot = Some(BotStatus::Active);
        f.allowed_guilds = vec!["2".into()];
        let c = checklist(&f, "/w", tr);
        assert_eq!(c.steps[3].state, StepState::Todo);
        assert_eq!(c.done(), 5);
    }

    // shared-discord-bot 3.4 (web-console "依 bot 模式的設定指引").
    #[test]
    fn shared_checklist_new_workspace_has_three_steps_starting_with_join() {
        let tr = Tr::new(Lang::En);
        let f = SetupFacts {
            mode: SetupMode::Shared,
            ..SetupFacts::default()
        };
        let c = checklist(&f, "/w", tr);
        assert_eq!(c.steps.len(), 3);
        assert_eq!(c.done(), 0);
        assert_eq!(
            c.progress(tr),
            tr.n2("setup-progress", "done", 0, "total", 3)
        );
        assert_eq!(c.steps[0].title, tr.t("setup-step-join"));
        assert!(c.steps[0].current);
        assert_eq!(c.steps[0].action_href, "/w/discord/install");
        assert_eq!(c.steps[0].action_label, tr.t("setup-step-join-action"));
        // No token or intent step.
        for s in &c.steps {
            assert_ne!(s.title, tr.t("setup-step-token"));
            assert_ne!(s.title, tr.t("setup-step-intent"));
        }
        assert_eq!(c.steps[1].title, tr.t("setup-step-agent"));
        assert_eq!(c.steps[2].title, tr.t("setup-step-bind"));
    }

    #[test]
    fn shared_checklist_after_install_points_to_the_agent() {
        let tr = Tr::new(Lang::En);
        let mut f = SetupFacts {
            mode: SetupMode::Shared,
            claims: 1,
            ..SetupFacts::default()
        };
        let c = checklist(&f, "/w", tr);
        assert_eq!(c.steps[0].state, StepState::Done);
        assert!(c.steps[1].current);
        assert_eq!(c.steps[1].action_href, "/w/agents/new?from=setup");
        // Claims count even when the shared bot is full.
        f.capacity_full = true;
        assert_eq!(checklist(&f, "/w", tr).steps[0].state, StepState::Done);
        f.agents = 1;
        f.bindings = 2;
        assert!(checklist(&f, "/w", tr).complete());
    }

    #[test]
    fn shared_checklist_capacity_full_guides_to_own_bot() {
        let tr = Tr::new(Lang::En);
        let f = SetupFacts {
            mode: SetupMode::Shared,
            capacity_full: true,
            ..SetupFacts::default()
        };
        let c = checklist(&f, "/w", tr);
        assert_eq!(c.steps.len(), 3);
        assert_eq!(c.steps[0].state, StepState::Problem);
        assert_eq!(c.steps[0].status, tr.t("setup-status-full"));
        assert_eq!(c.steps[0].action_href, "/w/setup?mode=own");
        assert_eq!(c.steps[0].action_label, tr.t("setup-step-join-full-action"));
        // The own-bot guide is the six-step checklist.
        let own = SetupFacts {
            mode: SetupMode::Own,
            ..f
        };
        assert_eq!(checklist(&own, "/w", tr).steps.len(), 6);
    }

    #[test]
    fn quota_thresholds() {
        let now = "2026-11-15T00:00:00Z".parse().unwrap();
        let q = Quota::new(39_000_000, 50_000_000, now);
        assert!(!q.warning && !q.exhausted);
        let q = Quota::new(40_000_000, 50_000_000, now);
        assert!(q.warning && !q.exhausted);
        assert_eq!(q.percent, 80);
        let q = Quota::new(50_000_000, 50_000_000, now);
        assert!(q.exhausted);
        let q = Quota::new(52_000_000, 50_000_000, now);
        assert_eq!((q.percent, q.width()), (104, 100));
        assert_eq!(q.reset, "2026-12-01");
        assert!(Quota::new(0, 0, now).exhausted);
    }
}
