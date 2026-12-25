//! Schedules and their run records, scoped by tenant and agent.

use std::fmt;

use agents_core::{AgentKey, TenantId};
use chrono::{DateTime, Utc};
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::proposals::ProposalId;
use crate::tenant::TenantStore;
use crate::{Result, StoreError, now, parse_agent_key, ts};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct ScheduleId(pub Uuid);

impl fmt::Display for ScheduleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct ScheduleRunId(pub Uuid);

/// Input for [`TenantStore::create_schedule`]. Cron and timezone are stored as
/// given; validating them and computing `next_run_at` is the scheduler's job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSchedule {
    pub cron: String,
    pub timezone: String,
    pub prompt: String,
    /// Where results are delivered.
    pub channel_kind: String,
    pub channel_key: String,
    pub next_run_at: DateTime<Utc>,
    pub created_by: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    pub id: ScheduleId,
    pub tenant_id: TenantId,
    pub agent_key: AgentKey,
    pub cron: String,
    pub timezone: String,
    pub prompt: String,
    pub channel_kind: String,
    pub channel_key: String,
    pub paused: bool,
    pub next_run_at: DateTime<Utc>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ScheduleRow {
    id: ScheduleId,
    cron: String,
    timezone: String,
    prompt: String,
    channel_kind: String,
    channel_key: String,
    paused: bool,
    next_run_at: DateTime<Utc>,
    created_by: String,
    created_at: DateTime<Utc>,
}

impl ScheduleRow {
    fn into_schedule(self, tenant_id: TenantId, agent_key: AgentKey) -> Schedule {
        Schedule {
            id: self.id,
            tenant_id,
            agent_key,
            cron: self.cron,
            timezone: self.timezone,
            prompt: self.prompt,
            channel_kind: self.channel_kind,
            channel_key: self.channel_key,
            paused: self.paused,
            next_run_at: self.next_run_at,
            created_by: self.created_by,
            created_at: self.created_at,
        }
    }
}

const SCHEDULE_COLUMNS: &str = "id, cron, timezone, prompt, channel_kind, channel_key, paused, \
                                next_run_at, created_by, created_at";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Succeeded,
    Failed,
    /// Not executed because the previous run was still in progress.
    Skipped,
}

impl RunStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "skipped" => Self::Skipped,
            other => return Err(StoreError::Corrupt(format!("unknown run status {other:?}"))),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleRun {
    pub id: ScheduleRunId,
    pub schedule_id: ScheduleId,
    pub tenant_id: TenantId,
    pub agent_key: AgentKey,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
    pub detail: String,
    /// Whether the result reached its destination; `None` while running,
    /// for skipped runs and for runs recorded before delivery was tracked.
    pub delivery: Option<DeliveryStatus>,
}

/// Outcome of delivering a run's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryStatus {
    Delivered,
    /// Not delivered; the error is shown to the workspace's members (never
    /// secrets).
    Failed {
        error: String,
    },
}

#[derive(sqlx::FromRow)]
struct RunRow {
    id: ScheduleRunId,
    schedule_id: ScheduleId,
    started_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
    status: String,
    detail: String,
    delivery_status: Option<String>,
    delivery_error: Option<String>,
}

const RUN_COLUMNS: &str =
    "id, schedule_id, started_at, finished_at, status, detail, delivery_status, delivery_error";

impl RunRow {
    fn into_run(self, tenant_id: TenantId, agent_key: AgentKey) -> Result<ScheduleRun> {
        let delivery = match self.delivery_status.as_deref() {
            None => None,
            Some("delivered") => Some(DeliveryStatus::Delivered),
            Some("failed") => Some(DeliveryStatus::Failed {
                error: self.delivery_error.unwrap_or_default(),
            }),
            Some(other) => {
                return Err(StoreError::Corrupt(format!(
                    "unknown delivery status {other:?}"
                )));
            }
        };
        Ok(ScheduleRun {
            id: self.id,
            schedule_id: self.schedule_id,
            tenant_id,
            agent_key,
            started_at: self.started_at,
            finished_at: self.finished_at,
            status: RunStatus::parse(&self.status)?,
            detail: self.detail,
            delivery,
        })
    }
}

