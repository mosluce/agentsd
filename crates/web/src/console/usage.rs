//! Usage page (`docs/console-ux.md` §7.10): this workspace's model usage
//! per agent for the current or a past UTC month, and for the current
//! month the quota with the remaining amount and the 80 % warning. Past
//! months show the month's total instead of the quota (quota history is not
//! kept, design D13).

use agents_core::{AgentId, AgentKey};
use agents_store::usage::{month_start, next_month_start};
use agents_store::{
    AgentUsage, CredentialSource, RunResultKind, RunWithUsage, TriggerKind, UsageSummary,
};
use askama::Template;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::Tr;
use super::view::{self, Shell, render};
use super::workspace::{AlertKind, AlertView, QuotaView, Ws};

/// A token count as shown: abbreviated, with the exact value as a tooltip.
pub struct Count {
    pub short: String,
    pub full: String,
}

impl Count {
    fn new(n: u64) -> Self {
        Self {
            short: view::compact(n),
            full: view::grouped(n),
        }
    }
}

pub struct UsageRow {
    pub name: String,
    /// The agent's current ID (absent for deleted agents).
    pub slug: Option<String>,
    pub calls: String,
    pub input: Count,
    pub output: Count,
    pub cache_write: Count,
    pub cache_read: Count,
    pub cost: String,
    cost_micros: u64,
    calls_n: u64,
}

impl UsageRow {
    fn totals(name: String, slug: Option<String>, s: &UsageSummary) -> Self {
        Self {
            name,
            slug,
            calls: view::grouped(s.calls),
            input: Count::new(s.input_tokens),
            output: Count::new(s.output_tokens),
            cache_write: Count::new(s.cache_creation_tokens),
            cache_read: Count::new(s.cache_read_tokens),
            cost: view::usd(s.cost_micros),
            cost_micros: s.cost_micros,
            calls_n: s.calls,
        }
    }
}

#[derive(Template)]
#[template(path = "console/usage.html")]
pub struct UsagePage {
    pub shell: Shell,
    pub month: String,
    pub months: Vec<String>,
    pub prev: Option<String>,
    pub next: Option<String>,
    pub ws_url: String,
    pub invalid_month: bool,
    pub alerts: Vec<AlertView>,
    pub support_url: Option<String>,
    /// Current month only.
    pub quota: Option<QuotaView>,
    /// Past months: "Total for 2026-10: $12.00".
    pub month_total: Option<String>,
    /// Platform credentials first, then (when used) the workspace's keys.
    pub sections: Vec<UsageSection>,
    /// LINE push usage of the month (line-shared-oa); `None` when the
    /// platform runs no LINE OA.
    pub line: Option<LineUsage>,
    /// The per-run list (run-cost-trace).
    pub runs: RunsView,
}

/// One row of the per-run list.
pub struct RunRow {
    /// `2026-11-18 09:30` (UTC).
    pub time: String,
    pub agent: String,
    pub agent_slug: Option<String>,
    /// "LINE", "Discord", or the raw channel kind; empty when unknown.
    pub channel: String,
    /// Schedule (with its cron expression) or deleted-schedule text; empty
    /// for chat messages.
    pub trigger: String,
    pub result: String,
    /// `success`, `warning`, `danger`, `neutral`: badge tone of the result.
    pub tone: &'static str,
    pub calls: String,
    pub input: Count,
    pub output: Count,
    pub cache_write: Count,
    pub cache_read: Count,
    pub cost: String,
    pub has_cost: bool,
    pub run_id: String,
    pub run_id_short: String,
}

/// The usage page's per-run block.
pub struct RunsView {
    pub rows: Vec<RunRow>,
    pub total: String,
    /// Agent filter in effect (slug or key as given), empty for all.
    pub agent: String,
    /// Agents offered by the filter: (value, label).
    pub agents: Vec<(String, String)>,
    pub prev_url: Option<String>,
    pub next_url: Option<String>,
    pub page_label: String,
    pub empty: String,
    pub invalid_agent: bool,
}

