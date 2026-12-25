//! Schedule proposals: changes to an agent's schedules requested by the
//! agent itself, which take effect only once a workspace admin approves
//! them (agent-schedules design D3).
//!
//! The store keeps the records and applies an approved proposal in one
//! transaction together with the checks that depend on other rows (the
//! target schedule still exists, the per-agent limit, the delivery channel
//! is still bound to the agent). Validating cron expressions, time zones
//! and intervals is the scheduler's job.

use std::fmt;
use std::str::FromStr;

use agents_core::{AgentKey, TenantId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::schedules::{
    CheckFailure, NewSchedule, ScheduleChecks, ScheduleId, ScheduleUpdate, check_slots,
    check_target_and_binding, insert_schedule, update_schedule_row,
};
use crate::tenant::TenantStore;
use crate::{Result, StoreError, parse_agent_key, ts};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct ProposalId(pub Uuid);

impl fmt::Display for ProposalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for ProposalId {
    type Err = uuid::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.trim().parse().map(Self)
    }
}

/// What a proposal asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProposalKind {
    /// A new schedule.
    Create,
    /// New settings for an existing schedule.
    Update,
    /// Delete an existing schedule.
    Delete,
    /// Resume a paused schedule.
    Resume,
}

impl ProposalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::Resume => "resume",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "create" => Self::Create,
            "update" => Self::Update,
            "delete" => Self::Delete,
            "resume" => Self::Resume,
            other => {
                return Err(StoreError::Corrupt(format!(
                    "unknown proposal kind {other:?}"
                )));
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProposalStatus {
    /// Waiting for an admin.
    Pending,
    /// Approved and applied.
    Approved,
    Rejected,
    /// Not decided within its lifetime (24 hours).
    Expired,
    /// Approved, but could not be applied (see
    /// [`ScheduleProposal::failure`]).
    Failed,
}

impl ProposalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
            Self::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "pending" => Self::Pending,
            "approved" => Self::Approved,
            "rejected" => Self::Rejected,
            "expired" => Self::Expired,
            "failed" => Self::Failed,
            other => {
                return Err(StoreError::Corrupt(format!(
                    "unknown proposal status {other:?}"
                )));
            }
        })
    }

    pub fn is_final(self) -> bool {
        self != Self::Pending
    }
}

/// Why an approved proposal was not applied. Stored as a stable code so
/// the console can show it in the viewer's language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProposalFailure {
    /// The schedule the proposal is about no longer exists.
    TargetMissing,
    /// The agent already has the maximum number of schedules.
    LimitReached,
    /// The delivery channel is no longer bound to the agent.
    ChannelNotBound,
    /// The proposed schedule is no longer valid (e.g. the platform's
    /// minimum interval was raised).
    Invalid,
}

impl ProposalFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TargetMissing => "target_missing",
            Self::LimitReached => "limit_reached",
            Self::ChannelNotBound => "channel_not_bound",
            Self::Invalid => "invalid",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "target_missing" => Self::TargetMissing,
            "limit_reached" => Self::LimitReached,
            "channel_not_bound" => Self::ChannelNotBound,
            "invalid" => Self::Invalid,
            other => {
                return Err(StoreError::Corrupt(format!(
                    "unknown proposal failure {other:?}"
                )));
            }
        })
    }
}

impl From<CheckFailure> for ProposalFailure {
    fn from(f: CheckFailure) -> Self {
        match f {
            CheckFailure::TargetMissing => Self::TargetMissing,
            CheckFailure::LimitReached => Self::LimitReached,
            CheckFailure::ChannelNotBound => Self::ChannelNotBound,
        }
    }
}

/// The settings of a schedule as proposed (already normalized by the
/// scheduler: trimmed cron, canonical time zone name).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDraft {
    pub cron: String,
    pub timezone: String,
    pub prompt: String,
    /// Delivery: `discord` (a bound channel) or `discord_dm` (a direct
    /// message), see the scheduler's delivery model.
    pub channel_kind: String,
    /// Channel id, or the recipient's user id for a direct message.
    pub channel_key: String,
}

