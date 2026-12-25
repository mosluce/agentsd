//! `agentsd run show <run_id> [--json]` (run-cost-trace D6): one run's
//! record, its usage (the source of truth for cost) and its trace, for the
//! operator only.
//!
//! Like the rest of the operator CLI it opens the existing database and
//! reads only `data_dir` (and `[trace] retention_days`, to tell an expired
//! trace from a missing one) from the configuration file. Nothing is
//! written.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use agents_agent_loop::trace::{TraceEvent, TraceLine};
use agents_store::{RunRecord, RunUsageRow};
use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::admin::{database_path, open_existing};
use crate::usage::format_usd;

/// Whether the run's trace could be read (`trace_status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceStatus {
    /// The trace file was read.
    Ok,
    /// The file is gone and the run started before the retention window:
    /// the periodic prune deleted it.
    Expired,
    /// The file is gone although it is within the retention (deleted
    /// agent or tenant, or the trace could not be written).
    Missing,
    /// The run has no trace (tracing was off, or a backfilled run).
    Disabled,
}

impl TraceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Expired => "expired",
            Self::Missing => "missing",
            Self::Disabled => "disabled",
        }
    }
}

/// The parts of the configuration file `run show` reads.
#[derive(Deserialize)]
struct TraceRetentionOnly {
    #[serde(default)]
    trace: TraceRetention,
}

#[derive(Deserialize)]
struct TraceRetention {
    #[serde(default = "default_retention_days")]
    retention_days: u32,
}

impl Default for TraceRetention {
    fn default() -> Self {
        Self {
            retention_days: default_retention_days(),
        }
    }
}

fn default_retention_days() -> u32 {
    agents_core::config::TraceConfig::default().retention_days
}

fn retention_days(config_path: &Path) -> u32 {
    std::fs::read_to_string(config_path)
        .ok()
        .and_then(|text| toml::from_str::<TraceRetentionOnly>(&text).ok())
        .map_or_else(default_retention_days, |c| c.trace.retention_days)
}

/// `agentsd run show`: the report as text, or as one JSON object with
/// `--json` (`{run, usage, trace, trace_status}`). Fails when the run has
/// neither a run record nor usage.
pub async fn run_show(
    config_path: &Path,
    run_id: &str,
    json: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let run_id = run_id.trim();
    let db = database_path(config_path)?;
    let data_dir = db.parent().map(Path::to_path_buf).unwrap_or_default();
    let retention = retention_days(config_path);
    let store = open_existing(config_path).await?;
    let operator = store.operator();
    let run = operator
        .get_run(run_id)
        .await
        .context("cannot read the run record")?;
    let usage = operator
        .run_usage(run_id)
        .await
        .context("cannot read the run's usage")?;
    if run.is_none() && usage.is_empty() {
        bail!("no run `{run_id}`: there is no run record and no usage with this id");
    }
    let (status, lines) = read_trace(&data_dir, run.as_ref(), retention, now);
    Ok(if json {
        let doc = json!({
            "run": run.as_ref().map(run_json),
            "usage": usage.iter().map(usage_json).collect::<Vec<_>>(),
            "trace": lines.as_ref().map(|l| l.iter().map(|(v, _)| v.clone()).collect::<Vec<_>>()),
            "trace_status": status.as_str(),
        });
        format!("{}\n", serde_json::to_string_pretty(&doc)?)
    } else {
        text_report(
            run_id,
            run.as_ref(),
            &usage,
            status,
            lines.as_deref(),
            retention,
        )
    })
}

/// One trace line: its JSON and, when it is a known event, the event.
type Line = (Value, Option<TraceLine>);

fn read_trace(
    data_dir: &Path,
    run: Option<&RunRecord>,
    retention_days: u32,
    now: DateTime<Utc>,
) -> (TraceStatus, Option<Vec<Line>>) {
    let Some(run) = run else {
        return (TraceStatus::Disabled, None);
    };
    let Some(path) = run
        .trace_path
        .as_deref()
        .and_then(|p| trace_file(data_dir, p))
    else {
        return (TraceStatus::Disabled, None);
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let lines = text
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| {
                    let value =
                        serde_json::from_str(l).unwrap_or_else(|_| json!({"unreadable": true}));
                    let event = serde_json::from_value(value.clone()).ok();
                    (value, event)
                })
                .collect();
            (TraceStatus::Ok, Some(lines))
        }
        Err(_) if expired(run.started_at, retention_days, now) => (TraceStatus::Expired, None),
        Err(_) => (TraceStatus::Missing, None),
    }
}

