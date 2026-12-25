//! Agent-scoped schedule management: the one path behind `/schedule`, the
//! console and the agents' schedule tools (agent-schedules design D1).
//!
//! Every entry point names the [`Actor`] doing the change. Members (console
//! and `/schedule`) change schedules directly; an agent may list and pause
//! its own schedules, and every other change it wants goes through a
//! proposal ([`ScheduleService::propose`], see `proposals.rs`).

use std::collections::HashMap;
use std::sync::Arc;

use agents_core::{AgentId, AgentKey, AgentSpec, TenantId};
use agents_store::{
    ChangedBy, NewSchedule, Schedule, ScheduleChecks, ScheduleDraft, ScheduleId, ScheduleRun,
    ScheduleUpdate, TenantStore,
};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use crate::scheduler::{Inner, Trigger};
use crate::{CronSchedule, MAX_SCHEDULES_PER_AGENT, ScheduleDelivery, ScheduleError};

/// Who changes a schedule.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Actor {
    /// A workspace member (console or `/schedule`), by Discord user id.
    /// Members are admins; checking that is the caller's job.
    Member(String),
    /// An agent run acting for `requester` (the Discord user id of the
    /// person whose message started the run). Filled in by the platform
    /// from the run's context, never by the model.
    Agent { run_id: String, requester: String },
}

impl Actor {
    /// The person the change is for: the member, or the agent's requester.
    /// The only allowed recipient of a direct-message schedule.
    pub fn user_id(&self) -> &str {
        match self {
            Self::Member(user) => user,
            Self::Agent { requester, .. } => requester,
        }
    }

    pub fn is_agent(&self) -> bool {
        matches!(self, Self::Agent { .. })
    }

    pub(crate) fn changed_by(&self) -> ChangedBy {
        match self {
            Self::Member(user) => ChangedBy {
                user_id: user.clone(),
                via_run: None,
            },
            Self::Agent { run_id, requester } => ChangedBy {
                user_id: requester.clone(),
                via_run: Some(run_id.clone()),
            },
        }
    }

    fn member_only(&self) -> Result<(), ScheduleError> {
        if self.is_agent() {
            Err(ScheduleError::AgentNotAllowed)
        } else {
            Ok(())
        }
    }
}

/// Input of [`ScheduleService::add`] (the `/schedule add` command).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewScheduleRequest {
    /// Channel results are delivered to (by default, where the command was
    /// issued). A stored destination: see [`ScheduleDelivery::from_stored`].
    pub channel_kind: String,
    pub channel_key: String,
    /// Five-field cron expression, e.g. `0 9 * * 1-5`.
    pub cron: String,
    /// IANA time zone the cron expression is evaluated in, e.g. `Asia/Taipei`.
    pub timezone: String,
    pub prompt: String,
    /// Who created the schedule (a Discord user id).
    pub created_by: String,
}

/// A new schedule, as entered in the console or proposed by an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleDraftInput {
    pub cron: String,
    pub timezone: String,
    pub prompt: String,
    pub delivery: ScheduleDelivery,
}

