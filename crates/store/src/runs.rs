//! Agent run records (run-cost-trace D2): one content-free row per run, so
//! the operator can break down what a run cost and the console can list runs.
//!
//! `runs` has no foreign keys (like `model_usage`): rows outlive their agent
//! and tenant. [`TenantStore`] writes and lists one tenant's runs;
//! [`OperatorStore`] looks a run up across tenants (`agentsd run show`) and
//! closes runs a previous process left behind.

use agents_core::{AgentId, AgentKey, RunId, TenantId};
use chrono::{DateTime, Utc};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use crate::conversations::ConversationId;
use crate::model_keys::CredentialSource;
use crate::operator::OperatorStore;
use crate::schedules::ScheduleId;
use crate::tenant::TenantStore;
use crate::usage::{CallKind, month_start, next_month_start};
use crate::{Result, StoreError, now, parse_agent_id, parse_agent_key, parse_tenant_id, ts};

/// Runs per page of [`TenantStore::runs_with_usage`].
pub const RUNS_PAGE_SIZE: u32 = 50;

/// What started a run (`runs.trigger`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    /// A chat message.
    Message,
    /// A schedule firing.
    Schedule,
    /// Not known (backfilled runs without a conversation).
    Unknown,
}

impl TriggerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Schedule => "schedule",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "message" => Some(Self::Message),
            "schedule" => Some(Self::Schedule),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// How a run ended (`runs.result`); the strings are stable and never carry
/// error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunResultKind {
    /// Still in progress.
    Running,
    Reply,
    Empty,
    Refused,
    StepLimit,
    ProviderError,
    SandboxUnavailable,
    TimedOut,
    Cancelled,
    Stopped,
    QuotaExhausted,
    ModelUnavailable,
    /// The process stopped while the run was in progress.
    Interrupted,
    /// Backfilled runs: the outcome was never recorded.
    Unknown,
}

impl RunResultKind {
    pub const ALL: [Self; 14] = [
        Self::Running,
        Self::Reply,
        Self::Empty,
        Self::Refused,
        Self::StepLimit,
        Self::ProviderError,
        Self::SandboxUnavailable,
        Self::TimedOut,
        Self::Cancelled,
        Self::Stopped,
        Self::QuotaExhausted,
        Self::ModelUnavailable,
        Self::Interrupted,
        Self::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Reply => "reply",
            Self::Empty => "empty",
            Self::Refused => "refused",
            Self::StepLimit => "step_limit",
            Self::ProviderError => "provider_error",
            Self::SandboxUnavailable => "sandbox_unavailable",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Stopped => "stopped",
            Self::QuotaExhausted => "quota_exhausted",
            Self::ModelUnavailable => "model_unavailable",
            Self::Interrupted => "interrupted",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == raw)
    }
}

/// Input for [`TenantStore::start_agent_run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRun {
    pub run_id: RunId,
    pub agent_key: AgentKey,
    pub conversation_id: Option<ConversationId>,
    pub channel_kind: Option<String>,
    pub trigger: TriggerKind,
    /// The schedule that fired, for [`TriggerKind::Schedule`].
    pub schedule_id: Option<ScheduleId>,
    /// Trace file path relative to the data dir, when tracing is on.
    pub trace_path: Option<String>,
}

/// One row of `runs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    /// Normally a hyphenated UUID; backfilled rows keep whatever
    /// `model_usage.run_id` held.
    pub run_id: String,
    pub tenant_id: TenantId,
    pub agent_key: AgentKey,
    /// Snapshot of the agent's slug when the run started.
    pub agent_slug: Option<AgentId>,
    pub conversation_id: Option<ConversationId>,
    pub channel_kind: Option<String>,
    pub trigger: TriggerKind,
    pub schedule_id: Option<ScheduleId>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub result: RunResultKind,
    pub model_calls: u64,
    pub trace_path: Option<String>,
}

/// Usage of one run, summed over its `model_usage` rows (every call kind).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunUsageTotals {
    /// Number of `model_usage` rows (turns, compactions and image calls).
    pub usage_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    /// Cost of the rows made with the platform's credentials.
    pub platform_cost_micros: u64,
    /// Whether any row used the platform's credentials; when `false` the
    /// cost is not the platform's (own key, or no calls).
    pub has_platform_usage: bool,
}