/// LINE push usage of one agent ("System" for platform notices).
pub struct LinePushRow {
    pub name: String,
    pub slug: Option<String>,
    pub pushes: String,
    pub messages: String,
    pub recipients: String,
}

/// The usage page's LINE push block.
pub struct LineUsage {
    pub rows: Vec<LinePushRow>,
    pub total: LinePushRow,
    pub empty: String,
}

impl LinePushRow {
    fn new(
        name: String,
        slug: Option<String>,
        pushes: u64,
        messages: u64,
        recipients: u64,
    ) -> Self {
        Self {
            name,
            slug,
            pushes: view::grouped(pushes),
            messages: view::grouped(messages),
            recipients: view::grouped(recipients),
        }
    }
}

/// This workspace's LINE pushes in `[start, end)`, per agent.
async fn line_usage(
    ws: &Ws,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    tr: Tr,
) -> Result<LineUsage, agents_store::StoreError> {
    let summary = ws.store().line_push_summary(start, end).await?;
    let (mut pushes, mut messages, mut recipients) = (0, 0, 0);
    let rows = summary
        .iter()
        .map(|s| {
            pushes += s.pushes;
            messages += s.message_objects;
            recipients += s.estimated_recipients;
            let (name, slug) = match s.agent_key {
                None => (tr.t("line-usage-system"), None),
                Some(key) => match ws.app.deps.directory.get_in(ws.tenant.id, key) {
                    Some(spec) => (spec.name, Some(spec.id.to_string())),
                    None => (
                        tr.t1(
                            "usage-deleted-agent",
                            "key",
                            key.to_string().chars().take(8).collect::<String>(),
                        ),
                        None,
                    ),
                },
            };
            LinePushRow::new(
                name,
                slug,
                s.pushes,
                s.message_objects,
                s.estimated_recipients,
            )
        })
        .collect();
    Ok(LineUsage {
        rows,
        total: LinePushRow::new(tr.t("usage-total"), None, pushes, messages, recipients),
        empty: tr.t1("line-usage-empty", "month", period_key(start)),
    })
}

/// Usage of one credential source.
pub struct UsageSection {
    pub id: &'static str,
    pub title: String,
    pub intro: String,
    pub rows: Vec<UsageRow>,
    pub total: UsageRow,
    /// Platform credentials only: workspace keys are billed by the
    /// provider, so their section shows calls and tokens without a cost
    /// (platform-fixed-model D4), also for older estimated rows.
    pub show_cost: bool,
    /// The first section shows the empty text when it has no rows.
    pub empty: String,
}

fn add(a: &mut UsageSummary, b: &UsageSummary) {
    a.calls += b.calls;
    a.input_tokens += b.input_tokens;
    a.output_tokens += b.output_tokens;
    a.cache_creation_tokens += b.cache_creation_tokens;
    a.cache_read_tokens += b.cache_read_tokens;
    a.cost_micros += b.cost_micros;
}

#[derive(Deserialize)]
pub(crate) struct UsageQuery {
    month: Option<String>,
    agent: Option<String>,
    page: Option<String>,
}

fn result_key(r: RunResultKind) -> &'static str {
    match r {
        RunResultKind::Running => "usage-run-result-running",
        RunResultKind::Reply => "usage-run-result-reply",
        RunResultKind::Empty => "usage-run-result-empty",
        RunResultKind::Refused => "usage-run-result-refused",
        RunResultKind::StepLimit => "usage-run-result-step-limit",
        RunResultKind::ProviderError => "usage-run-result-provider-error",
        RunResultKind::SandboxUnavailable => "usage-run-result-sandbox-unavailable",
        RunResultKind::TimedOut => "usage-run-result-timed-out",
        RunResultKind::Cancelled => "usage-run-result-cancelled",
        RunResultKind::Stopped => "usage-run-result-stopped",
        RunResultKind::QuotaExhausted => "usage-run-result-quota-exhausted",
        RunResultKind::ModelUnavailable => "usage-run-result-model-unavailable",
        RunResultKind::Interrupted => "usage-run-result-interrupted",
        RunResultKind::Unknown => "usage-run-result-unknown",
    }
}

