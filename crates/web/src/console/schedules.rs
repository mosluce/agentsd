//! An agent's schedules and schedule proposals (agent-schedules design D6).
//!
//! The agent page's schedules tab (`GET /console/w/{ws}/agents/{agent}/schedules`)
//! shows a section built by [`section`]: the schedules with their last run and
//! delivery failure, the pending proposals (the same content as the Discord
//! proposal card) with approve / reject buttons, and the proposals decided
//! or expired in the last [`HISTORY_DAYS`] days. Schedule pages live under
//! `/console/w/{ws}/agents/{agent}/schedules/...` and proposal decisions
//! under `/console/w/{ws}/agents/{agent}/proposals/{id}/...`.
//!
//! Everything goes through the platform's [`ScheduleService`] (the same
//! validation as `/schedule` and the agents' proposals) with the signed-in
//! member as [`Actor::Member`]; console members are workspace admins, so
//! their changes apply directly. A schedule or proposal of another agent
//! or workspace is the shared 404 page. Deciding a proposal here is
//! broadcast as a [`agents_scheduler::ProposalEvent`], which the Discord
//! side uses to update the proposal card and reply in its thread.

use std::collections::HashMap;

use agents_core::AgentSpec;
use agents_scheduler::{
    Actor, CronSchedule, DecisionSource, ProposalOutcome, ScheduleChanges, ScheduleDelivery,
    ScheduleDraftInput, ScheduleError, ScheduleInfo, ScheduleService, ScheduleStatus, SkipReason,
};
use agents_store::{
    DeliveryStatus, ProposalFailure, ProposalKind, ProposalStatus, RunStatus, ScheduleDraft,
    ScheduleProposal, ScheduleRun,
};
use askama::Template;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Duration, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Deserialize;

use super::agents::find;
use super::line::LINE_CHANNEL_KIND;
use super::view::{Flash, FormErrors, Shell, render};
use super::workspace::Ws;
use super::{Message, Tr};

/// Adapter kind of Discord destinations (channel bindings and direct
/// messages).
pub const DISCORD: &str = agents_channel_discord::KIND;
/// Longest schedule prompt accepted in the console (Unicode characters).
pub const PROMPT_MAX: usize = 4_000;
/// How far back the proposal history goes.
pub const HISTORY_DAYS: i64 = 30;
/// Most proposals shown in the history.
const HISTORY_LIMIT: u32 = 50;

/// Delivery select value: a direct message to the signed-in member.
const DELIVERY_DM: &str = "dm";
/// Delivery select value prefix: a channel bound to the agent.
const DELIVERY_CHANNEL: &str = "channel:";
/// Delivery select value (edit only): keep the current destination, which
/// the member could not choose themselves (a direct message to someone
/// else, or a channel that is no longer bound).
const DELIVERY_KEEP: &str = "keep";

fn service(ws: &Ws) -> ScheduleService {
    ws.app.deps.scheduler.service(ws.tenant.id)
}

fn actor(ws: &Ws) -> Actor {
    Actor::Member(ws.session.user_id.clone())
}

/// The agent page's schedules tab (console-visual-redesign D10).
fn agent_url(slug: &str) -> String {
    format!("/agents/{slug}/schedules")
}

// ----- formatting -------------------------------------------------------------

/// `2026-11-10 09:00` in the time's own zone.
fn local_time<Z: TimeZone>(at: &DateTime<Z>) -> String
where
    Z::Offset: std::fmt::Display,
{
    at.format("%Y-%m-%d %H:%M").to_string()
}

/// `2026-11-10 09:00 UTC`.
pub(crate) fn utc_time(at: DateTime<Utc>) -> String {
    format!("{} UTC", local_time(&at))
}

/// `at` in the zone `timezone` (UTC if unknown).
fn in_zone(at: DateTime<Utc>, timezone: &str) -> String {
    let tz = timezone.parse::<Tz>().unwrap_or(Tz::UTC);
    local_time(&at.with_timezone(&tz))
}

/// `90` → `1m 30s`, `3600` → `1h`.
fn duration_text(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    let parts: Vec<String> = [(h, "h"), (m, "m"), (s, "s")]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n}{unit}"))
        .collect();
    if parts.is_empty() {
        "0s".to_owned()
    } else {
        parts.join(" ")
    }
}

/// Display names of console users, by Discord user id; unknown users are
/// shown by id. Also the names of the workspace's LINE groups (by group
/// id), which are shown instead of their ids.
pub(crate) struct Names {
    me: String,
    known: HashMap<String, String>,
    line_groups: HashMap<String, String>,
    /// Names of the workspace's console sessions, by id (console-webchat).
    console_sessions: HashMap<String, String>,
}

impl Names {
    pub(crate) async fn load<'a>(ws: &Ws, ids: impl IntoIterator<Item = &'a str>) -> Self {
        let mut known = HashMap::new();
        for id in ids {
            if known.contains_key(id) {
                continue;
            }
            let name = ws
                .app
                .person_name(id)
                .await
                .filter(|n| !n.trim().is_empty());
            if let Some(name) = name {
                known.insert(id.to_owned(), name);
            }
        }
        // Only the workspace's own claims; a released group shows its id.
        let line_groups = match ws.store().line_group_claims().await {
            Ok(claims) => claims
                .into_iter()
                .map(|c| (c.group_id, c.group_name))
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "cannot list LINE groups for schedule destinations");
                HashMap::new()
            }
        };
        let console_sessions = match ws.store().console_sessions().await {
            Ok(sessions) => sessions
                .into_iter()
                .filter_map(|t| Some((t.id, t.name?)))
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "cannot list console sessions for schedule destinations");
                HashMap::new()
            }
        };
        Self {
            me: ws.session.user_id.clone(),
            known,
            line_groups,
            console_sessions,
        }
    }

    pub(crate) fn get(&self, id: &str) -> String {
        self.known.get(id).cloned().unwrap_or_else(|| id.to_owned())
    }

    /// How a channel destination is named: a LINE group by its claimed
    /// name, anything else by its id.
    /// The claimed name of the workspace's LINE group `id` (its id when
    /// unknown or released).
    pub(crate) fn line_group(&self, id: &str) -> String {
        self.line_groups
            .get(id)
            .map(|n| n.trim())
            .filter(|n| !n.is_empty())
            .unwrap_or(id)
            .to_owned()
    }

    pub(crate) fn channel(&self, kind: &str, id: &str) -> String {
        if kind == agents_store::CONSOLE_CHANNEL_KIND {
            let name = self
                .console_sessions
                .get(id)
                .map(String::as_str)
                .unwrap_or(id);
            return format!("Console: # {name}");
        }
        if kind != LINE_CHANNEL_KIND {
            return id.to_owned();
        }
        let name = self
            .line_groups
            .get(id)
            .map(|n| n.trim())
            .filter(|n| !n.is_empty())
            .unwrap_or(id);
        format!("LINE: {name}")
    }
}