/// `data_dir/<relative>` for a stored relative trace path; `None` for a
/// path that would leave `data_dir`.
fn trace_file(data_dir: &Path, relative: &str) -> Option<PathBuf> {
    let rel = Path::new(relative);
    rel.components()
        .all(|c| matches!(c, Component::Normal(_)))
        .then(|| data_dir.join(rel))
}

/// Whether the prune has deleted the date directory of a run started at
/// `started_at` (the same rule as [`crate::sweep::run_trace_prune`]).
fn expired(started_at: DateTime<Utc>, retention_days: u32, now: DateTime<Utc>) -> bool {
    now.date_naive()
        .checked_sub_days(chrono::Days::new(u64::from(retention_days)))
        .is_some_and(|before| started_at.date_naive() < before)
}

fn run_json(run: &RunRecord) -> Value {
    json!({
        "run_id": run.run_id,
        "tenant_id": run.tenant_id.to_string(),
        "agent_key": run.agent_key.to_string(),
        "agent_slug": run.agent_slug.as_ref().map(ToString::to_string),
        "conversation_id": run.conversation_id.map(|c| c.to_string()),
        "channel_kind": run.channel_kind,
        "trigger": run.trigger.as_str(),
        "schedule_id": run.schedule_id.map(|s| s.to_string()),
        "started_at": run.started_at,
        "ended_at": run.ended_at,
        "result": run.result.as_str(),
        "model_calls": run.model_calls,
        "trace_path": run.trace_path,
    })
}

fn usage_json(row: &RunUsageRow) -> Value {
    json!({
        "created_at": row.created_at,
        "agent_key": row.agent_key.to_string(),
        "call_kind": row.call_kind.as_str(),
        "credential_source": row.credential_source.as_str(),
        "provider": row.provider,
        "model": row.model,
        "input_tokens": row.input_tokens,
        "output_tokens": row.output_tokens,
        "cache_creation_tokens": row.cache_creation_tokens,
        "cache_read_tokens": row.cache_read_tokens,
        "image_input_tokens": row.image_input_tokens,
        "image_output_tokens": row.image_output_tokens,
        "cost_micros": row.cost_micros,
        "priced": row.priced,
    })
}

/// Replace control characters so stored text cannot inject terminal
/// escapes.
fn printable(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn time(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S%.3f UTC").to_string()
}

fn text_report(
    run_id: &str,
    run: Option<&RunRecord>,
    usage: &[RunUsageRow],
    status: TraceStatus,
    lines: Option<&[Line]>,
    retention_days: u32,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "run {}", printable(run_id));
    match run {
        Some(run) => {
            let agent = run
                .agent_slug
                .as_ref()
                .map_or_else(|| "-".to_owned(), ToString::to_string);
            let _ = writeln!(out, "  tenant    {}", run.tenant_id);
            let _ = writeln!(out, "  agent     {agent} ({})", run.agent_key);
            let mut trigger = format!(
                "{} / {}",
                printable(run.channel_kind.as_deref().unwrap_or("-")),
                run.trigger.as_str()
            );
            if let Some(s) = run.schedule_id {
                let _ = write!(trigger, " (schedule {s})");
            }
            let _ = writeln!(out, "  channel   {trigger}");
            if let Some(c) = run.conversation_id {
                let _ = writeln!(out, "  convers.  {c}");
            }
            let _ = writeln!(out, "  started   {}", time(run.started_at));
            match run.ended_at {
                Some(end) => {
                    let secs = (end - run.started_at).num_milliseconds() as f64 / 1000.0;
                    let _ = writeln!(out, "  ended     {} ({secs:.1}s)", time(end));
                }
                None => {
                    let _ = writeln!(out, "  ended     -");
                }
            }
            let _ = writeln!(
                out,
                "  result    {}, {} model calls",
                run.result.as_str(),
                run.model_calls
            );
        }
        None => {
            let _ = writeln!(out, "  no run record (usage only)");
        }
    }
    let trace_note = match status {
        TraceStatus::Ok => "ok".to_owned(),
        TraceStatus::Expired => {
            format!("expired (deleted after the {retention_days}-day retention)")
        }
        TraceStatus::Missing => "missing (the trace file does not exist)".to_owned(),
        TraceStatus::Disabled => "disabled (no trace was written for this run)".to_owned(),
    };
    let _ = writeln!(out, "  trace     {trace_note}");

    if let Some(lines) = lines {
        let _ = writeln!(out, "\ntimeline");
        for (value, event) in lines {
            match event {
                Some(line) => write_event(&mut out, &line.event),
                None => {
                    let ev = value.get("ev").and_then(Value::as_str).unwrap_or("?");
                    let _ = writeln!(out, "  (unreadable event {})", printable(ev));
                }
            }
        }
    }

    write_totals(&mut out, usage);
    out
}