/// A run with its usage totals (see [`TenantStore::runs_with_usage`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunWithUsage {
    pub run: RunRecord,
    pub usage: RunUsageTotals,
}

/// One page of [`TenantStore::runs_with_usage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunsPage {
    pub runs: Vec<RunWithUsage>,
    /// 1-based page number actually returned.
    pub page: u32,
    pub page_size: u32,
    /// Runs matching the filter, over all pages.
    pub total: u64,
}

/// One `model_usage` row of a run (see [`OperatorStore::run_usage`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunUsageRow {
    pub created_at: DateTime<Utc>,
    pub agent_key: AgentKey,
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub image_input_tokens: u64,
    pub image_output_tokens: u64,
    pub cost_micros: u64,
    pub credential_source: CredentialSource,
    /// `false` when the price table had no entry (cost is then 0).
    pub priced: bool,
    pub call_kind: CallKind,
}

fn u(name: &str, v: i64) -> Result<u64> {
    u64::try_from(v).map_err(|_| StoreError::Corrupt(format!("negative {name} {v}")))
}

fn run_from_row(row: &SqliteRow) -> Result<RunRecord> {
    let trigger: String = row.try_get("trigger")?;
    let result: String = row.try_get("result")?;
    let conversation: Option<String> = row.try_get("conversation_id")?;
    let schedule: Option<String> = row.try_get("schedule_id")?;
    let slug: Option<String> = row.try_get("agent_slug")?;
    let tenant: String = row.try_get("tenant_id")?;
    let agent: String = row.try_get("agent_key")?;
    Ok(RunRecord {
        run_id: row.try_get("run_id")?,
        tenant_id: parse_tenant_id(&tenant)?,
        agent_key: parse_agent_key(&agent)?,
        agent_slug: slug.map(parse_agent_id).transpose()?,
        conversation_id: conversation
            .as_deref()
            .map(ConversationId::from_db)
            .transpose()?,
        channel_kind: row.try_get("channel_kind")?,
        trigger: TriggerKind::parse(&trigger)
            .ok_or_else(|| StoreError::Corrupt(format!("unknown run trigger {trigger:?}")))?,
        schedule_id: schedule
            .as_deref()
            .map(|s| {
                s.parse()
                    .map(ScheduleId)
                    .map_err(|_| StoreError::Corrupt(format!("bad run schedule id {s:?}")))
            })
            .transpose()?,
        started_at: row.try_get("started_at")?,
        ended_at: row.try_get("ended_at")?,
        result: RunResultKind::parse(&result)
            .ok_or_else(|| StoreError::Corrupt(format!("unknown run result {result:?}")))?,
        model_calls: u("model_calls", row.try_get("model_calls")?)?,
        trace_path: row.try_get("trace_path")?,
    })
}

const RUN_COLUMNS: &str = "run_id, tenant_id, agent_key, agent_slug, conversation_id, \
     channel_kind, trigger, schedule_id, started_at, ended_at, result, model_calls, trace_path";

impl TenantStore {
    /// Records the start of a run (`result = running`, started now) with a
    /// snapshot of the agent's current slug. The agent is not checked, like
    /// usage. Starting the same run id twice is a [`StoreError::Conflict`].
    pub async fn start_agent_run(&self, new: &NewRun) -> Result<()> {
        let key = new.agent_key.to_string();
        let res = sqlx::query(
            "INSERT INTO runs
                (run_id, tenant_id, agent_key, agent_slug, conversation_id, channel_kind,
                 trigger, schedule_id, started_at, result, model_calls, trace_path)
             VALUES (?, ?, ?,
                     (SELECT slug FROM agents WHERE tenant_id = ? AND agent_key = ?),
                     ?, ?, ?, ?, ?, 'running', 0, ?)",
        )
        .bind(new.run_id.0.hyphenated().to_string())
        .bind(&self.tid)
        .bind(&key)
        .bind(&self.tid)
        .bind(&key)
        .bind(new.conversation_id.map(ConversationId::to_db))
        .bind(new.channel_kind.as_deref())
        .bind(new.trigger.as_str())
        .bind(new.schedule_id.map(|s| s.to_string()))
        .bind(now())
        .bind(new.trace_path.as_deref())
        .execute(&self.pool)
        .await;
        match res {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Err(StoreError::Conflict(
                format!("run {} already started", new.run_id),
            )),
            Err(e) => Err(e.into()),
        }
    }