fn delivery_text(d: &ScheduleDelivery, names: &Names, tr: Tr) -> String {
    match d {
        ScheduleDelivery::Channel {
            channel_kind,
            channel_id,
        } => tr.t1(
            "schedules-delivery-channel",
            "channel",
            names.channel(channel_kind, channel_id),
        ),
        ScheduleDelivery::DirectMessage { user_id, .. } if *user_id == names.me => {
            tr.t("schedules-delivery-dm-you")
        }
        ScheduleDelivery::DirectMessage { user_id, .. } => {
            tr.t1("schedules-delivery-dm", "name", names.get(user_id))
        }
    }
}

fn stored_delivery_text(kind: &str, key: &str, names: &Names, tr: Tr) -> String {
    delivery_text(&ScheduleDelivery::from_stored(kind, key), names, tr)
}

// ----- the agent page's section ----------------------------------------------

/// The last run of a schedule.
pub struct LastRunView {
    pub when: String,
    pub result: String,
    pub tone: &'static str,
    /// The result did not reach its destination: why.
    pub delivery_error: Option<String>,
}

fn last_run_view(run: &ScheduleRun, timezone: &str, tr: Tr) -> LastRunView {
    let (key, tone) = match run.status {
        RunStatus::Running => ("schedules-run-running", "info"),
        RunStatus::Succeeded => ("schedules-run-succeeded", "success"),
        RunStatus::Failed => ("schedules-run-failed", "danger"),
        RunStatus::Skipped => ("schedules-run-skipped", "neutral"),
    };
    let delivery_error = match &run.delivery {
        Some(DeliveryStatus::Failed { error }) => Some(if error.trim().is_empty() {
            tr.t("schedules-delivery-failed-unknown")
        } else {
            error.clone()
        }),
        _ => None,
    };
    LastRunView {
        when: in_zone(run.started_at, timezone),
        result: tr.t(key),
        tone,
        delivery_error,
    }
}

/// One schedule in the list.
pub struct ScheduleRow {
    pub id: String,
    pub cron: String,
    pub timezone: String,
    pub prompt: String,
    pub delivery: String,
    pub paused: bool,
    pub status: String,
    pub tone: &'static str,
    pub next_run: String,
    pub last_run: Option<LastRunView>,
}

fn schedule_row(s: &ScheduleInfo, names: &Names, tr: Tr) -> ScheduleRow {
    let paused = s.status == ScheduleStatus::Paused;
    ScheduleRow {
        id: s.id.to_string(),
        cron: s.cron.clone(),
        timezone: s.timezone.clone(),
        prompt: s.prompt.clone(),
        delivery: delivery_text(&s.delivery, names, tr),
        paused,
        status: tr.t(if paused {
            "schedules-status-paused"
        } else {
            "schedules-status-active"
        }),
        tone: if paused { "neutral" } else { "success" },
        next_run: local_time(&s.next_run_at),
        last_run: s
            .last_run
            .as_ref()
            .map(|r| last_run_view(r, &s.timezone, tr)),
    }
}

/// One line of a proposal's content: a field and its value, with the
/// value before the change for changed fields of an update.
pub struct ProposalField {
    pub label: String,
    pub value: String,
    pub before: Option<String>,
    /// Shown as preformatted, wrapped text (the prompt).
    pub long: bool,
    /// Shown in a monospace font (cron, time zone).
    pub mono: bool,
}

/// A pending proposal, with the content of its Discord card.
pub struct ProposalView {
    pub id: String,
    pub title: String,
    pub requester: String,
    pub created: String,
    pub expires: String,
    pub fields: Vec<ProposalField>,
}

fn kind_key(kind: ProposalKind) -> &'static str {
    match kind {
        ProposalKind::Create => "proposals-kind-create",
        ProposalKind::Update => "proposals-kind-update",
        ProposalKind::Delete => "proposals-kind-delete",
        ProposalKind::Resume => "proposals-kind-resume",
    }
}

fn failure_key(f: ProposalFailure) -> &'static str {
    match f {
        ProposalFailure::TargetMissing => "proposals-failure-target-missing",
        ProposalFailure::LimitReached => "proposals-failure-limit",
        ProposalFailure::ChannelNotBound => "proposals-failure-channel",
        ProposalFailure::Invalid => "proposals-failure-invalid",
    }
}

/// The next run of `draft` after `now`, in its zone (if it is valid).
fn draft_next_run(draft: &ScheduleDraft, now: DateTime<Utc>) -> Option<String> {
    CronSchedule::parse(&draft.cron, &draft.timezone)
        .ok()?
        .next_after(now)
        .map(|t| format!("{} ({})", local_time(&t), draft.timezone))
}