fn result_tone(r: RunResultKind) -> &'static str {
    match r {
        RunResultKind::Reply => "success",
        RunResultKind::Running | RunResultKind::Unknown | RunResultKind::Empty => "neutral",
        RunResultKind::Cancelled | RunResultKind::Stopped | RunResultKind::Interrupted => "warning",
        _ => "danger",
    }
}

fn channel_name(kind: &str) -> String {
    match kind {
        "discord" => "Discord".to_owned(),
        "line" => "LINE".to_owned(),
        agents_store::CONSOLE_CHANNEL_KIND => "Console".to_owned(),
        other => other.to_owned(),
    }
}

/// Query string of the usage page.
fn usage_url(ws_url: &str, month: &str, agent: &str, page: u32) -> String {
    let mut url = format!("{ws_url}/usage?month={month}");
    if !agent.is_empty() {
        url.push_str("&agent=");
        url.push_str(&urlencoding_min(agent));
    }
    if page > 1 {
        url.push_str(&format!("&page={page}"));
    }
    url
}

/// Percent-encodes everything but unreserved characters.
fn urlencoding_min(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The per-run list of `[start, end)` (design D7).
async fn runs_view(
    ws: &Ws,
    (start, end): (DateTime<Utc>, DateTime<Utc>),
    q: &UsageQuery,
    month: &str,
    ws_url: &str,
    tr: Tr,
) -> Result<RunsView, agents_store::StoreError> {
    let dir = &ws.app.deps.directory;
    let tenant = ws.tenant.id;
    let raw_agent = q.agent.as_deref().unwrap_or("").trim();
    let resolved: Option<AgentKey> = if raw_agent.is_empty() {
        None
    } else {
        raw_agent
            .parse::<AgentKey>()
            .ok()
            .filter(|k| dir.get_in(tenant, *k).is_some())
            .or_else(|| {
                AgentId::new(raw_agent)
                    .ok()
                    .and_then(|slug| dir.by_slug(tenant, &slug))
                    .map(|spec| spec.key)
            })
    };
    // An unknown agent shows no filter (like an invalid month shows this
    // month) and says so.
    let invalid_agent = !raw_agent.is_empty() && resolved.is_none();
    let agent_value = resolved
        .and_then(|k| dir.get_in(tenant, k))
        .map(|s| s.id.to_string())
        .unwrap_or_default();
    let page_no = q
        .page
        .as_deref()
        .and_then(|p| p.parse::<u32>().ok())
        .filter(|p| *p >= 1)
        .unwrap_or(1);
    let ts = ws.store();
    let page = ts.runs_in_range(start, end, resolved, page_no).await?;
    let mut rows = Vec::with_capacity(page.runs.len());
    for RunWithUsage { run, usage } in &page.runs {
        let (agent, agent_slug) = match dir.get_in(tenant, run.agent_key) {
            Some(spec) => (spec.name, Some(spec.id.to_string())),
            None => {
                let key = run
                    .agent_slug
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| run.agent_key.to_string().chars().take(8).collect());
                (tr.t1("usage-deleted-agent", "key", key), None)
            }
        };
        let channel = run
            .channel_kind
            .as_deref()
            .map(channel_name)
            .unwrap_or_default();
        let trigger = match (run.trigger, run.schedule_id) {
            (TriggerKind::Schedule, Some(id)) => match ts.schedule(run.agent_key, id).await? {
                Some(s) => tr.t1("usage-run-trigger-schedule", "cron", s.cron),
                None => tr.t("usage-run-trigger-schedule-deleted"),
            },
            (TriggerKind::Schedule, None) => tr.t("usage-run-trigger-schedule-deleted"),
            (TriggerKind::Message, _) => tr.t("usage-run-trigger-message"),
            (TriggerKind::Unknown, _) => String::new(),
        };
        let run_id = run.run_id.clone();
        rows.push(RunRow {
            time: run.started_at.format("%Y-%m-%d %H:%M").to_string(),
            agent,
            agent_slug,
            channel,
            trigger,
            result: tr.t(result_key(run.result)),
            tone: result_tone(run.result),
            calls: view::grouped(usage.usage_calls.max(run.model_calls)),
            input: Count::new(usage.input_tokens),
            output: Count::new(usage.output_tokens),
            cache_write: Count::new(usage.cache_creation_tokens),
            cache_read: Count::new(usage.cache_read_tokens),
            cost: view::usd(usage.platform_cost_micros),
            has_cost: usage.has_platform_usage,
            run_id_short: run_id.chars().take(8).collect(),
            run_id,
        });
    }
    let size = u64::from(page.page_size.max(1));
    let pages = page.total.div_ceil(size).max(1);
    let current = u64::from(page.page);
    let url = |p: u64| usage_url(ws_url, month, &agent_value, u32::try_from(p).unwrap_or(1));
    Ok(RunsView {
        total: view::grouped(page.total),
        prev_url: (current > 1).then(|| url(current - 1)),
        next_url: (current < pages).then(|| url(current + 1)),
        page_label: tr.t2("usage-runs-page", "page", current, "pages", pages),
        empty: tr.t1("usage-runs-empty", "month", month),
        rows,
        agent: agent_value,
        agents: dir
            .list(tenant)
            .into_iter()
            .map(|s| (s.id.to_string(), s.name))
            .collect(),
        invalid_agent,
    })
}