/// A schedule as it was when a proposal about it was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleSnapshot {
    #[serde(flatten)]
    pub settings: ScheduleDraft,
    pub paused: bool,
    pub next_run_at: DateTime<Utc>,
}

/// Stored as JSON in `schedule_proposals.payload`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProposalPayload {
    /// The full proposed schedule (`create`, `update`); `None` for
    /// `delete` and `resume`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<ScheduleDraft>,
    /// The schedule at proposal time (`update`, `delete`, `resume`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<ScheduleSnapshot>,
}

/// Where the proposal was made, so results can be posted back there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProposalOrigin {
    pub guild_id: Option<String>,
    /// The bound channel.
    pub channel_id: Option<String>,
    /// The thread of the conversation in which the agent proposed.
    pub thread_id: Option<String>,
    /// Channel kind of that conversation (console-webchat D10); `None` for
    /// proposals made before it was recorded, whose kind is told from the
    /// ids.
    pub channel_kind: Option<String>,
}

/// Input for [`TenantStore::create_proposal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProposal {
    pub kind: ProposalKind,
    /// The schedule a non-`create` proposal is about; `None` for `create`.
    pub target: Option<ScheduleId>,
    pub payload: ProposalPayload,
    /// Discord user id of the person the agent acted for.
    pub requested_by: String,
    /// Id of the agent run that made the proposal.
    pub requested_via_run: String,
    pub origin: ProposalOrigin,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleProposal {
    pub id: ProposalId,
    pub tenant_id: TenantId,
    pub agent_key: AgentKey,
    pub kind: ProposalKind,
    pub target: Option<ScheduleId>,
    pub payload: ProposalPayload,
    pub requested_by: String,
    pub requested_via_run: String,
    pub origin: ProposalOrigin,
    /// The proposal card's message id, once the card was posted.
    pub card_message_id: Option<String>,
    pub status: ProposalStatus,
    /// Who approved or rejected it (a Discord user id); `None` while
    /// pending and for expired proposals.
    pub decided_by: Option<String>,
    /// When it was approved, rejected, failed or expired.
    pub decided_at: Option<DateTime<Utc>>,
    /// Set when `status` is [`ProposalStatus::Failed`].
    pub failure: Option<ProposalFailure>,
    /// The schedule an approved `create` proposal created.
    pub result_schedule: Option<ScheduleId>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ProposalRow {
    id: ProposalId,
    agent_key: String,
    kind: String,
    target_schedule_id: Option<ScheduleId>,
    payload: String,
    requested_by: String,
    requested_via_run: String,
    origin_guild_id: Option<String>,
    origin_channel_id: Option<String>,
    origin_thread_id: Option<String>,
    origin_channel_kind: Option<String>,
    card_message_id: Option<String>,
    status: String,
    decided_by: Option<String>,
    decided_at: Option<DateTime<Utc>>,
    failure_reason: Option<String>,
    result_schedule_id: Option<ScheduleId>,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

const PROPOSAL_COLUMNS: &str = "id, agent_key, kind, target_schedule_id, payload, requested_by, \
     requested_via_run, origin_guild_id, origin_channel_id, origin_thread_id, origin_channel_kind, card_message_id, \
     status, decided_by, decided_at, failure_reason, result_schedule_id, created_at, expires_at";

impl ProposalRow {
    fn into_proposal(self, tenant_id: TenantId) -> Result<ScheduleProposal> {
        Ok(ScheduleProposal {
            id: self.id,
            tenant_id,
            agent_key: parse_agent_key(&self.agent_key)?,
            kind: ProposalKind::parse(&self.kind)?,
            target: self.target_schedule_id,
            payload: serde_json::from_str(&self.payload)
                .map_err(|e| StoreError::Corrupt(format!("invalid proposal payload: {e}")))?,
            requested_by: self.requested_by,
            requested_via_run: self.requested_via_run,
            origin: ProposalOrigin {
                guild_id: self.origin_guild_id,
                channel_id: self.origin_channel_id,
                thread_id: self.origin_thread_id,
                channel_kind: self.origin_channel_kind,
            },
            card_message_id: self.card_message_id,
            status: ProposalStatus::parse(&self.status)?,
            decided_by: self.decided_by,
            decided_at: self.decided_at,
            failure: self
                .failure_reason
                .as_deref()
                .map(ProposalFailure::parse)
                .transpose()?,
            result_schedule: self.result_schedule_id,
            created_at: self.created_at,
            expires_at: self.expires_at,
        })
    }
}

/// How an approved proposal changes the schedules (computed by the
/// scheduler from the proposal: e.g. the next fire time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalApply {
    Create(NewSchedule),
    Update(ScheduleUpdate),
    Delete,
    Resume { next_run_at: DateTime<Utc> },
}

/// Outcome of deciding a proposal ([`TenantStore::apply_proposal`],
/// [`TenantStore::reject_proposal`], [`TenantStore::fail_proposal`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// This call decided the proposal; its status is the new final status
    /// (approved, rejected or failed).
    Decided(ScheduleProposal),
    /// The proposal was still pending but past its expiry; this call marked
    /// it expired instead.
    Expired(ScheduleProposal),
    /// The proposal had already been decided (or expired) before.
    AlreadyDecided(ScheduleProposal),
}