/// The card content of a proposal: the proposed schedule (create), each
/// field before and after (update), or the schedule it is about (delete,
/// resume), and the next run once applied.
fn proposal_fields(
    p: &ScheduleProposal,
    names: &Names,
    tr: Tr,
    now: DateTime<Utc>,
) -> Vec<ProposalField> {
    let draft = p.payload.draft.as_ref();
    let before = p.payload.before.as_ref().map(|b| &b.settings);
    // The settings shown: the proposed ones, else the current ones.
    let Some(shown) = draft.or(before) else {
        return Vec::new();
    };
    let diff = |pick: fn(&ScheduleDraft) -> String| -> (String, Option<String>) {
        let after = pick(shown);
        let prev = match (p.kind, before) {
            (ProposalKind::Update, Some(b)) if pick(b) != after => Some(pick(b)),
            _ => None,
        };
        (after, prev)
    };
    let field =
        |label: &str, (value, before): (String, Option<String>), long, mono| ProposalField {
            label: tr.t(label),
            value,
            before,
            long,
            mono,
        };
    let mut fields = vec![
        field(
            "schedules-field-prompt",
            diff(|d| d.prompt.clone()),
            true,
            false,
        ),
        field(
            "schedules-field-cron",
            diff(|d| d.cron.clone()),
            false,
            true,
        ),
        field(
            "schedules-field-timezone",
            diff(|d| d.timezone.clone()),
            false,
            true,
        ),
    ];
    let delivery_after = stored_delivery_text(&shown.channel_kind, &shown.channel_key, names, tr);
    let delivery_before = match (p.kind, before) {
        (ProposalKind::Update, Some(b))
            if (b.channel_kind.as_str(), b.channel_key.as_str())
                != (shown.channel_kind.as_str(), shown.channel_key.as_str()) =>
        {
            Some(stored_delivery_text(
                &b.channel_kind,
                &b.channel_key,
                names,
                tr,
            ))
        }
        _ => None,
    };
    fields.push(field(
        "schedules-field-delivery",
        (delivery_after, delivery_before),
        false,
        false,
    ));
    if p.kind != ProposalKind::Delete
        && let Some(next) = draft_next_run(shown, now)
    {
        fields.push(field(
            "proposals-field-next-run",
            (next, None),
            false,
            false,
        ));
    }
    fields
}

fn proposal_view(p: &ScheduleProposal, names: &Names, tr: Tr, now: DateTime<Utc>) -> ProposalView {
    let mut title = tr.t(kind_key(p.kind));
    if let Some(target) = p.target {
        title = format!("{title} · {target}");
    }
    ProposalView {
        id: p.id.to_string(),
        title,
        requester: names.get(&p.requested_by),
        created: utc_time(p.created_at),
        expires: utc_time(p.expires_at),
        fields: proposal_fields(p, names, tr, now),
    }
}

/// A decided or expired proposal.
pub struct HistoryRow {
    pub kind: String,
    pub prompt: String,
    pub requester: String,
    pub created: String,
    pub decider: String,
    pub decided: String,
    pub result: String,
    pub tone: &'static str,
    pub reason: Option<String>,
}

fn history_row(p: &ScheduleProposal, names: &Names, tr: Tr) -> HistoryRow {
    let (key, tone) = match p.status {
        ProposalStatus::Approved => ("proposals-status-approved", "success"),
        ProposalStatus::Rejected => ("proposals-status-rejected", "neutral"),
        ProposalStatus::Expired => ("proposals-status-expired", "neutral"),
        ProposalStatus::Failed => ("proposals-status-failed", "danger"),
        ProposalStatus::Pending => ("proposals-status-pending", "warning"),
    };
    let prompt = p
        .payload
        .draft
        .as_ref()
        .or(p.payload.before.as_ref().map(|b| &b.settings))
        .map(|d| d.prompt.clone())
        .unwrap_or_default();
    HistoryRow {
        kind: tr.t(kind_key(p.kind)),
        prompt,
        requester: names.get(&p.requested_by),
        created: utc_time(p.created_at),
        decider: match &p.decided_by {
            Some(id) => names.get(id),
            None => tr.t("proposals-decider-none"),
        },
        decided: p
            .decided_at
            .map(utc_time)
            .unwrap_or_else(|| utc_time(p.expires_at)),
        result: tr.t(key),
        tone,
        reason: p.failure.map(|f| tr.t(failure_key(f))),
    }
}

/// The schedules section of the agent page.
pub struct SchedulesSection {
    pub slug: String,
    pub rows: Vec<ScheduleRow>,
    pub summary: String,
    pub can_add: bool,
    pub pending: Vec<ProposalView>,
    pub history: Vec<HistoryRow>,
}

/// The number of pending proposals of the agent `slug` (the schedules
/// tab's count in the agent page's header).
pub(crate) async fn pending_count(
    ws: &Ws,
    slug: &agents_core::AgentId,
) -> Result<usize, ScheduleError> {
    Ok(service(ws).pending_proposals(Some(slug)).await?.len())
}

/// Loads the schedules section of `spec`'s page.
pub(crate) async fn section(ws: &Ws, spec: &AgentSpec) -> Result<SchedulesSection, ScheduleError> {
    let tr = ws.tr();
    let svc = service(ws);
    let schedules = svc.list(&spec.id).await?;
    let pending = svc.pending_proposals(Some(&spec.id)).await?;
    let now = ws.app.now();
    let history = svc
        .proposal_history(
            Some(&spec.id),
            now - Duration::days(HISTORY_DAYS),
            HISTORY_LIMIT,
        )
        .await?;
    let mut ids: Vec<String> = Vec::new();
    for s in &schedules {
        if let ScheduleDelivery::DirectMessage { user_id, .. } = &s.delivery {
            ids.push(user_id.clone());
        }
    }
    for p in pending.iter().chain(&history) {
        proposal_user_ids(p, &mut ids);
    }
    let names = Names::load(ws, ids.iter().map(String::as_str)).await;
    let max = svc.max_schedules_per_agent() as usize;
    let pending_creates = pending
        .iter()
        .filter(|p| p.kind == ProposalKind::Create)
        .count();
    Ok(SchedulesSection {
        slug: spec.id.to_string(),
        summary: tr.n2("schedules-summary", "count", schedules.len(), "max", max),
        can_add: schedules.len() + pending_creates < max,
        rows: schedules
            .iter()
            .map(|s| schedule_row(s, &names, tr))
            .collect(),
        pending: pending
            .iter()
            .map(|p| proposal_view(p, &names, tr, now))
            .collect(),
        history: history.iter().map(|p| history_row(p, &names, tr)).collect(),
    })
}

/// Discord user ids a proposal shows by name: requester, decider and
/// direct-message destinations.
fn proposal_user_ids(p: &ScheduleProposal, ids: &mut Vec<String>) {
    ids.push(p.requested_by.clone());
    ids.extend(p.decided_by.clone());
    for d in [
        p.payload.draft.as_ref(),
        p.payload.before.as_ref().map(|b| &b.settings),
    ]
    .into_iter()
    .flatten()
    {
        if let ScheduleDelivery::DirectMessage { user_id, .. } =
            ScheduleDelivery::from_stored(&d.channel_kind, &d.channel_key)
        {
            ids.push(user_id);
        }
    }
}