fn tokens(u: &agents_agent_loop::trace::TraceUsage) -> String {
    format!(
        "in={} out={} cache_write={} cache_read={}",
        u.input, u.output, u.cache_write, u.cache_read
    )
}

fn write_event(out: &mut String, event: &TraceEvent) {
    match event {
        TraceEvent::RunStart(e) => {
            let _ = writeln!(
                out,
                "  {}  run_start   model={} provider={} source={} effort={} limits: calls<={} max_tokens={} timeout={}s",
                e.ts.format("%H:%M:%S%.3f"),
                printable(&e.model),
                printable(&e.provider),
                printable(&e.source),
                e.effort.as_deref().map_or("-".to_owned(), printable),
                e.limits.max_model_calls,
                e.limits.max_tokens,
                e.limits.timeout_s
            );
        }
        TraceEvent::ModelCall(e) => {
            let usage = e
                .attempts
                .last()
                .map_or_else(|| "no usage".to_owned(), tokens);
            let mut head = format!(
                "  {}  model_call  #{} {} ms {usage} retries={}",
                e.ts.format("%H:%M:%S%.3f"),
                e.n,
                e.ms,
                e.retries
            );
            if let Some(stop) = &e.stop_reason {
                let _ = write!(head, " stop={}", printable(stop));
            }
            if let Some(kind) = &e.error_kind {
                let _ = write!(head, " error={}", printable(kind));
            }
            if e.context_editing_retry {
                head.push_str(" (retry without context editing)");
            }
            let _ = writeln!(out, "{head}");
            let r = &e.request;
            let _ = writeln!(
                out,
                "                sizes: system={}B tools={}/{}B summary={}B history={} msgs/{}B tool_results={}B images={} context_editing={}",
                r.system_bytes,
                r.tools_count,
                r.tools_bytes,
                r.summary_bytes,
                r.history_messages,
                r.history_bytes,
                r.tool_result_bytes,
                r.images,
                if r.context_editing { "on" } else { "off" }
            );
            if e.attempts.len() > 1 {
                for (i, a) in e.attempts.iter().enumerate() {
                    let _ = writeln!(out, "                attempt {}: {}", i + 1, tokens(a));
                }
            }
            for edit in &e.applied_edits {
                let _ = writeln!(
                    out,
                    "                edit: {} cleared={} cleared_input_tokens={}",
                    printable(&edit.kind),
                    edit.cleared,
                    edit.cleared_input_tokens
                );
            }
        }
        TraceEvent::Tool(e) => {
            let _ = writeln!(
                out,
                "                tool #{} {} ({}) {} ms {} result={}B{} input: {}",
                e.n,
                printable(&e.name),
                printable(&e.category),
                e.ms,
                if e.ok { "ok" } else { "error" },
                e.result_bytes,
                if e.truncated { " truncated" } else { "" },
                printable(&e.input_excerpt)
            );
        }
        TraceEvent::QuotaStop(e) => {
            let _ = writeln!(
                out,
                "                quota_stop after {} model calls",
                e.after_model_calls
            );
        }
        TraceEvent::RunEnd(e) => {
            let _ = writeln!(
                out,
                "  {}  run_end     result={} model_calls={} {} ms",
                e.ts.format("%H:%M:%S%.3f"),
                printable(&e.result),
                e.model_calls,
                e.ms
            );
        }
        TraceEvent::Compaction(e) => {
            let usage = e
                .attempts
                .last()
                .map_or_else(|| "no usage".to_owned(), tokens);
            // compaction-summary-size D3: lines written before these fields
            // existed show them as unknown.
            let known = |v: Option<u64>| v.map_or_else(|| "?".to_owned(), |n| n.to_string());
            let _ = writeln!(
                out,
                "  {}  compaction  trigger={} model={} {} ms {usage} {}{} \
                 summary={} chars est={} tokens",
                e.ts.format("%H:%M:%S%.3f"),
                printable(&e.trigger),
                printable(&e.model),
                e.ms,
                if e.ok { "ok" } else { "failed" },
                if e.fallback {
                    " (fallback to the run's model)"
                } else {
                    ""
                },
                known(e.summary_chars),
                known(e.summarized_tokens_est)
            );
        }
        TraceEvent::CompactionSkipped(e) => {
            let _ = writeln!(
                out,
                "  {}  compaction  trigger={} skipped: {} (est={} < min={} tokens)",
                e.ts.format("%H:%M:%S%.3f"),
                printable(&e.trigger),
                printable(&e.reason),
                e.summarized_tokens_est,
                e.min_summarized_tokens
            );
        }
    }
}