impl Decision {
    pub fn proposal(&self) -> &ScheduleProposal {
        match self {
            Self::Decided(p) | Self::Expired(p) | Self::AlreadyDecided(p) => p,
        }
    }
}

fn payload_json(payload: &ProposalPayload) -> Result<String> {
    serde_json::to_string(payload).map_err(|e| StoreError::InvalidArgument(e.to_string()))
}

impl TenantStore {
    /// Records a pending proposal for `agent`, after checking in the same
    /// transaction that a `create` proposal fits within `checks`
    /// (pending `create` proposals count towards the limit) and that the
    /// target of any other kind exists (and, if `checks` names a channel,
    /// that it is bound to `agent`). [`StoreError::NotFound`] if the tenant
    /// has no such agent.
    pub async fn create_proposal(
        &self,
        agent: AgentKey,
        new: NewProposal,
        checks: &ScheduleChecks,
    ) -> Result<Result<ScheduleProposal, CheckFailure>> {
        if (new.kind == ProposalKind::Create) != new.target.is_none() {
            return Err(StoreError::InvalidArgument(
                "a create proposal has no target; every other kind needs one".into(),
            ));
        }
        let mut tx = crate::begin_write(&self.pool).await?;
        let akey = agent.to_string();
        if let Err(f) =
            check_target_and_binding(&mut tx, &self.tid, &akey, new.target, checks).await?
        {
            return Ok(Err(f));
        }
        if new.kind == ProposalKind::Create
            && let Err(f) =
                check_slots(&mut tx, &self.tid, &akey, checks, None, new.created_at).await?
        {
            return Ok(Err(f));
        }
        let id = ProposalId(Uuid::new_v4());
        sqlx::query(
            "INSERT INTO schedule_proposals (id, tenant_id, agent_key, kind, target_schedule_id,
                payload, requested_by, requested_via_run, origin_guild_id, origin_channel_id,
                origin_thread_id, origin_channel_kind, status, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?)",
        )
        .bind(id)
        .bind(&self.tid)
        .bind(&akey)
        .bind(new.kind.as_str())
        .bind(new.target)
        .bind(payload_json(&new.payload)?)
        .bind(&new.requested_by)
        .bind(&new.requested_via_run)
        .bind(&new.origin.guild_id)
        .bind(&new.origin.channel_id)
        .bind(&new.origin.thread_id)
        .bind(&new.origin.channel_kind)
        .bind(ts(new.created_at))
        .bind(ts(new.expires_at))
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            if crate::is_foreign_key_violation(&e) {
                StoreError::NotFound(format!("agent {agent}"))
            } else {
                e.into()
            }
        })?;
        let proposal = load(&mut tx, &self.tid, self.tenant_id(), id)
            .await?
            .ok_or_else(|| StoreError::Corrupt("inserted proposal vanished".into()))?;
        tx.commit().await?;
        Ok(Ok(proposal))
    }

    /// One of this tenant's proposals (of any agent). Proposals of other
    /// tenants are reported as missing.
    pub async fn proposal(&self, id: ProposalId) -> Result<Option<ScheduleProposal>> {
        let mut conn = self.pool.acquire().await?;
        load(&mut conn, &self.tid, self.tenant_id(), id).await
    }

    /// Pending proposals, oldest first: of `agent`, or of every agent of
    /// the tenant. Includes pending proposals past their expiry that the
    /// scheduler has not swept yet.
    pub async fn pending_proposals(
        &self,
        agent: Option<AgentKey>,
    ) -> Result<Vec<ScheduleProposal>> {
        let sql = format!(
            "SELECT {PROPOSAL_COLUMNS} FROM schedule_proposals
             WHERE tenant_id = ? AND (? IS NULL OR agent_key = ?) AND status = 'pending'
             ORDER BY created_at, rowid"
        );
        let agent = agent.map(|a| a.to_string());
        sqlx::query_as::<_, ProposalRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(&agent)
            .bind(&agent)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| r.into_proposal(self.tenant_id()))
            .collect()
    }

    /// Number of pending proposals of the whole tenant (console overview).
    pub async fn count_pending_proposals(&self) -> Result<u64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM schedule_proposals WHERE tenant_id = ? AND status = 'pending'",
        )
        .bind(&self.tid)
        .fetch_one(&self.pool)
        .await?;
        Ok(n.max(0).unsigned_abs())
    }

    /// Decided (approved, rejected, failed or expired) proposals created at
    /// or after `since`, newest first: of `agent`, or of every agent of the
    /// tenant.
    pub async fn proposal_history(
        &self,
        agent: Option<AgentKey>,
        since: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<ScheduleProposal>> {
        let sql = format!(
            "SELECT {PROPOSAL_COLUMNS} FROM schedule_proposals
             WHERE tenant_id = ? AND (? IS NULL OR agent_key = ?) AND status <> 'pending'
                AND created_at >= ?
             ORDER BY created_at DESC, rowid DESC LIMIT ?"
        );
        let agent = agent.map(|a| a.to_string());
        sqlx::query_as::<_, ProposalRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(&agent)
            .bind(&agent)
            .bind(ts(since))
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| r.into_proposal(self.tenant_id()))
            .collect()
    }

    /// Remembers the message id of the proposal's card. Returns false if
    /// the tenant has no such proposal.
    pub async fn set_proposal_card(&self, id: ProposalId, message_id: &str) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE schedule_proposals SET card_message_id = ? WHERE tenant_id = ? AND id = ?",
        )
        .bind(message_id)
        .bind(&self.tid)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Approves a pending proposal and applies `apply` in one transaction:
    /// the proposal must still be pending and not expired, the target
    /// schedule must still exist, `checks` must pass (for `create` the
    /// limit counts the agent's schedules and the other pending `create`
    /// proposals); then the change is applied and the proposal marked
    /// approved by `decided_by`. A failed check marks the proposal failed
    /// instead (with the reason) and changes no schedule. `Ok(None)` if the
    /// tenant has no such proposal.
    pub async fn apply_proposal(
        &self,
        id: ProposalId,
        apply: ProposalApply,
        checks: &ScheduleChecks,
        decided_by: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<Decision>> {
        let now = ts(now);
        let mut tx = crate::begin_write(&self.pool).await?;
        let Some(proposal) = load(&mut tx, &self.tid, self.tenant_id(), id).await? else {
            return Ok(None);
        };
        if let Some(done) =
            settle_if_not_open(&mut tx, &self.tid, self.tenant_id(), proposal, now).await?
        {
            tx.commit().await?;
            return Ok(Some(done));
        }
        let proposal = load(&mut tx, &self.tid, self.tenant_id(), id)
            .await?
            .ok_or_else(|| StoreError::Corrupt("proposal vanished".into()))?;
        let akey = proposal.agent_key.to_string();

        let kind_matches = matches!(
            (&apply, proposal.kind),
            (ProposalApply::Create(_), ProposalKind::Create)
                | (ProposalApply::Update(_), ProposalKind::Update)
                | (ProposalApply::Delete, ProposalKind::Delete)
                | (ProposalApply::Resume { .. }, ProposalKind::Resume)
        );
        if !kind_matches {
            return Err(StoreError::InvalidArgument(format!(
                "cannot apply a {} proposal as {apply:?}",
                proposal.kind.as_str()
            )));
        }

        let mut check =
            check_target_and_binding(&mut tx, &self.tid, &akey, proposal.target, checks).await?;
        if check.is_ok() && proposal.kind == ProposalKind::Create {
            check = check_slots(&mut tx, &self.tid, &akey, checks, Some(id), now).await?;
        }
        if let Err(failure) = check {
            mark_failed(&mut tx, &self.tid, id, decided_by, failure.into(), now).await?;
            let p = load(&mut tx, &self.tid, self.tenant_id(), id).await?;
            tx.commit().await?;
            return Ok(p.map(Decision::Decided));
        }

        let changed_by = crate::schedules::ChangedBy {
            user_id: proposal.requested_by.clone(),
            via_run: Some(proposal.requested_via_run.clone()),
        };
        let mut result_schedule = None;
        let applied = match (apply, proposal.target) {
            (ProposalApply::Create(new), _) => {
                let s = insert_schedule(
                    &mut tx,
                    &self.tid,
                    self.tenant_id(),
                    proposal.agent_key,
                    new,
                )
                .await?;
                result_schedule = Some(s.id);
                true
            }
            (ProposalApply::Update(update), Some(target)) => {
                update_schedule_row(&mut tx, &self.tid, &akey, target, &update, &changed_by, now)
                    .await?
            }
            (ProposalApply::Delete, Some(target)) => {
                sqlx::query(
                    "DELETE FROM schedules WHERE tenant_id = ? AND agent_key = ? AND id = ?",
                )
                .bind(&self.tid)
                .bind(&akey)
                .bind(target)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    > 0
            }
            (ProposalApply::Resume { next_run_at }, Some(target)) => {
                sqlx::query(
                    "UPDATE schedules SET paused = 0, next_run_at = ?, changed_by = ?,
                    changed_via_run = ?, changed_at = ?
                 WHERE tenant_id = ? AND agent_key = ? AND id = ?",
                )
                .bind(ts(next_run_at))
                .bind(&changed_by.user_id)
                .bind(&changed_by.via_run)
                .bind(now)
                .bind(&self.tid)
                .bind(&akey)
                .bind(target)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    > 0
            }
            (_, None) => false,
        };
        if !applied {
            // Unreachable after the target check inside this transaction,
            // but never report a change that did not happen.
            mark_failed(
                &mut tx,
                &self.tid,
                id,
                decided_by,
                ProposalFailure::TargetMissing,
                now,
            )
            .await?;
        } else {
            sqlx::query(
                "UPDATE schedule_proposals SET status = 'approved', decided_by = ?, decided_at = ?,
                    result_schedule_id = ?
                 WHERE tenant_id = ? AND id = ?",
            )
            .bind(decided_by)
            .bind(now)
            .bind(result_schedule)
            .bind(&self.tid)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        let p = load(&mut tx, &self.tid, self.tenant_id(), id).await?;
        tx.commit().await?;
        Ok(p.map(Decision::Decided))
    }

    /// Rejects a pending proposal. `Ok(None)` if the tenant has no such
    /// proposal.
    pub async fn reject_proposal(
        &self,
        id: ProposalId,
        decided_by: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<Decision>> {
        self.close_proposal(id, decided_by, None, now).await
    }

    /// Marks a pending proposal as approved-but-failed with `failure`
    /// (e.g. the proposed schedule no longer passes validation). `Ok(None)`
    /// if the tenant has no such proposal.
    pub async fn fail_proposal(
        &self,
        id: ProposalId,
        decided_by: &str,
        failure: ProposalFailure,
        now: DateTime<Utc>,
    ) -> Result<Option<Decision>> {
        self.close_proposal(id, decided_by, Some(failure), now)
            .await
    }

    async fn close_proposal(
        &self,
        id: ProposalId,
        decided_by: &str,
        failure: Option<ProposalFailure>,
        now: DateTime<Utc>,
    ) -> Result<Option<Decision>> {
        let now = ts(now);
        let mut tx = crate::begin_write(&self.pool).await?;
        let Some(proposal) = load(&mut tx, &self.tid, self.tenant_id(), id).await? else {
            return Ok(None);
        };
        if let Some(done) =
            settle_if_not_open(&mut tx, &self.tid, self.tenant_id(), proposal, now).await?
        {
            tx.commit().await?;
            return Ok(Some(done));
        }
        match failure {
            Some(f) => mark_failed(&mut tx, &self.tid, id, decided_by, f, now).await?,
            None => {
                sqlx::query(
                    "UPDATE schedule_proposals SET status = 'rejected', decided_by = ?, decided_at = ?
                     WHERE tenant_id = ? AND id = ?",
                )
                .bind(decided_by)
                .bind(now)
                .bind(&self.tid)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
        }
        let p = load(&mut tx, &self.tid, self.tenant_id(), id).await?;
        tx.commit().await?;
        Ok(p.map(Decision::Decided))
    }

    /// Marks `agent`'s pending proposals whose expiry is at or before `now`
    /// as expired and returns them.
    pub async fn expire_proposals(
        &self,
        agent: AgentKey,
        now: DateTime<Utc>,
    ) -> Result<Vec<ScheduleProposal>> {
        let now = ts(now);
        let mut tx = crate::begin_write(&self.pool).await?;
        let ids: Vec<ProposalId> = sqlx::query_scalar(
            "UPDATE schedule_proposals SET status = 'expired', decided_at = ?
             WHERE tenant_id = ? AND agent_key = ? AND status = 'pending' AND expires_at <= ?
             RETURNING id",
        )
        .bind(now)
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        let mut expired = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(p) = load(&mut tx, &self.tid, self.tenant_id(), id).await? {
                expired.push(p);
            }
        }
        tx.commit().await?;
        expired.sort_by_key(|p| p.created_at);
        Ok(expired)
    }
}

async fn load(
    conn: &mut SqliteConnection,
    tid: &str,
    tenant_id: TenantId,
    id: ProposalId,
) -> Result<Option<ScheduleProposal>> {
    let sql =
        format!("SELECT {PROPOSAL_COLUMNS} FROM schedule_proposals WHERE tenant_id = ? AND id = ?");
    sqlx::query_as::<_, ProposalRow>(sqlx::AssertSqlSafe(sql))
        .bind(tid)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.into_proposal(tenant_id))
        .transpose()
}

/// For a proposal that can no longer be decided: already final
/// ([`Decision::AlreadyDecided`]) or pending past its expiry (marked
/// expired now: [`Decision::Expired`]). `None` if it is open.
async fn settle_if_not_open(
    conn: &mut SqliteConnection,
    tid: &str,
    tenant_id: TenantId,
    proposal: ScheduleProposal,
    now: DateTime<Utc>,
) -> Result<Option<Decision>> {
    if proposal.status.is_final() {
        return Ok(Some(Decision::AlreadyDecided(proposal)));
    }
    if proposal.expires_at > now {
        return Ok(None);
    }
    sqlx::query(
        "UPDATE schedule_proposals SET status = 'expired', decided_at = ?
         WHERE tenant_id = ? AND id = ? AND status = 'pending'",
    )
    .bind(now)
    .bind(tid)
    .bind(proposal.id)
    .execute(&mut *conn)
    .await?;
    let p = load(conn, tid, tenant_id, proposal.id)
        .await?
        .ok_or_else(|| StoreError::Corrupt("proposal vanished".into()))?;
    Ok(Some(Decision::Expired(p)))
}

async fn mark_failed(
    conn: &mut SqliteConnection,
    tid: &str,
    id: ProposalId,
    decided_by: &str,
    failure: ProposalFailure,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "UPDATE schedule_proposals SET status = 'failed', decided_by = ?, decided_at = ?,
            failure_reason = ?
         WHERE tenant_id = ? AND id = ?",
    )
    .bind(decided_by)
    .bind(now)
    .bind(failure.as_str())
    .bind(tid)
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