// ----- the overview -----------------------------------------------------------

/// A pending proposal in the overview's list (console-visual-redesign D4):
/// the agent page's card reduced to one line.
pub struct OverviewProposal {
    pub id: String,
    pub agent_name: String,
    pub slug: String,
    /// Kind (and target) as on the agent page's card.
    pub title: String,
    /// The proposed (or affected) schedule's prompt.
    pub summary: String,
    pub requester: String,
    pub expires: String,
}

/// Every pending proposal of the workspace, oldest first (proposals of
/// agents no longer in the directory are left out).
pub(crate) async fn overview_proposals(ws: &Ws) -> Result<Vec<OverviewProposal>, ScheduleError> {
    let tr = ws.tr();
    let pending = service(ws).pending_proposals(None).await?;
    let mut ids = Vec::new();
    for p in &pending {
        proposal_user_ids(p, &mut ids);
    }
    let names = Names::load(ws, ids.iter().map(String::as_str)).await;
    let now = ws.app.now();
    Ok(pending
        .iter()
        .filter_map(|p| {
            let agent = ws.app.deps.directory.get_in(ws.tenant.id, p.agent_key)?;
            let view = proposal_view(p, &names, tr, now);
            // The first field of the card is the prompt.
            let summary = view
                .fields
                .first()
                .map(|f| f.value.clone())
                .unwrap_or_default();
            Some(OverviewProposal {
                id: view.id,
                agent_name: agent.name,
                slug: agent.id.to_string(),
                title: view.title,
                summary,
                requester: view.requester,
                expires: view.expires,
            })
        })
        .collect())
}

/// One of the overview's upcoming schedules.
pub struct UpcomingRow {
    pub agent_name: String,
    pub slug: String,
    /// Next run in the schedule's own time zone.
    pub when: String,
    pub timezone: String,
    pub delivery: String,
}

/// The `limit` soonest unpaused schedules of the workspace's enabled
/// agents (console-visual-redesign D4).
pub(crate) async fn upcoming(
    ws: &Ws,
    limit: usize,
) -> Result<Vec<UpcomingRow>, agents_store::StoreError> {
    let tr = ws.tr();
    let schedules = ws.store().upcoming_schedules().await?;
    let picked: Vec<(AgentSpec, agents_store::Schedule)> = schedules
        .into_iter()
        .filter_map(|s| {
            let agent = ws.app.deps.directory.get_in(ws.tenant.id, s.agent_key)?;
            (!agent.disabled).then_some((agent, s))
        })
        .take(limit)
        .collect();
    let ids: Vec<String> = picked
        .iter()
        .filter_map(
            |(_, s)| match ScheduleDelivery::from_stored(&s.channel_kind, &s.channel_key) {
                ScheduleDelivery::DirectMessage { user_id, .. } => Some(user_id),
                ScheduleDelivery::Channel { .. } => None,
            },
        )
        .collect();
    let names = Names::load(ws, ids.iter().map(String::as_str)).await;
    Ok(picked
        .into_iter()
        .map(|(agent, s)| UpcomingRow {
            agent_name: agent.name,
            slug: agent.id.to_string(),
            when: in_zone(s.next_run_at, &s.timezone),
            delivery: stored_delivery_text(&s.channel_kind, &s.channel_key, &names, tr),
            timezone: s.timezone,
        })
        .collect())
}

// ----- the schedule form ------------------------------------------------------

/// Submitted (or prefilled) values of the schedule form.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ScheduleValues {
    #[serde(default)]
    pub cron: String,
    #[serde(default)]
    pub timezone: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub delivery: String,
}

pub struct DeliveryChoice {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

#[derive(Template)]
#[template(path = "console/schedule_form.html")]
pub struct ScheduleFormPage {
    pub shell: Shell,
    pub ws_url: String,
    pub title: String,
    pub action: String,
    pub slug: String,
    pub editing: bool,
    pub v: ScheduleValues,
    pub errors: FormErrors,
    pub choices: Vec<DeliveryChoice>,
    pub timezones: Vec<&'static str>,
    pub prompt_hint: String,
    /// The agent has no bound channel (only the direct message is offered).
    pub no_channels: bool,
}

/// The time zone prefilled in a new schedule: the workspace's
/// (workspace-timezone D5), else by console language.
fn default_timezone(tenant: &agents_store::Tenant, tr: Tr) -> &'static str {
    if let Some(tz) = tenant.time_zone() {
        return tz.name();
    }
    match tr.lang {
        super::Lang::ZhHant => "Asia/Taipei",
        super::Lang::Ja => "Asia/Tokyo",
        super::Lang::En => "UTC",
    }
}

/// The current destination of an edited schedule.
struct Current<'a> {
    delivery: &'a ScheduleDelivery,
    names: &'a Names,
}

async fn bound_channels(ws: &Ws, spec: &AgentSpec) -> Result<Vec<(String, String)>, ScheduleError> {
    Ok(ws
        .store()
        .list_channel_bindings(spec.key)
        .await?
        .into_iter()
        .map(|b| (b.channel_kind, b.channel_key))
        .collect())
}

/// The select value of a destination, if the member can choose it.
fn delivery_value(d: &ScheduleDelivery, me: &str, channels: &[(String, String)]) -> Option<String> {
    match d {
        ScheduleDelivery::DirectMessage { user_id, .. } if user_id == me => {
            Some(DELIVERY_DM.to_owned())
        }
        ScheduleDelivery::Channel {
            channel_kind,
            channel_id,
        } if channels
            .iter()
            .any(|(k, c)| k == channel_kind && c == channel_id) =>
        {
            Some(format!("{DELIVERY_CHANNEL}{channel_id}"))
        }
        _ => None,
    }
}