/// The settings of an existing schedule replaced by
/// [`TenantStore::update_schedule`]; `next_run_at` is recomputed by the
/// scheduler from the new cron expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleUpdate {
    pub cron: String,
    pub timezone: String,
    pub prompt: String,
    pub channel_kind: String,
    pub channel_key: String,
    pub next_run_at: DateTime<Utc>,
}

/// Who changed a schedule: a Discord user id (the console or `/schedule`
/// member, or the person an agent acted for) and, for changes made by an
/// agent, its run id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedBy {
    pub user_id: String,
    pub via_run: Option<String>,
}

/// The last change recorded on a schedule ([`TenantStore::schedule_audit`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleAudit {
    pub changed_by: ChangedBy,
    pub changed_at: DateTime<Utc>,
}

/// Checks that depend on other rows, run in the same transaction as a
/// write so concurrent writers cannot get around them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleChecks {
    /// Maximum number of the agent's schedules plus its pending `create`
    /// proposals (not past their expiry). `None`: no limit.
    pub max_schedules: Option<u32>,
    /// `(channel_kind, channel_key)` of a channel that must be bound to the
    /// agent in this tenant (the delivery channel). `None`: not checked
    /// (e.g. delivery by direct message).
    pub bound_channel: Option<(String, String)>,
}

/// Why a checked write was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckFailure {
    /// The schedule does not exist (or belongs to another agent or tenant).
    TargetMissing,
    /// [`ScheduleChecks::max_schedules`] would be exceeded.
    LimitReached,
    /// [`ScheduleChecks::bound_channel`] is not bound to the agent.
    ChannelNotBound,
}

pub(crate) async fn insert_schedule(
    conn: &mut SqliteConnection,
    tid: &str,
    tenant_id: TenantId,
    agent: AgentKey,
    new: NewSchedule,
) -> Result<Schedule> {
    let schedule = Schedule {
        id: ScheduleId(Uuid::new_v4()),
        tenant_id,
        agent_key: agent,
        cron: new.cron,
        timezone: new.timezone,
        prompt: new.prompt,
        channel_kind: new.channel_kind,
        channel_key: new.channel_key,
        paused: false,
        next_run_at: ts(new.next_run_at),
        created_by: new.created_by,
        created_at: now(),
    };
    sqlx::query(
        "INSERT INTO schedules (id, tenant_id, agent_key, cron, timezone, prompt, channel_kind,
            channel_key, paused, next_run_at, created_by, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(schedule.id)
    .bind(tid)
    .bind(agent.to_string())
    .bind(&schedule.cron)
    .bind(&schedule.timezone)
    .bind(&schedule.prompt)
    .bind(&schedule.channel_kind)
    .bind(&schedule.channel_key)
    .bind(schedule.paused)
    .bind(schedule.next_run_at)
    .bind(&schedule.created_by)
    .bind(schedule.created_at)
    .execute(&mut *conn)
    .await
    .map_err(|e| {
        if crate::is_foreign_key_violation(&e) {
            StoreError::NotFound(format!("agent {agent}"))
        } else {
            e.into()
        }
    })?;
    Ok(schedule)
}

/// Replaces the settings of `agent`'s schedule `id`; false if there is none.
pub(crate) async fn update_schedule_row(
    conn: &mut SqliteConnection,
    tid: &str,
    akey: &str,
    id: ScheduleId,
    update: &ScheduleUpdate,
    by: &ChangedBy,
    at: DateTime<Utc>,
) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE schedules SET cron = ?, timezone = ?, prompt = ?, channel_kind = ?,
            channel_key = ?, next_run_at = ?, changed_by = ?, changed_via_run = ?, changed_at = ?
         WHERE tenant_id = ? AND agent_key = ? AND id = ?",
    )
    .bind(&update.cron)
    .bind(&update.timezone)
    .bind(&update.prompt)
    .bind(&update.channel_kind)
    .bind(&update.channel_key)
    .bind(ts(update.next_run_at))
    .bind(&by.user_id)
    .bind(&by.via_run)
    .bind(ts(at))
    .bind(tid)
    .bind(akey)
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// The target schedule (if any) exists and the delivery channel (if
/// checked) is bound to the agent.
pub(crate) async fn check_target_and_binding(
    conn: &mut SqliteConnection,
    tid: &str,
    akey: &str,
    target: Option<ScheduleId>,
    checks: &ScheduleChecks,
) -> Result<Result<(), CheckFailure>> {
    if let Some(target) = target {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM schedules WHERE tenant_id = ? AND agent_key = ? AND id = ?)",
        )
        .bind(tid)
        .bind(akey)
        .bind(target)
        .fetch_one(&mut *conn)
        .await?;
        if !exists {
            return Ok(Err(CheckFailure::TargetMissing));
        }
    }
    if let Some((kind, key)) = &checks.bound_channel {
        let bound: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM channel_bindings
                WHERE tenant_id = ? AND channel_kind = ? AND channel_key = ? AND agent_key = ?)",
        )
        .bind(tid)
        .bind(kind)
        .bind(key)
        .bind(akey)
        .fetch_one(&mut *conn)
        .await?;
        if !bound {
            return Ok(Err(CheckFailure::ChannelNotBound));
        }
    }
    Ok(Ok(()))
}