/// Changes to an existing schedule; `None` keeps the current value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleChanges {
    pub cron: Option<String>,
    pub timezone: Option<String>,
    pub prompt: Option<String>,
    pub delivery: Option<ScheduleDelivery>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedSchedule {
    pub id: ScheduleId,
    /// In the schedule's time zone.
    pub next_run_at: DateTime<Tz>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleStatus {
    Active,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleInfo {
    pub id: ScheduleId,
    pub cron: String,
    pub timezone: String,
    pub status: ScheduleStatus,
    /// In the schedule's time zone (UTC if the stored zone is unknown).
    pub next_run_at: DateTime<Tz>,
    pub prompt: String,
    /// Stored destination; see [`ScheduleInfo::delivery`].
    pub channel_kind: String,
    pub channel_key: String,
    pub delivery: ScheduleDelivery,
    /// Discord user id of whoever created it (for an approved proposal: the
    /// person who asked the agent).
    pub created_by: String,
    /// The most recent run, with its delivery outcome ([`ScheduleRun::delivery`]);
    /// filled by [`ScheduleService::list`] and [`ScheduleService::get`].
    pub last_run: Option<ScheduleRun>,
}

impl From<Schedule> for ScheduleInfo {
    fn from(s: Schedule) -> Self {
        let tz = s.timezone.parse::<Tz>().unwrap_or(Tz::UTC);
        Self {
            id: s.id,
            status: if s.paused {
                ScheduleStatus::Paused
            } else {
                ScheduleStatus::Active
            },
            next_run_at: s.next_run_at.with_timezone(&tz),
            delivery: ScheduleDelivery::from_stored(&s.channel_kind, &s.channel_key),
            cron: s.cron,
            timezone: s.timezone,
            prompt: s.prompt,
            channel_kind: s.channel_kind,
            channel_key: s.channel_key,
            created_by: s.created_by,
            last_run: None,
        }
    }
}

/// A schedule that passed validation: normalized settings, its first fire
/// time and the checks the store runs with the write.
pub(crate) struct Validated {
    pub(crate) settings: ScheduleDraft,
    pub(crate) first: DateTime<Tz>,
    pub(crate) checks: ScheduleChecks,
}

/// Manages the schedules of one tenant's agents, one agent at a time.
/// Agents are named by their tenant-local id; an agent of another tenant is
/// an unknown agent, and a schedule id belonging to another agent is
/// indistinguishable from an unknown id ([`ScheduleError::NotFound`]).
/// Cheap to clone.
///
/// # Admin checks
///
/// The service does not know who is an admin. Callers enforce it before
/// calling: `/schedule` and the Discord proposal buttons check the
/// tenant's admin roles; console members are admins by definition. Agent
/// runs only ever pass an [`Actor::Agent`], which the service limits to
/// listing, pausing and proposing.
#[derive(Clone)]
pub struct ScheduleService {
    pub(crate) inner: Arc<Inner>,
    pub(crate) tenant: TenantId,
}

impl ScheduleService {
    pub(crate) fn new(inner: Arc<Inner>, tenant: TenantId) -> Self {
        Self { inner, tenant }
    }

    /// The tenant this service is bound to.
    pub fn tenant(&self) -> TenantId {
        self.tenant
    }

    /// Time zone of a new schedule given none (workspace-timezone D5): the
    /// workspace's, `"UTC"` when it has none. A store error falls back to
    /// UTC (logged) rather than failing the request.
    pub async fn default_timezone(&self) -> String {
        match self.inner.store.operator().tenant(self.tenant).await {
            Ok(Some(t)) => t.time_zone_name().to_owned(),
            Ok(None) => "UTC".to_owned(),
            Err(e) => {
                tracing::warn!(tenant = %self.tenant, error = %e, "cannot read the workspace time zone; using UTC");
                "UTC".to_owned()
            }
        }
    }

    /// Maximum number of schedules plus pending `create` proposals per agent.
    pub fn max_schedules_per_agent(&self) -> u32 {
        MAX_SCHEDULES_PER_AGENT
    }

    /// Parses a user-supplied schedule id; malformed ids are "not found".
    pub fn parse_id(id: &str) -> Result<ScheduleId, ScheduleError> {
        id.trim()
            .parse()
            .map(ScheduleId)
            .map_err(|_| ScheduleError::NotFound)
    }

    /// Validates and stores a new schedule for `agent` (`/schedule add`):
    /// a member's direct creation.
    pub async fn add(
        &self,
        agent: &AgentId,
        req: NewScheduleRequest,
    ) -> Result<CreatedSchedule, ScheduleError> {
        let input = ScheduleDraftInput {
            cron: req.cron,
            timezone: req.timezone,
            prompt: req.prompt,
            delivery: ScheduleDelivery::from_stored(&req.channel_kind, &req.channel_key),
        };
        self.create(agent, &Actor::Member(req.created_by), input)
            .await
    }

    /// Creates a schedule directly (members only; agents propose). Checks
    /// the cron expression, time zone, minimum interval, destination (a
    /// channel bound to `agent`, or a direct message to the member) and the
    /// per-agent limit.
    pub async fn create(
        &self,
        agent: &AgentId,
        actor: &Actor,
        input: ScheduleDraftInput,
    ) -> Result<CreatedSchedule, ScheduleError> {
        let spec = self.agent(agent)?;
        actor.member_only()?;
        let v = self.validate(&input, Some(actor.user_id()), true)?;
        let schedule = self
            .store(&spec)
            .create_schedule_checked(
                spec.key,
                NewSchedule {
                    cron: v.settings.cron,
                    timezone: v.settings.timezone,
                    prompt: v.settings.prompt,
                    channel_kind: v.settings.channel_kind,
                    channel_key: v.settings.channel_key,
                    next_run_at: v.first.with_timezone(&Utc),
                    created_by: actor.user_id().to_owned(),
                },
                &v.checks,
                self.inner.clock.now(),
            )
            .await?
            .map_err(ScheduleError::from_check)?;
        Ok(CreatedSchedule {
            id: schedule.id,
            next_run_at: v.first,
        })
    }

    /// Changes a schedule directly (members only; agents propose) and
    /// recomputes its next run time from now. A changed destination is
    /// checked like a new one.
    pub async fn update(
        &self,
        agent: &AgentId,
        actor: &Actor,
        id: ScheduleId,
        changes: ScheduleChanges,
    ) -> Result<ScheduleInfo, ScheduleError> {
        let spec = self.agent(agent)?;
        actor.member_only()?;
        let current = self.schedule(&spec, id).await?;
        let (input, delivery_changed) = merge(&current, changes);
        let recipient = delivery_changed.then(|| actor.user_id());
        let v = self.validate(&input, recipient, false)?;
        let updated = self
            .store(&spec)
            .update_schedule(
                spec.key,
                id,
                &ScheduleUpdate {
                    cron: v.settings.cron,
                    timezone: v.settings.timezone,
                    prompt: v.settings.prompt,
                    channel_kind: v.settings.channel_kind,
                    channel_key: v.settings.channel_key,
                    next_run_at: v.first.with_timezone(&Utc),
                },
                &v.checks,
                &actor.changed_by(),
            )
            .await?
            .map_err(ScheduleError::from_check)?;
        self.with_last_run(&spec, updated.into()).await
    }

    /// `agent`'s schedules, oldest first, each with its most recent run.
    pub async fn list(&self, agent: &AgentId) -> Result<Vec<ScheduleInfo>, ScheduleError> {
        let spec = self.agent(agent)?;
        let store = self.store(&spec);
        let mut last: HashMap<ScheduleId, ScheduleRun> = store
            .latest_runs(spec.key)
            .await?
            .into_iter()
            .map(|r| (r.schedule_id, r))
            .collect();
        Ok(store
            .list_schedules(spec.key)
            .await?
            .into_iter()
            .map(|s| {
                let mut info = ScheduleInfo::from(s);
                info.last_run = last.remove(&info.id);
                info
            })
            .collect())
    }

    /// One of `agent`'s schedules, with its most recent run.
    pub async fn get(
        &self,
        agent: &AgentId,
        id: ScheduleId,
    ) -> Result<ScheduleInfo, ScheduleError> {
        let spec = self.agent(agent)?;
        let schedule = self.schedule(&spec, id).await?;
        self.with_last_run(&spec, schedule.into()).await
    }

    /// The most recent runs of one of `agent`'s schedules, newest first.
    pub async fn runs(
        &self,
        agent: &AgentId,
        id: ScheduleId,
        limit: u32,
    ) -> Result<Vec<ScheduleRun>, ScheduleError> {
        let spec = self.agent(agent)?;
        self.schedule(&spec, id).await?;
        Ok(self.store(&spec).list_runs(spec.key, id, limit).await?)
    }

    /// Stops the schedule from firing until it is resumed. Idempotent.
    /// Unattributed; prefer [`ScheduleService::pause_by`].
    pub async fn pause(&self, agent: &AgentId, id: ScheduleId) -> Result<(), ScheduleError> {
        let spec = self.agent(agent)?;
        if self
            .store(&spec)
            .set_schedule_paused(spec.key, id, true)
            .await?
        {
            Ok(())
        } else {
            Err(ScheduleError::NotFound)
        }
    }

    /// Stops the schedule from firing until it is resumed, recording
    /// `actor`. Idempotent. Allowed for agents (on their own schedules).
    pub async fn pause_by(
        &self,
        agent: &AgentId,
        actor: &Actor,
        id: ScheduleId,
    ) -> Result<(), ScheduleError> {
        let spec = self.agent(agent)?;
        if self
            .store(&spec)
            .set_schedule_paused_by(spec.key, id, true, &actor.changed_by())
            .await?
        {
            Ok(())
        } else {
            Err(ScheduleError::NotFound)
        }
    }

    /// Re-enables the schedule; runs missed while paused are not executed.
    /// Returns the new next run time, computed from now. Unattributed;
    /// prefer [`ScheduleService::resume_by`].
    pub async fn resume(
        &self,
        agent: &AgentId,
        id: ScheduleId,
    ) -> Result<DateTime<Tz>, ScheduleError> {
        let spec = self.agent(agent)?;
        let schedule = self.schedule(&spec, id).await?;
        let next = self.next_fire(&schedule)?;
        let store = self.store(&spec);
        if store
            .set_schedule_next_run(spec.key, id, next.with_timezone(&Utc))
            .await?
            && store.set_schedule_paused(spec.key, id, false).await?
        {
            Ok(next)
        } else {
            Err(ScheduleError::NotFound)
        }
    }

    /// Like [`ScheduleService::resume`], recording `actor` (members only;
    /// agents propose).
    pub async fn resume_by(
        &self,
        agent: &AgentId,
        actor: &Actor,
        id: ScheduleId,
    ) -> Result<DateTime<Tz>, ScheduleError> {
        let spec = self.agent(agent)?;
        actor.member_only()?;
        let schedule = self.schedule(&spec, id).await?;
        let next = self.next_fire(&schedule)?;
        if self
            .store(&spec)
            .resume_schedule(spec.key, id, next.with_timezone(&Utc), &actor.changed_by())
            .await?
        {
            Ok(next)
        } else {
            Err(ScheduleError::NotFound)
        }
    }

    /// Deletes the schedule and its run history. Unattributed; prefer
    /// [`ScheduleService::delete_by`].
    pub async fn delete(&self, agent: &AgentId, id: ScheduleId) -> Result<(), ScheduleError> {
        let spec = self.agent(agent)?;
        if self.store(&spec).delete_schedule(spec.key, id).await? {
            Ok(())
        } else {
            Err(ScheduleError::NotFound)
        }
    }

    /// Deletes the schedule (members only; agents propose).
    pub async fn delete_by(
        &self,
        agent: &AgentId,
        actor: &Actor,
        id: ScheduleId,
    ) -> Result<(), ScheduleError> {
        actor.member_only()?;
        self.delete(agent, id).await
    }

    /// Starts one run right away (also for paused schedules). The schedule's
    /// `next_run_at` is not changed. The run executes in the background and
    /// delivers its result like a scheduled run.
    pub async fn run_now(&self, agent: &AgentId, id: ScheduleId) -> Result<(), ScheduleError> {
        let spec = self.agent(agent)?;
        if spec.disabled {
            return Err(ScheduleError::AgentDisabled(agent.clone()));
        }
        if let crate::GateDecision::Skip(reason) =
            self.inner.gate.check(spec.tenant_id, spec.key).await
        {
            return Err(ScheduleError::Blocked(reason));
        }
        let schedule = self.schedule(&spec, id).await?;
        if self.store(&spec).has_unfinished_run(spec.key, id).await? {
            return Err(ScheduleError::AlreadyRunning);
        }
        match self.inner.start(&spec, schedule, Trigger::Manual).await? {
            Some(_) => Ok(()),
            None => Err(ScheduleError::NotFound),
        }
    }

    /// [`ScheduleService::run_now`] for members only: agents can never
    /// trigger a schedule.
    pub async fn run_now_by(
        &self,
        agent: &AgentId,
        actor: &Actor,
        id: ScheduleId,
    ) -> Result<(), ScheduleError> {
        actor.member_only()?;
        self.run_now(agent, id).await
    }

    /// The validation shared by direct creation, direct changes and
    /// proposals. `recipient`: the only user a direct message may go to
    /// (`None`: the destination is unchanged and not re-checked).
    /// `limit`: whether the new schedule counts against the per-agent limit.
    pub(crate) fn validate(
        &self,
        input: &ScheduleDraftInput,
        recipient: Option<&str>,
        limit: bool,
    ) -> Result<Validated, ScheduleError> {
        let cron = CronSchedule::parse(&input.cron, &input.timezone)?;
        let prompt = input.prompt.trim();
        if prompt.is_empty() {
            return Err(ScheduleError::EmptyPrompt);
        }
        let adapter = input.delivery.adapter_kind();
        if !self.inner.channels.supports(adapter) {
            return Err(ScheduleError::UnsupportedChannel(
                input.delivery.stored_kind(),
            ));
        }
        if let (ScheduleDelivery::DirectMessage { user_id, .. }, Some(allowed)) =
            (&input.delivery, recipient)
            && user_id.trim() != allowed
        {
            return Err(ScheduleError::RecipientNotAllowed);
        }
        if input.delivery.stored_key().trim().is_empty() {
            return Err(match input.delivery {
                ScheduleDelivery::Channel { .. } => ScheduleError::ChannelNotBound,
                ScheduleDelivery::DirectMessage { .. } => ScheduleError::RecipientNotAllowed,
            });
        }

        let now = self.inner.clock.now();
        let never = || ScheduleError::NeverFires(input.cron.clone());
        let first = cron.next_after(now).ok_or_else(never)?;
        let second = cron
            .next_after(first.with_timezone(&Utc))
            .ok_or_else(never)?;
        let gap = (second - first).num_seconds().max(0).unsigned_abs();
        let min = self.inner.settings.min_interval.as_secs();
        if gap < min {
            return Err(ScheduleError::IntervalTooShort {
                min_secs: min,
                actual_secs: gap,
            });
        }

        let bound_channel = match &input.delivery {
            ScheduleDelivery::Channel {
                channel_kind,
                channel_id,
            } => Some((channel_kind.clone(), channel_id.trim().to_owned())),
            ScheduleDelivery::DirectMessage { .. } => None,
        };
        Ok(Validated {
            settings: ScheduleDraft {
                cron: input.cron.trim().to_owned(),
                timezone: cron.timezone().name().to_owned(),
                prompt: prompt.to_owned(),
                channel_kind: input.delivery.stored_kind(),
                channel_key: input.delivery.stored_key().trim().to_owned(),
            },
            first,
            checks: ScheduleChecks {
                max_schedules: limit.then_some(MAX_SCHEDULES_PER_AGENT),
                bound_channel,
            },
        })
    }

    /// First fire time after now of a stored schedule.
    pub(crate) fn next_fire(&self, schedule: &Schedule) -> Result<DateTime<Tz>, ScheduleError> {
        let cron = CronSchedule::parse(&schedule.cron, &schedule.timezone)?;
        cron.next_after(self.inner.clock.now())
            .ok_or_else(|| ScheduleError::NeverFires(schedule.cron.clone()))
    }

    async fn with_last_run(
        &self,
        spec: &AgentSpec,
        mut info: ScheduleInfo,
    ) -> Result<ScheduleInfo, ScheduleError> {
        info.last_run = self
            .store(spec)
            .list_runs(spec.key, info.id, 1)
            .await?
            .into_iter()
            .next();
        Ok(info)
    }

    pub(crate) fn store(&self, spec: &AgentSpec) -> TenantStore {
        self.inner.store.tenant(spec.tenant_id)
    }

    pub(crate) fn agent(&self, id: &AgentId) -> Result<AgentSpec, ScheduleError> {
        self.inner
            .agent(self.tenant, id)
            .ok_or_else(|| ScheduleError::UnknownAgent(id.clone()))
    }

    pub(crate) fn agent_by_key(&self, key: AgentKey) -> Option<AgentSpec> {
        self.inner.agent_by_key(self.tenant, key)
    }

    pub(crate) async fn schedule(
        &self,
        spec: &AgentSpec,
        id: ScheduleId,
    ) -> Result<Schedule, ScheduleError> {
        self.store(spec)
            .schedule(spec.key, id)
            .await?
            .ok_or(ScheduleError::NotFound)
    }
}

/// `current` with `changes` applied, and whether the destination changed.
pub(crate) fn merge(current: &Schedule, changes: ScheduleChanges) -> (ScheduleDraftInput, bool) {
    let current_delivery =
        ScheduleDelivery::from_stored(&current.channel_kind, &current.channel_key);
    let delivery = changes.delivery.unwrap_or_else(|| current_delivery.clone());
    let changed = delivery != current_delivery;
    (
        ScheduleDraftInput {
            cron: changes.cron.unwrap_or_else(|| current.cron.clone()),
            timezone: changes.timezone.unwrap_or_else(|| current.timezone.clone()),
            prompt: changes.prompt.unwrap_or_else(|| current.prompt.clone()),
            delivery,
        },
        changed,
    )
}