fn choices(
    tr: Tr,
    channels: &[(String, String)],
    names: &Names,
    selected: &str,
    current: Option<Current<'_>>,
) -> Vec<DeliveryChoice> {
    let mut out = Vec::new();
    if let Some(c) = current {
        out.push(DeliveryChoice {
            value: DELIVERY_KEEP.to_owned(),
            label: tr.t1(
                "schedules-delivery-keep",
                "delivery",
                delivery_text(c.delivery, c.names, tr),
            ),
            selected: selected == DELIVERY_KEEP,
        });
    }
    for (kind, channel) in channels {
        let value = format!("{DELIVERY_CHANNEL}{channel}");
        out.push(DeliveryChoice {
            label: tr.t1(
                "schedules-delivery-channel",
                "channel",
                names.channel(kind, channel),
            ),
            selected: selected == value,
            value,
        });
    }
    out.push(DeliveryChoice {
        value: DELIVERY_DM.to_owned(),
        label: tr.t("schedules-delivery-dm-me"),
        selected: selected == DELIVERY_DM,
    });
    out
}

/// What the form asks for, before the service validates it.
enum Chosen {
    Keep,
    Delivery(ScheduleDelivery),
}

fn parse_delivery(
    raw: &str,
    ws: &Ws,
    channels: &[(String, String)],
    editing: bool,
) -> Option<Chosen> {
    let raw = raw.trim();
    if raw == DELIVERY_DM {
        return Some(Chosen::Delivery(ScheduleDelivery::direct_message(
            DISCORD,
            ws.session.user_id.clone(),
        )));
    }
    if raw == DELIVERY_KEEP && editing {
        return Some(Chosen::Keep);
    }
    let channel = raw.strip_prefix(DELIVERY_CHANNEL)?.trim();
    if channel.is_empty() {
        return None;
    }
    // A channel that is not bound to this agent is still handed to the
    // service, which rejects it like any other entry point would.
    let kind = channels
        .iter()
        .find(|(_, c)| c == channel)
        .map_or(DISCORD, |(k, _)| k.as_str());
    Some(Chosen::Delivery(ScheduleDelivery::channel(kind, channel)))
}

/// A validation error of the service as a form field error; `None` for
/// errors that are not about the form.
fn field_error(e: &ScheduleError) -> Option<(&'static str, Message)> {
    Some(match e {
        ScheduleError::InvalidCron { expr, .. } => (
            "cron",
            Message::new("schedules-error-cron").text("cron", expr),
        ),
        ScheduleError::NeverFires(expr) => (
            "cron",
            Message::new("schedules-error-never").text("cron", expr),
        ),
        ScheduleError::IntervalTooShort {
            min_secs,
            actual_secs,
        } => (
            "cron",
            Message::new("schedules-error-interval")
                .text("min", duration_text(*min_secs))
                .text("actual", duration_text(*actual_secs)),
        ),
        ScheduleError::UnknownTimeZone(tz) => (
            "timezone",
            Message::new("schedules-error-timezone").text("timezone", tz),
        ),
        ScheduleError::EmptyPrompt => ("prompt", Message::new("schedules-error-prompt-required")),
        ScheduleError::UnsupportedChannel(_) | ScheduleError::ChannelNotBound => (
            "delivery",
            Message::new("schedules-error-channel-not-bound"),
        ),
        ScheduleError::RecipientNotAllowed => {
            ("delivery", Message::new("schedules-error-recipient"))
        }
        ScheduleError::LimitReached { max } => (
            "cron",
            Message::new("schedules-error-limit").num("max", i64::from(*max)),
        ),
        _ => return None,
    })
}

/// Checks done in the console before calling the service.
fn precheck(v: &ScheduleValues, errors: &mut FormErrors) {
    if v.cron.trim().is_empty() {
        errors.add("cron", Message::new("schedules-error-cron-required"));
    }
    if v.timezone.trim().is_empty() {
        errors.add(
            "timezone",
            Message::new("schedules-error-timezone-required"),
        );
    }
    let prompt = v.prompt.trim();
    if prompt.is_empty() {
        errors.add("prompt", Message::new("schedules-error-prompt-required"));
    } else if prompt.chars().count() > PROMPT_MAX {
        errors.add(
            "prompt",
            Message::new("schedules-error-prompt-length")
                .text("count", super::view::grouped(prompt.chars().count() as u64))
                .text("max", super::view::grouped(PROMPT_MAX as u64)),
        );
    }
}

async fn render_form(
    ws: &Ws,
    spec: &AgentSpec,
    status: StatusCode,
    v: ScheduleValues,
    errors: FormErrors,
    edit: Option<&ScheduleInfo>,
    channels: &[(String, String)],
) -> Response {
    let tr = ws.tr();
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let names = match edit {
        Some(s) => match &s.delivery {
            ScheduleDelivery::DirectMessage { user_id, .. } => {
                Names::load(ws, [user_id.as_str()]).await
            }
            ScheduleDelivery::Channel { .. } => Names::load(ws, []).await,
        },
        None => Names::load(ws, []).await,
    };
    let current = edit
        .filter(|s| delivery_value(&s.delivery, &ws.session.user_id, channels).is_none())
        .map(|s| Current {
            delivery: &s.delivery,
            names: &names,
        });
    let choices = choices(tr, channels, &names, v.delivery.trim(), current);
    let (title, action) = match edit {
        Some(s) => (
            tr.t1("schedules-edit-title", "name", &spec.name),
            ws.url(&format!("/agents/{}/schedules/{}", spec.id, s.id)),
        ),
        None => (
            tr.t1("schedules-new-title", "name", &spec.name),
            ws.url(&format!("/agents/{}/schedules", spec.id)),
        ),
    };
    let shell = ws.shell("agents", &st).await;
    render(
        status,
        &ScheduleFormPage {
            shell,
            ws_url: ws.url(""),
            title,
            action,
            slug: spec.id.to_string(),
            editing: edit.is_some(),
            no_channels: channels.is_empty(),
            prompt_hint: tr.t1(
                "schedules-field-prompt-hint",
                "max",
                super::view::grouped(PROMPT_MAX as u64),
            ),
            timezones: chrono_tz::TZ_VARIANTS.iter().map(|t| t.name()).collect(),
            choices,
            v,
            errors,
        },
    )
}