#[derive(Default)]
struct Totals {
    calls: u64,
    input: u64,
    output: u64,
    cache_write: u64,
    cache_read: u64,
    cost_micros: u64,
}

/// Usage totals by call kind and credential source; cost only for the
/// platform's credentials.
fn write_totals(out: &mut String, usage: &[RunUsageRow]) {
    let _ = writeln!(out, "\nusage (model_usage)");
    if usage.is_empty() {
        let _ = writeln!(out, "  no model calls were recorded");
        return;
    }
    let mut groups: BTreeMap<(&str, &str), Totals> = BTreeMap::new();
    for row in usage {
        let t = groups
            .entry((row.call_kind.as_str(), row.credential_source.as_str()))
            .or_default();
        t.calls += 1;
        t.input += row.input_tokens + row.image_input_tokens;
        t.output += row.output_tokens + row.image_output_tokens;
        t.cache_write += row.cache_creation_tokens;
        t.cache_read += row.cache_read_tokens;
        t.cost_micros += row.cost_micros;
    }
    let _ = writeln!(
        out,
        "  {:<11} {:<9} {:>5} {:>10} {:>10} {:>11} {:>10} {:>12}",
        "kind", "source", "calls", "input", "output", "cache_write", "cache_read", "cost_usd"
    );
    let mut platform = 0u64;
    for ((kind, source), t) in &groups {
        let cost = if *source == "platform" {
            platform += t.cost_micros;
            format_usd(t.cost_micros)
        } else {
            "-".to_owned()
        };
        let _ = writeln!(
            out,
            "  {kind:<11} {source:<9} {:>5} {:>10} {:>10} {:>11} {:>10} {cost:>12}",
            t.calls, t.input, t.output, t.cache_write, t.cache_read
        );
    }
    let _ = writeln!(out, "  platform cost: {} USD", format_usd(platform));
    if groups.keys().any(|(_, source)| *source == "tenant") {
        let _ = writeln!(
            out,
            "  calls with the tenant's own key are billed by its provider (no platform cost)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn expiry_follows_the_prune_rule() {
        let now = Utc.with_ymd_and_hms(2026, 11, 19, 12, 0, 0).unwrap();
        let days = |d: i64| now - chrono::Duration::days(d);
        assert!(expired(days(91), 90, now));
        assert!(!expired(days(90), 90, now));
        assert!(!expired(days(0), 90, now));
    }

    #[test]
    fn trace_paths_never_leave_the_data_dir() {
        let data = Path::new("/data");
        assert_eq!(
            trace_file(data, "runs/t/a/2026-11-19/r.jsonl"),
            Some(PathBuf::from("/data/runs/t/a/2026-11-19/r.jsonl"))
        );
        assert_eq!(trace_file(data, "../etc/passwd"), None);
        assert_eq!(trace_file(data, "/etc/passwd"), None);
        assert_eq!(trace_file(data, "runs/../../x"), None);
    }
}