/// Schedules plus pending, unexpired `create` proposals of the agent, not
/// counting the proposal `excluding`.
async fn slots_used(
    conn: &mut SqliteConnection,
    tid: &str,
    akey: &str,
    excluding: Option<ProposalId>,
    at: DateTime<Utc>,
) -> Result<u64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM schedules WHERE tenant_id = ? AND agent_key = ?)
              + (SELECT COUNT(*) FROM schedule_proposals
                 WHERE tenant_id = ? AND agent_key = ? AND kind = 'create' AND status = 'pending'
                   AND expires_at > ? AND (? IS NULL OR id <> ?))",
    )
    .bind(tid)
    .bind(akey)
    .bind(tid)
    .bind(akey)
    .bind(ts(at))
    .bind(excluding)
    .bind(excluding)
    .fetch_one(&mut *conn)
    .await?;
    Ok(n.max(0).unsigned_abs())
}

/// One more schedule fits within [`ScheduleChecks::max_schedules`].
pub(crate) async fn check_slots(
    conn: &mut SqliteConnection,
    tid: &str,
    akey: &str,
    checks: &ScheduleChecks,
    excluding: Option<ProposalId>,
    at: DateTime<Utc>,
) -> Result<Result<(), CheckFailure>> {
    let Some(max) = checks.max_schedules else {
        return Ok(Ok(()));
    };
    if slots_used(conn, tid, akey, excluding, at).await? >= u64::from(max) {
        Ok(Err(CheckFailure::LimitReached))
    } else {
        Ok(Ok(()))
    }
}

impl TenantStore {
    /// Stores a schedule without any checks (see
    /// [`TenantStore::create_schedule_checked`]).
    pub async fn create_schedule(&self, agent: AgentKey, new: NewSchedule) -> Result<Schedule> {
        let mut conn = self.pool.acquire().await?;
        insert_schedule(&mut conn, &self.tid, self.tenant_id(), agent, new).await
    }

    /// Stores a schedule if `checks` pass, in one transaction. `now` decides
    /// which pending proposals have expired (and no longer count towards
    /// the limit). [`StoreError::NotFound`] if the tenant has no such agent.
    pub async fn create_schedule_checked(
        &self,
        agent: AgentKey,
        new: NewSchedule,
        checks: &ScheduleChecks,
        now: DateTime<Utc>,
    ) -> Result<Result<Schedule, CheckFailure>> {
        let akey = agent.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        if let Err(f) = check_target_and_binding(&mut tx, &self.tid, &akey, None, checks).await? {
            return Ok(Err(f));
        }
        if let Err(f) = check_slots(&mut tx, &self.tid, &akey, checks, None, now).await? {
            return Ok(Err(f));
        }
        let schedule = insert_schedule(&mut tx, &self.tid, self.tenant_id(), agent, new).await?;
        tx.commit().await?;
        Ok(Ok(schedule))
    }