/// Maps a service error of a page action to a response.
async fn action_error(ws: &Ws, slug: &str, e: ScheduleError) -> Response {
    let key = match &e {
        ScheduleError::NotFound
        | ScheduleError::UnknownAgent(_)
        | ScheduleError::ProposalNotFound => {
            return ws.not_found().await;
        }
        ScheduleError::AlreadyRunning => "schedules-flash-already-running",
        ScheduleError::AgentDisabled(_) => "schedules-flash-agent-disabled",
        ScheduleError::Blocked(SkipReason::Quota) => "schedules-flash-blocked-quota",
        ScheduleError::Blocked(_) => "schedules-flash-blocked",
        ScheduleError::InvalidCron { .. }
        | ScheduleError::UnknownTimeZone(_)
        | ScheduleError::NeverFires(_) => "schedules-flash-invalid",
        ScheduleError::Store(_) => return ws.internal_error(&e).await,
        _ => "schedules-flash-not-done",
    };
    ws.redirect_with(&agent_url(slug), Flash::warning(Message::new(key)))
        .await
}

fn agent_or_404(ws: &Ws, slug: &str) -> Option<AgentSpec> {
    find(ws, slug)
}

/// `GET /console/w/{ws}/agents/{agent}/schedules`: the agent page's
/// schedules tab (schedules and the agent's proposals).
pub(crate) async fn list(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    super::agents::show_tab(&ws, &slug, super::agents::AgentTab::Schedules).await
}

/// `GET /console/w/{ws}/agents/{agent}/schedules/new`.
pub(crate) async fn new_form(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    let Some(spec) = agent_or_404(&ws, &slug) else {
        return ws.not_found().await;
    };
    let channels = match bound_channels(&ws, &spec).await {
        Ok(c) => c,
        Err(e) => return ws.internal_error(&e).await,
    };
    let v = ScheduleValues {
        cron: String::new(),
        timezone: default_timezone(&ws.tenant, ws.tr()).to_owned(),
        prompt: String::new(),
        delivery: channels.first().map_or_else(
            || DELIVERY_DM.to_owned(),
            |(_, c)| format!("{DELIVERY_CHANNEL}{c}"),
        ),
    };
    render_form(
        &ws,
        &spec,
        StatusCode::OK,
        v,
        FormErrors::default(),
        None,
        &channels,
    )
    .await
}

/// `POST /console/w/{ws}/agents/{agent}/schedules`.
pub(crate) async fn create(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    axum::Form(v): axum::Form<ScheduleValues>,
) -> Response {
    let Some(spec) = agent_or_404(&ws, &slug) else {
        return ws.not_found().await;
    };
    let channels = match bound_channels(&ws, &spec).await {
        Ok(c) => c,
        Err(e) => return ws.internal_error(&e).await,
    };
    let mut errors = FormErrors::default();
    precheck(&v, &mut errors);
    let delivery = match parse_delivery(&v.delivery, &ws, &channels, false) {
        Some(Chosen::Delivery(d)) => Some(d),
        _ => {
            errors.add(
                "delivery",
                Message::new("schedules-error-delivery-required"),
            );
            None
        }
    };
    let invalid = |errors| {
        render_form(
            &ws,
            &spec,
            StatusCode::UNPROCESSABLE_ENTITY,
            v.clone(),
            errors,
            None,
            &channels,
        )
    };
    let (true, Some(delivery)) = (errors.is_empty(), delivery) else {
        return invalid(errors).await;
    };
    let input = ScheduleDraftInput {
        cron: v.cron.trim().to_owned(),
        timezone: v.timezone.trim().to_owned(),
        prompt: v.prompt.trim().to_owned(),
        delivery,
    };
    match service(&ws).create(&spec.id, &actor(&ws), input).await {
        Ok(created) => {
            tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, schedule = %created.id, "console created schedule");
            ws.redirect_with(
                &agent_url(spec.id.as_str()),
                Flash::success(
                    Message::new("schedules-flash-created")
                        .text("next", local_time(&created.next_run_at))
                        .text("timezone", created.next_run_at.timezone().name()),
                ),
            )
            .await
        }
        Err(e) => match field_error(&e) {
            Some((field, m)) => {
                errors.add(field, m);
                invalid(errors).await
            }
            None => action_error(&ws, spec.id.as_str(), e).await,
        },
    }
}

async fn schedule_of(ws: &Ws, spec: &AgentSpec, id: &str) -> Result<ScheduleInfo, ScheduleError> {
    let id = ScheduleService::parse_id(id)?;
    service(ws).get(&spec.id, id).await
}

/// `GET /console/w/{ws}/agents/{agent}/schedules/{id}`.
pub(crate) async fn edit_form(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
) -> Response {
    let Some(spec) = agent_or_404(&ws, &slug) else {
        return ws.not_found().await;
    };
    let s = match schedule_of(&ws, &spec, &id).await {
        Ok(s) => s,
        Err(e) => return action_error(&ws, spec.id.as_str(), e).await,
    };
    let channels = match bound_channels(&ws, &spec).await {
        Ok(c) => c,
        Err(e) => return ws.internal_error(&e).await,
    };
    let v = ScheduleValues {
        cron: s.cron.clone(),
        timezone: s.timezone.clone(),
        prompt: s.prompt.clone(),
        delivery: delivery_value(&s.delivery, &ws.session.user_id, &channels)
            .unwrap_or_else(|| DELIVERY_KEEP.to_owned()),
    };
    render_form(
        &ws,
        &spec,
        StatusCode::OK,
        v,
        FormErrors::default(),
        Some(&s),
        &channels,
    )
    .await
}