/// A period's key in `?month=`: its start date (billing-accounts: periods
/// are the paying account's cycles).
fn period_key(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d").to_string()
}

/// The period `raw` names: a start date key, or (older links) `YYYY-MM`,
/// meaning the newest period that starts in that month.
fn find_period(periods: &[(DateTime<Utc>, DateTime<Utc>)], raw: &str) -> Option<usize> {
    periods
        .iter()
        .position(|(s, _)| period_key(*s) == raw)
        .or_else(|| {
            (raw.len() == 7)
                .then(|| {
                    periods
                        .iter()
                        .position(|(s, _)| s.format("%Y-%m").to_string() == raw)
                })
                .flatten()
        })
}

/// The paying account's cycles that overlap the workspace's life, newest
/// first, the current one first.
async fn periods(
    ws: &Ws,
    now: DateTime<Utc>,
) -> Result<Vec<(DateTime<Utc>, DateTime<Utc>)>, agents_store::StoreError> {
    let billing = ws.app.store().billing();
    let Some(payer) = billing.payer(ws.tenant.id).await? else {
        let start = month_start(now);
        return Ok(vec![(start, next_month_start(start))]);
    };
    let account = payer.account.id;
    let current = billing.current_cycle(account, now).await?;
    let mut out = vec![(current.starts_at, current.ends_at)];
    for c in billing.cycles(account, 240).await? {
        if c.starts_at < current.starts_at && c.ends_at > ws.tenant.created_at.min(now) {
            out.push((c.starts_at, c.ends_at));
        }
    }
    Ok(out)
}

/// Display name of a usage row's agent: its current name, or "Deleted
/// agent (<recorded slug or short key>)".
fn agent_name(ws: &Ws, u: &AgentUsage, tr: Tr) -> (String, Option<String>) {
    match ws.app.deps.directory.get_in(ws.tenant.id, u.agent_key) {
        Some(spec) => (spec.name, Some(spec.id.to_string())),
        None => {
            let key = u
                .agent_slug
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| u.agent_key.to_string().chars().take(8).collect());
            (tr.t1("usage-deleted-agent", "key", key), None)
        }
    }
}