    /// Replaces the settings of `agent`'s schedule `id` if `checks` pass
    /// (`max_schedules` is ignored: the number of schedules does not
    /// change), in one transaction, and records who changed it.
    pub async fn update_schedule(
        &self,
        agent: AgentKey,
        id: ScheduleId,
        update: &ScheduleUpdate,
        checks: &ScheduleChecks,
        by: &ChangedBy,
    ) -> Result<Result<Schedule, CheckFailure>> {
        let akey = agent.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        if let Err(f) =
            check_target_and_binding(&mut tx, &self.tid, &akey, Some(id), checks).await?
        {
            return Ok(Err(f));
        }
        if !update_schedule_row(&mut tx, &self.tid, &akey, id, update, by, now()).await? {
            return Ok(Err(CheckFailure::TargetMissing));
        }
        tx.commit().await?;
        Ok(self
            .schedule(agent, id)
            .await?
            .ok_or(CheckFailure::TargetMissing))
    }

    /// Number of `agent`'s schedules plus its pending, unexpired `create`
    /// proposals (what [`ScheduleChecks::max_schedules`] limits).
    pub async fn schedule_slots_used(&self, agent: AgentKey, at: DateTime<Utc>) -> Result<u64> {
        let mut conn = self.pool.acquire().await?;
        slots_used(&mut conn, &self.tid, &agent.to_string(), None, at).await
    }