    /// Records the conversation a run ended up in (known only after a new
    /// conversation is created). `false` when the run is not this tenant's.
    pub async fn set_agent_run_conversation(
        &self,
        run_id: RunId,
        conversation_id: ConversationId,
    ) -> Result<bool> {
        let done =
            sqlx::query("UPDATE runs SET conversation_id = ? WHERE run_id = ? AND tenant_id = ?")
                .bind(conversation_id.to_db())
                .bind(run_id.0.hyphenated().to_string())
                .bind(&self.tid)
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Closes a run: records `result`, `model_calls` and the end time (now).
    /// Only a run still `running` is changed, so finishing twice never
    /// overwrites the first outcome; returns whether this call closed it.
    pub async fn finish_agent_run(
        &self,
        run_id: RunId,
        result: RunResultKind,
        model_calls: u64,
    ) -> Result<bool> {
        let calls = i64::try_from(model_calls)
            .map_err(|_| StoreError::InvalidArgument(format!("model_calls {model_calls}")))?;
        let done = sqlx::query(
            "UPDATE runs SET result = ?, model_calls = ?, ended_at = ?
             WHERE run_id = ? AND tenant_id = ? AND result = 'running'",
        )
        .bind(result.as_str())
        .bind(calls)
        .bind(now())
        .bind(run_id.0.hyphenated().to_string())
        .bind(&self.tid)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// This tenant's runs that started in the UTC calendar month containing
    /// `month` (optionally one agent only), newest first, with their usage
    /// totals. Runs without any usage are included with zero totals. `page`
    /// is 1-based (0 is treated as 1); a page past the end is empty.
    pub async fn runs_with_usage(
        &self,
        month: DateTime<Utc>,
        agent: Option<AgentKey>,
        page: u32,
    ) -> Result<RunsPage> {
        self.runs_in_range(month_start(month), next_month_start(month), agent, page)
            .await
    }

    /// Like [`TenantStore::runs_with_usage`] for the runs started in
    /// `[from, to)` (a billing cycle, billing-accounts).
    pub async fn runs_in_range(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        agent: Option<AgentKey>,
        page: u32,
    ) -> Result<RunsPage> {
        let page = page.max(1);
        let from = ts(from);
        let to = ts(to);
        let agent = agent.map(|a| a.to_string());
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM runs
             WHERE tenant_id = ? AND started_at >= ? AND started_at < ?
               AND (? IS NULL OR agent_key = ?)",
        )
        .bind(&self.tid)
        .bind(from)
        .bind(to)
        .bind(agent.as_deref())
        .bind(agent.as_deref())
        .fetch_one(&self.pool)
        .await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT r.*,
                    COALESCE(u.calls, 0)        AS u_calls,
                    COALESCE(u.input, 0)        AS u_input,
                    COALESCE(u.output, 0)       AS u_output,
                    COALESCE(u.cache_w, 0)      AS u_cache_w,
                    COALESCE(u.cache_r, 0)      AS u_cache_r,
                    COALESCE(u.platform_cost, 0) AS u_cost,
                    COALESCE(u.platform_rows, 0) AS u_platform_rows
             FROM runs r
             LEFT JOIN (SELECT run_id,
                               COUNT(*)                         AS calls,
                               SUM(input_tokens)                AS input,
                               SUM(output_tokens)               AS output,
                               SUM(cache_creation_tokens)       AS cache_w,
                               SUM(cache_read_tokens)           AS cache_r,
                               SUM(CASE WHEN credential_source = 'platform'
                                        THEN cost_micros ELSE 0 END) AS platform_cost,
                               SUM(credential_source = 'platform')   AS platform_rows
                          FROM model_usage
                         WHERE tenant_id = ?
                         GROUP BY run_id) u ON u.run_id = r.run_id
             WHERE r.tenant_id = ? AND r.started_at >= ? AND r.started_at < ?
               AND (? IS NULL OR r.agent_key = ?)
             ORDER BY r.started_at DESC, r.run_id DESC
             LIMIT {RUNS_PAGE_SIZE} OFFSET {}",
            u64::from(page - 1) * u64::from(RUNS_PAGE_SIZE)
        )))
        .bind(&self.tid)
        .bind(&self.tid)
        .bind(from)
        .bind(to)
        .bind(agent.as_deref())
        .bind(agent.as_deref())
        .fetch_all(&self.pool)
        .await?;
        let runs = rows
            .iter()
            .map(|row| {
                Ok(RunWithUsage {
                    run: run_from_row(row)?,
                    usage: RunUsageTotals {
                        usage_calls: u("usage_calls", row.try_get("u_calls")?)?,
                        input_tokens: u("input_tokens", row.try_get("u_input")?)?,
                        output_tokens: u("output_tokens", row.try_get("u_output")?)?,
                        cache_creation_tokens: u(
                            "cache_creation_tokens",
                            row.try_get("u_cache_w")?,
                        )?,
                        cache_read_tokens: u("cache_read_tokens", row.try_get("u_cache_r")?)?,
                        platform_cost_micros: u("cost_micros", row.try_get("u_cost")?)?,
                        has_platform_usage: row.try_get::<i64, _>("u_platform_rows")? > 0,
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(RunsPage {
            runs,
            page,
            page_size: RUNS_PAGE_SIZE,
            total: u("total", total)?,
        })
    }
}

impl OperatorStore {
    /// Looks a run up by id across tenants (operator CLI only).
    pub async fn get_run(&self, run_id: &str) -> Result<Option<RunRecord>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {RUN_COLUMNS} FROM runs WHERE run_id = ?"
        )))
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(run_from_row).transpose()
    }

    /// Marks every run still `running` as `interrupted`, ended now. Call once
    /// at startup: the process is the only writer, so a `running` row then
    /// belongs to a previous process. Returns how many rows changed.
    pub async fn mark_interrupted_runs(&self) -> Result<u64> {
        let done = sqlx::query(
            "UPDATE runs SET result = 'interrupted', ended_at = ? WHERE result = 'running'",
        )
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    /// Every `model_usage` row of run `run_id` across tenants, oldest first
    /// (operator CLI only; all call kinds).
    pub async fn run_usage(&self, run_id: &str) -> Result<Vec<RunUsageRow>> {
        let rows = sqlx::query(
            "SELECT created_at, agent_key, provider, model, input_tokens, output_tokens,
                    cache_creation_tokens, cache_read_tokens, image_input_tokens,
                    image_output_tokens, cost_micros, credential_source, priced, call_kind
             FROM model_usage WHERE run_id = ? ORDER BY id",
        )
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let agent: String = row.try_get("agent_key")?;
                let source: String = row.try_get("credential_source")?;
                let kind: String = row.try_get("call_kind")?;
                Ok(RunUsageRow {
                    created_at: row.try_get("created_at")?,
                    agent_key: parse_agent_key(&agent)?,
                    provider: row.try_get("provider")?,
                    model: row.try_get("model")?,
                    input_tokens: u("input_tokens", row.try_get("input_tokens")?)?,
                    output_tokens: u("output_tokens", row.try_get("output_tokens")?)?,
                    cache_creation_tokens: u(
                        "cache_creation_tokens",
                        row.try_get("cache_creation_tokens")?,
                    )?,
                    cache_read_tokens: u("cache_read_tokens", row.try_get("cache_read_tokens")?)?,
                    image_input_tokens: u(
                        "image_input_tokens",
                        row.try_get("image_input_tokens")?,
                    )?,
                    image_output_tokens: u(
                        "image_output_tokens",
                        row.try_get("image_output_tokens")?,
                    )?,
                    cost_micros: u("cost_micros", row.try_get("cost_micros")?)?,
                    credential_source: match source.as_str() {
                        "platform" => CredentialSource::Platform,
                        "tenant" => CredentialSource::Tenant,
                        other => {
                            return Err(StoreError::Corrupt(format!(
                                "unknown credential source {other:?}"
                            )));
                        }
                    },
                    priced: row.try_get::<i64, _>("priced")? != 0,
                    call_kind: CallKind::parse(&kind).ok_or_else(|| {
                        StoreError::Corrupt(format!("unknown call kind {kind:?}"))
                    })?,
                })
            })
            .collect()
    }
}