/// `POST /console/w/{ws}/agents/{agent}/schedules/{id}`.
pub(crate) async fn update(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
    axum::Form(v): axum::Form<ScheduleValues>,
) -> Response {
    let Some(spec) = agent_or_404(&ws, &slug) else {
        return ws.not_found().await;
    };
    let s = match schedule_of(&ws, &spec, &id).await {
        Ok(s) => s,
        Err(e) => return action_error(&ws, spec.id.as_str(), e).await,
    };
    let channels = match bound_channels(&ws, &spec).await {
        Ok(c) => c,
        Err(e) => return ws.internal_error(&e).await,
    };
    let mut errors = FormErrors::default();
    precheck(&v, &mut errors);
    let delivery = match parse_delivery(&v.delivery, &ws, &channels, true) {
        Some(Chosen::Keep) => Some(None),
        // Unchanged destinations are not re-checked.
        Some(Chosen::Delivery(d)) => Some((d != s.delivery).then_some(d)),
        None => {
            errors.add(
                "delivery",
                Message::new("schedules-error-delivery-required"),
            );
            None
        }
    };
    let (true, Some(delivery)) = (errors.is_empty(), delivery) else {
        return render_form(
            &ws,
            &spec,
            StatusCode::UNPROCESSABLE_ENTITY,
            v,
            errors,
            Some(&s),
            &channels,
        )
        .await;
    };
    let changes = ScheduleChanges {
        cron: Some(v.cron.trim().to_owned()),
        timezone: Some(v.timezone.trim().to_owned()),
        prompt: Some(v.prompt.trim().to_owned()),
        delivery,
    };
    match service(&ws)
        .update(&spec.id, &actor(&ws), s.id, changes)
        .await
    {
        Ok(updated) => {
            tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, schedule = %updated.id, "console changed schedule");
            ws.redirect_with(
                &agent_url(spec.id.as_str()),
                Flash::success(
                    Message::new("schedules-flash-saved")
                        .text("next", local_time(&updated.next_run_at))
                        .text("timezone", &updated.timezone),
                ),
            )
            .await
        }
        Err(e) => match field_error(&e) {
            Some((field, m)) => {
                errors.add(field, m);
                render_form(
                    &ws,
                    &spec,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    v,
                    errors,
                    Some(&s),
                    &channels,
                )
                .await
            }
            None => action_error(&ws, spec.id.as_str(), e).await,
        },
    }
}

/// `POST /console/w/{ws}/agents/{agent}/schedules/{id}/pause`.
pub(crate) async fn pause(ws: Ws, Path((_, slug, id)): Path<(String, String, String)>) -> Response {
    let Some(spec) = agent_or_404(&ws, &slug) else {
        return ws.not_found().await;
    };
    let result = match ScheduleService::parse_id(&id) {
        Ok(id) => service(&ws).pause_by(&spec.id, &actor(&ws), id).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => {
            ws.redirect_with(
                &agent_url(spec.id.as_str()),
                Flash::success(Message::new("schedules-flash-paused")),
            )
            .await
        }
        Err(e) => action_error(&ws, spec.id.as_str(), e).await,
    }
}

/// `POST /console/w/{ws}/agents/{agent}/schedules/{id}/resume`.
pub(crate) async fn resume(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
) -> Response {
    let Some(spec) = agent_or_404(&ws, &slug) else {
        return ws.not_found().await;
    };
    let result = match ScheduleService::parse_id(&id) {
        Ok(id) => service(&ws).resume_by(&spec.id, &actor(&ws), id).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(next) => {
            ws.redirect_with(
                &agent_url(spec.id.as_str()),
                Flash::success(
                    Message::new("schedules-flash-resumed")
                        .text("next", local_time(&next))
                        .text("timezone", next.timezone().name()),
                ),
            )
            .await
        }
        Err(e) => action_error(&ws, spec.id.as_str(), e).await,
    }
}

/// `POST /console/w/{ws}/agents/{agent}/schedules/{id}/run`: one run now;
/// the next scheduled run is unchanged.
pub(crate) async fn run_now(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
) -> Response {
    let Some(spec) = agent_or_404(&ws, &slug) else {
        return ws.not_found().await;
    };
    let result = match ScheduleService::parse_id(&id) {
        Ok(id) => service(&ws).run_now_by(&spec.id, &actor(&ws), id).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => {
            tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, schedule = %id, "console started schedule run");
            ws.redirect_with(
                &agent_url(spec.id.as_str()),
                Flash::success(Message::new("schedules-flash-run-started")),
            )
            .await
        }
        Err(e) => action_error(&ws, spec.id.as_str(), e).await,
    }
}

#[derive(Template)]
#[template(path = "console/schedule_delete.html")]
pub struct ScheduleDeletePage {
    pub shell: Shell,
    pub ws_url: String,
    pub slug: String,
    pub agent_name: String,
    pub row: ScheduleRow,
}

/// `GET /console/w/{ws}/agents/{agent}/schedules/{id}/delete`.
pub(crate) async fn delete_page(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
) -> Response {
    let Some(spec) = agent_or_404(&ws, &slug) else {
        return ws.not_found().await;
    };
    let s = match schedule_of(&ws, &spec, &id).await {
        Ok(s) => s,
        Err(e) => return action_error(&ws, spec.id.as_str(), e).await,
    };
    let names = match &s.delivery {
        ScheduleDelivery::DirectMessage { user_id, .. } => {
            Names::load(&ws, [user_id.as_str()]).await
        }
        ScheduleDelivery::Channel { .. } => Names::load(&ws, []).await,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let row = schedule_row(&s, &names, ws.tr());
    let shell = ws.shell("agents", &st).await;
    render(
        StatusCode::OK,
        &ScheduleDeletePage {
            shell,
            ws_url: ws.url(""),
            slug: spec.id.to_string(),
            agent_name: spec.name.clone(),
            row,
        },
    )
}

/// `POST /console/w/{ws}/agents/{agent}/schedules/{id}/delete`.
pub(crate) async fn delete(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
) -> Response {
    let Some(spec) = agent_or_404(&ws, &slug) else {
        return ws.not_found().await;
    };
    let result = match ScheduleService::parse_id(&id) {
        Ok(id) => service(&ws).delete_by(&spec.id, &actor(&ws), id).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => {
            tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, schedule = %id, "console deleted schedule");
            ws.redirect_with(
                &agent_url(spec.id.as_str()),
                Flash::success(Message::new("schedules-flash-deleted")),
            )
            .await
        }
        Err(e) => action_error(&ws, spec.id.as_str(), e).await,
    }
}

// ----- proposals --------------------------------------------------------------

/// The optional fields of a proposal decision form.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct DecideForm {
    /// `overview`: go back to the overview instead of the agent page
    /// (console-visual-redesign D5). Any other value is ignored, so this
    /// never becomes an open redirect.
    #[serde(rename = "return", default)]
    return_to: Option<String>,
}