/// `GET /console/w/{ws}/usage?month=YYYY-MM`.
pub(crate) async fn page(ws: Ws, Query(q): Query<UsageQuery>) -> Response {
    let tr = ws.tr();
    let now = ws.app.now();
    let periods = match periods(&ws, now).await {
        Ok(p) => p,
        Err(e) => return ws.internal_error(&e).await,
    };
    let requested = q.month.as_deref().filter(|m| !m.is_empty());
    let (idx, invalid_month) = match requested.map(|r| find_period(&periods, r)) {
        None => (0, false),
        Some(Some(i)) => (i, false),
        Some(None) => (0, true),
    };
    let (start, end) = periods[idx];
    let ts = ws.store();
    let by_source = match ts.usage_by_agent_and_source(start, end).await {
        Ok(a) => a,
        Err(e) => return ws.internal_error(&e).await,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let line = if ws.app.deps.line.is_some() {
        match line_usage(&ws, start, end, tr).await {
            Ok(l) => Some(l),
            Err(e) => return ws.internal_error(&e).await,
        }
    } else {
        None
    };
    let mut sections = Vec::new();
    let mut platform_total = UsageSummary::default();
    for source in [CredentialSource::Platform, CredentialSource::Tenant] {
        let mut total = UsageSummary::default();
        let platform = source == CredentialSource::Platform;
        let mut rows: Vec<UsageRow> = by_source
            .iter()
            .filter(|u| u.source == source)
            .map(|u| {
                add(&mut total, &u.usage.summary);
                let (name, slug) = agent_name(&ws, &u.usage, tr);
                UsageRow::totals(name, slug, &u.usage.summary)
            })
            .collect();
        rows.sort_by(|a, b| {
            let key = |r: &UsageRow| if platform { r.cost_micros } else { r.calls_n };
            key(b).cmp(&key(a)).then_with(|| a.name.cmp(&b.name))
        });
        if platform {
            platform_total = total;
        } else if rows.is_empty() {
            continue;
        }
        sections.push(UsageSection {
            id: if platform { "platform" } else { "workspace" },
            title: tr.t(if platform {
                "usage-platform-title"
            } else {
                "usage-workspace-title"
            }),
            intro: tr.t(if platform {
                "usage-platform-intro"
            } else {
                "usage-workspace-intro"
            }),
            total: UsageRow::totals(tr.t("usage-total"), None, &total),
            rows,
            show_cost: platform,
            empty: tr.t1("usage-empty", "month", period_key(start)),
        });
    }
    let is_current = idx == 0;
    let month = period_key(start);
    let ws_url = ws.url("");
    let runs = match runs_view(&ws, (start, end), &q, &month, &ws_url, tr).await {
        Ok(r) => r,
        Err(e) => return ws.internal_error(&e).await,
    };
    let alerts = if is_current {
        st.alerts(&ws_url, tr)
            .into_iter()
            .filter(|a| a.kind == AlertKind::Quota)
            .collect()
    } else {
        Vec::new()
    };
    let shell = ws.shell("usage", &st).await;
    render(
        StatusCode::OK,
        &UsagePage {
            shell,
            prev: periods.get(idx + 1).map(|(s, _)| period_key(*s)),
            next: idx
                .checked_sub(1)
                .and_then(|i| periods.get(i))
                .map(|(s, _)| period_key(*s)),
            months: periods.iter().map(|(s, _)| period_key(*s)).collect(),
            invalid_month,
            alerts,
            support_url: (is_current && st.quota.exhausted)
                .then(|| ws.app.deps.support_url.clone())
                .flatten(),
            quota: is_current.then(|| QuotaView::new(&st.quota, tr)),
            month_total: (!is_current).then(|| {
                tr.t2(
                    "usage-month-total",
                    "month",
                    &month,
                    "amount",
                    view::usd(platform_total.cost_micros),
                )
            }),
            sections,
            line,
            runs,
            month,
            ws_url,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_by_key_or_month() {
        let d = |x: &str| -> DateTime<Utc> { x.parse().unwrap() };
        let periods = [
            (d("2026-11-22T00:00:00Z"), d("2026-12-22T00:00:00Z")),
            (d("2026-10-22T00:00:00Z"), d("2026-11-22T00:00:00Z")),
        ];
        assert_eq!(find_period(&periods, "2026-11-22"), Some(0));
        assert_eq!(find_period(&periods, "2026-10-22"), Some(1));
        assert_eq!(find_period(&periods, "2026-10"), Some(1));
        assert_eq!(find_period(&periods, "2026-09"), None);
        assert_eq!(find_period(&periods, "x"), None);
    }
}