    /// Pauses or unpauses (without changing `next_run_at`) a schedule and
    /// records who did it. Returns false if `agent` has no such schedule.
    pub async fn set_schedule_paused_by(
        &self,
        agent: AgentKey,
        id: ScheduleId,
        paused: bool,
        by: &ChangedBy,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE schedules SET paused = ?, changed_by = ?, changed_via_run = ?, changed_at = ?
             WHERE tenant_id = ? AND agent_key = ? AND id = ?",
        )
        .bind(paused)
        .bind(&by.user_id)
        .bind(&by.via_run)
        .bind(now())
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Unpauses a schedule with a new `next_run_at` in one statement and
    /// records who did it. Returns false if `agent` has no such schedule.
    pub async fn resume_schedule(
        &self,
        agent: AgentKey,
        id: ScheduleId,
        next_run_at: DateTime<Utc>,
        by: &ChangedBy,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE schedules SET paused = 0, next_run_at = ?, changed_by = ?,
                changed_via_run = ?, changed_at = ?
             WHERE tenant_id = ? AND agent_key = ? AND id = ?",
        )
        .bind(ts(next_run_at))
        .bind(&by.user_id)
        .bind(&by.via_run)
        .bind(now())
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The last recorded change of `agent`'s schedule `id`; `None` if there
    /// is no such schedule or it was never changed after creation.
    pub async fn schedule_audit(
        &self,
        agent: AgentKey,
        id: ScheduleId,
    ) -> Result<Option<ScheduleAudit>> {
        type Row = (Option<String>, Option<String>, Option<DateTime<Utc>>);
        let row: Option<Row> = sqlx::query_as(
            "SELECT changed_by, changed_via_run, changed_at FROM schedules
             WHERE tenant_id = ? AND agent_key = ? AND id = ?",
        )
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some((Some(user_id), via_run, Some(changed_at))) => Some(ScheduleAudit {
                changed_by: ChangedBy { user_id, via_run },
                changed_at,
            }),
            _ => None,
        })
    }

    /// All of `agent`'s schedules, oldest first.
    pub async fn list_schedules(&self, agent: AgentKey) -> Result<Vec<Schedule>> {
        let sql = format!(
            "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE tenant_id = ? AND agent_key = ? ORDER BY created_at, id"
        );
        Ok(sqlx::query_as::<_, ScheduleRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(agent.to_string())
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| r.into_schedule(self.tenant_id(), agent))
            .collect())
    }

    /// The tenant's unpaused schedules (of every agent), soonest
    /// `next_run_at` first (console overview). Not limited: whether an
    /// agent is disabled lives in its definition, so the caller drops
    /// those before taking the first few.
    pub async fn upcoming_schedules(&self) -> Result<Vec<Schedule>> {
        #[derive(sqlx::FromRow)]
        struct Row {
            agent_key: String,
            #[sqlx(flatten)]
            schedule: ScheduleRow,
        }
        let sql = format!(
            "SELECT agent_key, {SCHEDULE_COLUMNS} FROM schedules
             WHERE tenant_id = ? AND paused = 0 AND next_run_at IS NOT NULL
             ORDER BY next_run_at, id"
        );
        sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| {
                let agent = parse_agent_key(&r.agent_key)?;
                Ok(r.schedule.into_schedule(self.tenant_id(), agent))
            })
            .collect()
    }

    /// `agent`'s unpaused schedules whose `next_run_at` is at or before `at`.
    pub async fn due_schedules(&self, agent: AgentKey, at: DateTime<Utc>) -> Result<Vec<Schedule>> {
        let sql = format!(
            "SELECT {SCHEDULE_COLUMNS} FROM schedules
             WHERE tenant_id = ? AND agent_key = ? AND paused = 0 AND next_run_at <= ?
             ORDER BY next_run_at, id"
        );
        Ok(sqlx::query_as::<_, ScheduleRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(agent.to_string())
            .bind(ts(at))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| r.into_schedule(self.tenant_id(), agent))
            .collect())
    }

    pub async fn schedule(&self, agent: AgentKey, id: ScheduleId) -> Result<Option<Schedule>> {
        let sql = format!(
            "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE tenant_id = ? AND agent_key = ? AND id = ?"
        );
        Ok(sqlx::query_as::<_, ScheduleRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(agent.to_string())
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| r.into_schedule(self.tenant_id(), agent)))
    }

    /// Pauses or resumes a schedule. Returns false if `agent` has no such schedule.
    pub async fn set_schedule_paused(
        &self,
        agent: AgentKey,
        id: ScheduleId,
        paused: bool,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE schedules SET paused = ? WHERE tenant_id = ? AND agent_key = ? AND id = ?",
        )
        .bind(paused)
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Sets the next fire time. Returns false if `agent` has no such schedule.
    pub async fn set_schedule_next_run(
        &self,
        agent: AgentKey,
        id: ScheduleId,
        next_run_at: DateTime<Utc>,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE schedules SET next_run_at = ? WHERE tenant_id = ? AND agent_key = ? AND id = ?",
        )
        .bind(ts(next_run_at))
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Deletes a schedule and its run records. Returns false if `agent` has
    /// no such schedule.
    pub async fn delete_schedule(&self, agent: AgentKey, id: ScheduleId) -> Result<bool> {
        let done =
            sqlx::query("DELETE FROM schedules WHERE tenant_id = ? AND agent_key = ? AND id = ?")
                .bind(&self.tid)
                .bind(agent.to_string())
                .bind(id)
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Records the start of a run. Returns `None` if `agent` has no such schedule.
    pub async fn start_run(
        &self,
        agent: AgentKey,
        schedule_id: ScheduleId,
    ) -> Result<Option<ScheduleRunId>> {
        self.insert_run(agent, schedule_id, RunStatus::Running, None, "")
            .await
    }

    /// Records a run that was skipped (e.g. because the previous one was still
    /// running). Returns `None` if `agent` has no such schedule.
    pub async fn record_skipped_run(
        &self,
        agent: AgentKey,
        schedule_id: ScheduleId,
        detail: &str,
    ) -> Result<Option<ScheduleRunId>> {
        self.insert_run(agent, schedule_id, RunStatus::Skipped, Some(now()), detail)
            .await
    }

    async fn insert_run(
        &self,
        agent: AgentKey,
        schedule_id: ScheduleId,
        status: RunStatus,
        finished_at: Option<DateTime<Utc>>,
        detail: &str,
    ) -> Result<Option<ScheduleRunId>> {
        let id = ScheduleRunId(Uuid::new_v4());
        // Selecting from `schedules` both scopes the insert to `agent` and
        // reports a missing schedule as zero inserted rows.
        let done = sqlx::query(
            "INSERT INTO schedule_runs
                (id, schedule_id, tenant_id, agent_key, started_at, finished_at, status, detail)
             SELECT ?, id, tenant_id, agent_key, ?, ?, ?, ?
             FROM schedules WHERE tenant_id = ? AND agent_key = ? AND id = ?",
        )
        .bind(id)
        .bind(now())
        .bind(finished_at)
        .bind(status.as_str())
        .bind(detail)
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(schedule_id)
        .execute(&self.pool)
        .await?;
        Ok((done.rows_affected() > 0).then_some(id))
    }

    /// Marks an unfinished run as finished with `status` (which must not be
    /// [`RunStatus::Running`]). Returns false if `agent` has no such
    /// unfinished run.
    pub async fn finish_run(
        &self,
        agent: AgentKey,
        run_id: ScheduleRunId,
        status: RunStatus,
        detail: &str,
    ) -> Result<bool> {
        if status == RunStatus::Running {
            return Err(StoreError::InvalidArgument(
                "finish_run requires a terminal status".into(),
            ));
        }
        let done = sqlx::query(
            "UPDATE schedule_runs SET finished_at = ?, status = ?, detail = ?
             WHERE tenant_id = ? AND agent_key = ? AND id = ? AND finished_at IS NULL",
        )
        .bind(now())
        .bind(status.as_str())
        .bind(detail)
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Whether the schedule has a run that has not finished yet.
    pub async fn has_unfinished_run(
        &self,
        agent: AgentKey,
        schedule_id: ScheduleId,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM schedule_runs
                WHERE tenant_id = ? AND agent_key = ? AND schedule_id = ? AND finished_at IS NULL)",
        )
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(schedule_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Marks all of `agent`'s unfinished runs as failed, e.g. on startup after
    /// a crash, so they no longer block new runs. Returns how many were closed.
    pub async fn fail_unfinished_runs(&self, agent: AgentKey, detail: &str) -> Result<u64> {
        let done = sqlx::query(
            "UPDATE schedule_runs SET finished_at = ?, status = 'failed', detail = ?
             WHERE tenant_id = ? AND agent_key = ? AND finished_at IS NULL",
        )
        .bind(now())
        .bind(detail)
        .bind(&self.tid)
        .bind(agent.to_string())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    /// The most recent runs of a schedule, newest first.
    pub async fn list_runs(
        &self,
        agent: AgentKey,
        schedule_id: ScheduleId,
        limit: u32,
    ) -> Result<Vec<ScheduleRun>> {
        let sql = format!(
            "SELECT {RUN_COLUMNS} FROM schedule_runs
             WHERE tenant_id = ? AND agent_key = ? AND schedule_id = ?
             ORDER BY started_at DESC, rowid DESC LIMIT ?"
        );
        sqlx::query_as::<_, RunRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(agent.to_string())
            .bind(schedule_id)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| r.into_run(self.tenant_id(), agent))
            .collect()
    }

    /// The most recent run of each of `agent`'s schedules that has one.
    pub async fn latest_runs(&self, agent: AgentKey) -> Result<Vec<ScheduleRun>> {
        let sql = format!(
            "SELECT {RUN_COLUMNS} FROM (
                SELECT *, ROW_NUMBER() OVER (
                    PARTITION BY schedule_id ORDER BY started_at DESC, rowid DESC) AS n
                FROM schedule_runs WHERE tenant_id = ? AND agent_key = ?)
             WHERE n = 1 ORDER BY started_at DESC"
        );
        sqlx::query_as::<_, RunRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(agent.to_string())
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| r.into_run(self.tenant_id(), agent))
            .collect()
    }

    /// Records whether a run's result was delivered. Returns false if
    /// `agent` has no such run.
    pub async fn record_delivery(
        &self,
        agent: AgentKey,
        run_id: ScheduleRunId,
        delivery: &DeliveryStatus,
    ) -> Result<bool> {
        let (status, error) = match delivery {
            DeliveryStatus::Delivered => ("delivered", None),
            DeliveryStatus::Failed { error } => ("failed", Some(error.as_str())),
        };
        let done = sqlx::query(
            "UPDATE schedule_runs SET delivery_status = ?, delivery_error = ?
             WHERE tenant_id = ? AND agent_key = ? AND id = ?",
        )
        .bind(status)
        .bind(error)
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};

    use super::*;

    fn new_schedule(next: DateTime<Utc>) -> NewSchedule {
        NewSchedule {
            cron: "0 9 * * 1-5".into(),
            timezone: "Asia/Taipei".into(),
            prompt: "summarize".into(),
            channel_kind: "discord".into(),
            channel_key: "123".into(),
            next_run_at: next,
            created_by: "admin".into(),
        }
    }

    #[tokio::test]
    async fn schedule_crud_and_due() {
        let (store, agent) = crate::test_util::agent("a").await;
        let a = agent.key();
        let store = store.tenant(agent.tenant_id());
        let t0 = Utc.with_ymd_and_hms(2026, 1, 1, 9, 0, 0).unwrap();

        let s = store.create_schedule(a, new_schedule(t0)).await.unwrap();
        assert_eq!(store.schedule(a, s.id).await.unwrap(), Some(s.clone()));
        assert_eq!(
            store.list_schedules(a).await.unwrap(),
            std::slice::from_ref(&s)
        );

        assert!(
            store
                .due_schedules(a, t0 - Duration::seconds(1))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.due_schedules(a, t0).await.unwrap(),
            std::slice::from_ref(&s)
        );

        assert!(store.set_schedule_paused(a, s.id, true).await.unwrap());
        assert!(store.schedule(a, s.id).await.unwrap().unwrap().paused);
        assert!(store.due_schedules(a, t0).await.unwrap().is_empty());
        assert!(store.set_schedule_paused(a, s.id, false).await.unwrap());

        let t1 = t0 + Duration::days(1);
        assert!(store.set_schedule_next_run(a, s.id, t1).await.unwrap());
        assert_eq!(
            store.schedule(a, s.id).await.unwrap().unwrap().next_run_at,
            t1
        );
        assert!(store.due_schedules(a, t0).await.unwrap().is_empty());

        assert!(store.delete_schedule(a, s.id).await.unwrap());
        assert!(!store.delete_schedule(a, s.id).await.unwrap());
        assert_eq!(store.schedule(a, s.id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn upcoming_schedules_are_tenant_wide_unpaused_and_ordered() {
        let (store, agent) = crate::test_util::agent("a").await;
        let a = agent.key();
        let ts_a = store.tenant(agent.tenant_id());
        let b = ts_a
            .create_agent(crate::test_util::definition("b"))
            .await
            .unwrap()
            .key;
        let t0 = Utc.with_ymd_and_hms(2026, 1, 1, 9, 0, 0).unwrap();
        let late = ts_a
            .create_schedule(a, new_schedule(t0 + Duration::hours(3)))
            .await
            .unwrap();
        let early = ts_a
            .create_schedule(b, new_schedule(t0 + Duration::hours(1)))
            .await
            .unwrap();
        let mid = ts_a
            .create_schedule(a, new_schedule(t0 + Duration::hours(2)))
            .await
            .unwrap();
        let paused = ts_a.create_schedule(b, new_schedule(t0)).await.unwrap();
        assert!(ts_a.set_schedule_paused(b, paused.id, true).await.unwrap());

        // Another tenant's schedule runs sooner but must not appear.
        let other = store
            .operator()
            .create_tenant("other", "owner2")
            .await
            .unwrap();
        let ts_o = store.tenant(other.id);
        let oa = ts_o
            .create_agent(crate::test_util::definition("a"))
            .await
            .unwrap()
            .key;
        ts_o.create_schedule(oa, new_schedule(t0 - Duration::hours(5)))
            .await
            .unwrap();

        let got = ts_a.upcoming_schedules().await.unwrap();
        let ids: Vec<_> = got.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![early.id, mid.id, late.id]);
        assert_eq!(got[0].agent_key, b);
        assert_eq!(got[1].agent_key, a);
        assert!(got.iter().all(|s| s.tenant_id == agent.tenant_id()));
    }

    #[tokio::test]
    async fn due_comparison_ignores_subseconds() {
        let (store, agent) = crate::test_util::agent("a").await;
        let a = agent.key();
        let store = store.tenant(agent.tenant_id());
        let t0 = Utc.with_ymd_and_hms(2026, 1, 1, 9, 0, 0).unwrap();
        store.create_schedule(a, new_schedule(t0)).await.unwrap();
        let later = t0 + Duration::milliseconds(500);
        assert_eq!(store.due_schedules(a, later).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_lifecycle() {
        let (store, agent) = crate::test_util::agent("a").await;
        let a = agent.key();
        let store = store.tenant(agent.tenant_id());
        let s = store
            .create_schedule(a, new_schedule(Utc::now()))
            .await
            .unwrap();

        assert!(!store.has_unfinished_run(a, s.id).await.unwrap());
        let run = store.start_run(a, s.id).await.unwrap().unwrap();
        assert!(store.has_unfinished_run(a, s.id).await.unwrap());

        let skipped = store
            .record_skipped_run(a, s.id, "previous run in progress")
            .await
            .unwrap();
        assert!(skipped.is_some());
        assert!(store.has_unfinished_run(a, s.id).await.unwrap());

        assert!(matches!(
            store.finish_run(a, run, RunStatus::Running, "").await,
            Err(StoreError::InvalidArgument(_))
        ));
        assert!(
            store
                .finish_run(a, run, RunStatus::Succeeded, "ok")
                .await
                .unwrap()
        );
        assert!(
            !store
                .finish_run(a, run, RunStatus::Failed, "again")
                .await
                .unwrap()
        );
        assert!(!store.has_unfinished_run(a, s.id).await.unwrap());

        let runs = store.list_runs(a, s.id, 10).await.unwrap();
        assert_eq!(runs.len(), 2);
        let finished = runs.iter().find(|r| r.id == run).unwrap();
        assert_eq!(finished.status, RunStatus::Succeeded);
        assert_eq!(finished.detail, "ok");
        assert!(finished.finished_at.is_some());
        assert!(runs.iter().any(|r| r.status == RunStatus::Skipped));

        // Unknown schedule: nothing recorded.
        let missing = ScheduleId(Uuid::new_v4());
        assert_eq!(store.start_run(a, missing).await.unwrap(), None);
    }

    #[tokio::test]
    async fn fail_unfinished_runs_unblocks_schedule() {
        let (store, agent) = crate::test_util::agent("a").await;
        let a = agent.key();
        let store = store.tenant(agent.tenant_id());
        let s = store
            .create_schedule(a, new_schedule(Utc::now()))
            .await
            .unwrap();
        store.start_run(a, s.id).await.unwrap().unwrap();
        assert_eq!(store.fail_unfinished_runs(a, "restart").await.unwrap(), 1);
        assert!(!store.has_unfinished_run(a, s.id).await.unwrap());
        assert_eq!(
            store.list_runs(a, s.id, 1).await.unwrap()[0].status,
            RunStatus::Failed
        );
    }

    #[tokio::test]
    async fn deleting_schedule_cascades_to_runs() {
        let (store, agent) = crate::test_util::agent("a").await;
        let a = agent.key();
        let store = store.tenant(agent.tenant_id());
        let s = store
            .create_schedule(a, new_schedule(Utc::now()))
            .await
            .unwrap();
        store.start_run(a, s.id).await.unwrap().unwrap();
        store.delete_schedule(a, s.id).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schedule_runs")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
    }
}