impl DecideForm {
    fn to_overview(&self) -> bool {
        self.return_to.as_deref() == Some("overview")
    }
}

async fn decide(ws: Ws, slug: &str, id: &str, approve: bool, form: &DecideForm) -> Response {
    let Some(spec) = agent_or_404(&ws, slug) else {
        return ws.not_found().await;
    };
    let svc = service(&ws);
    let proposal = match ScheduleService::parse_proposal_id(id) {
        Ok(pid) => svc.proposal(pid).await,
        Err(e) => Err(e),
    };
    let proposal = match proposal {
        // A proposal of another agent is not found on this agent's page.
        Ok(p) if p.agent_key == spec.key => p,
        Ok(_) => return ws.not_found().await,
        Err(e) => return action_error(&ws, spec.id.as_str(), e).await,
    };
    let user = ws.session.user_id.clone();
    let outcome = if approve {
        svc.approve(proposal.id, &user, DecisionSource::Console)
            .await
    } else {
        svc.reject(proposal.id, &user, DecisionSource::Console)
            .await
    };
    let outcome = match outcome {
        Ok(o) => o,
        Err(e) => return action_error(&ws, spec.id.as_str(), e).await,
    };
    tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, proposal = %proposal.id, approve, "console decided schedule proposal");
    let tr = ws.tr();
    let flash = match &outcome {
        ProposalOutcome::Approved {
            next_run_at: Some(next),
            ..
        } => Flash::success(
            Message::new("proposals-flash-approved-next")
                .text("next", local_time(next))
                .text("timezone", next.timezone().name()),
        ),
        ProposalOutcome::Approved { .. } => {
            Flash::success(Message::new("proposals-flash-approved"))
        }
        ProposalOutcome::Rejected(_) => Flash::success(Message::new("proposals-flash-rejected")),
        ProposalOutcome::Failed(p) => Flash::warning(Message::new("proposals-flash-failed").text(
            "reason",
            tr.t(failure_key(p.failure.unwrap_or(ProposalFailure::Invalid))),
        )),
        ProposalOutcome::Expired(_) => Flash::warning(Message::new("proposals-flash-expired")),
        ProposalOutcome::AlreadyClosed(p) => Flash::warning(Message::new(match p.status {
            ProposalStatus::Approved => "proposals-flash-already-approved",
            ProposalStatus::Rejected => "proposals-flash-already-rejected",
            ProposalStatus::Expired => "proposals-flash-expired",
            ProposalStatus::Failed | ProposalStatus::Pending => "proposals-flash-already-failed",
        })),
    };
    let back = if form.to_overview() {
        String::new()
    } else {
        format!("{}#proposals", agent_url(spec.id.as_str()))
    };
    ws.redirect_with(&back, flash).await
}

/// `POST /console/w/{ws}/agents/{agent}/proposals/{id}/approve`.
pub(crate) async fn approve(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
    axum::Form(form): axum::Form<DecideForm>,
) -> Response {
    decide(ws, &slug, &id, true, &form).await
}

/// `POST /console/w/{ws}/agents/{agent}/proposals/{id}/reject`.
pub(crate) async fn reject(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
    axum::Form(form): axum::Form<DecideForm>,
) -> Response {
    decide(ws, &slug, &id, false, &form).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_in_units() {
        assert_eq!(duration_text(0), "0s");
        assert_eq!(duration_text(300), "5m");
        assert_eq!(duration_text(3690), "1h 1m 30s");
    }

    #[test]
    fn delivery_values_only_for_choosable_destinations() {
        let channels = vec![(DISCORD.to_owned(), "c1".to_owned())];
        assert_eq!(
            delivery_value(&ScheduleDelivery::channel(DISCORD, "c1"), "me", &channels).as_deref(),
            Some("channel:c1")
        );
        assert_eq!(
            delivery_value(&ScheduleDelivery::channel(DISCORD, "c2"), "me", &channels),
            None
        );
        assert_eq!(
            delivery_value(
                &ScheduleDelivery::direct_message(DISCORD, "me"),
                "me",
                &channels
            )
            .as_deref(),
            Some("dm")
        );
        assert_eq!(
            delivery_value(
                &ScheduleDelivery::direct_message(DISCORD, "someone"),
                "me",
                &channels
            ),
            None
        );
    }

    #[test]
    fn line_groups_are_named_by_their_claimed_name() {
        let names = Names {
            me: "me".into(),
            known: HashMap::new(),
            line_groups: HashMap::from([
                ("Cgroup".to_owned(), "Family".to_owned()),
                ("Cblank".to_owned(), "  ".to_owned()),
            ]),
            console_sessions: HashMap::from([("s_1".to_owned(), "Ops".to_owned())]),
        };
        assert_eq!(names.channel(LINE_CHANNEL_KIND, "Cgroup"), "LINE: Family");
        assert_eq!(names.channel(LINE_CHANNEL_KIND, "Cblank"), "LINE: Cblank");
        assert_eq!(names.channel("console", "s_1"), "Console: # Ops");
        assert_eq!(names.channel("console", "s_gone"), "Console: # s_gone");
        // A released group (no claim any more) shows its id.
        assert_eq!(names.channel(LINE_CHANNEL_KIND, "Cgone"), "LINE: Cgone");
        // Discord channels are unchanged, even with the same id.
        assert_eq!(names.channel(DISCORD, "Cgroup"), "Cgroup");

        // The picker lists a bound LINE group under its name; the value
        // stays kind-free (the kind comes from the agent's bindings).
        let channels = vec![
            (DISCORD.to_owned(), "c1".to_owned()),
            (LINE_CHANNEL_KIND.to_owned(), "Cgroup".to_owned()),
        ];
        let tr = Tr::new(super::super::Lang::En);
        let out = choices(tr, &channels, &names, "channel:Cgroup", None);
        let line = out.iter().find(|c| c.value == "channel:Cgroup").unwrap();
        assert!(line.label.contains("LINE: Family"), "{}", line.label);
        assert!(line.selected);
        assert!(
            out.iter()
                .any(|c| c.value == "channel:c1" && c.label.contains("c1"))
        );
    }
}
