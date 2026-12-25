//! Finding due schedules and executing them.

use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};

use agents_core::channel::{
    ConversationRef, OutboundContext, OutboundMessage, OutboundPurpose, TenantChannels,
};
use agents_core::{AgentId, AgentKey, AgentSpec, TenantId};
use agents_store::{DeliveryStatus, RunStatus, Schedule, ScheduleRunId, Store, StoreError};
use chrono::{DateTime, Utc};
use tokio::sync::broadcast;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

use crate::proposals::{ProposalEvent, expire_due};
use crate::runner::ScheduledRunner;
use crate::service::ScheduleService;
use crate::{
    Clock, CronSchedule, DeliveryCheck, GateDecision, RunGate, ScheduleAgents, ScheduleDelivery,
    SchedulerSettings, SkipReason,
};

/// Capacity of the proposal event channel; a subscriber lagging further
/// behind misses events (and is told so by the receiver).
const PROPOSAL_EVENT_CAPACITY: usize = 256;

/// Everything the scheduler needs; shared with [`ScheduleService`].
pub struct SchedulerDeps {
    pub store: Store,
    /// Executes the prompts of scheduled runs.
    pub runner: Arc<dyn ScheduledRunner>,
    /// Each tenant's channel adapters results are delivered through.
    pub channels: Arc<dyn TenantChannels>,
    /// The agents of all tenants, including disabled ones.
    pub agents: Arc<dyn ScheduleAgents>,
    pub clock: Arc<dyn Clock>,
    pub settings: SchedulerSettings,
    /// Consulted before every run (tenant status, quota).
    pub gate: Arc<dyn RunGate>,
}

/// What [`Scheduler::tick`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TickReport {
    pub started: usize,
    pub skipped: usize,
    /// Pending proposals that reached their expiry.
    pub proposals_expired: usize,
}

/// What [`Scheduler::startup`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StartupReport {
    /// Runs left `running` by the previous process, now marked failed.
    pub interrupted_runs_closed: u64,
    /// Missed runs executed once because they were within the catch-up window.
    pub caught_up: usize,
}

/// Why a run was started; shown in the delivered message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    Due,
    CatchUp,
    Manual,
}

impl Trigger {
    fn label(self) -> &'static str {
        match self {
            Trigger::Due => "scheduled run",
            Trigger::CatchUp => "catch-up run after restart",
            Trigger::Manual => "manual run",
        }
    }
}

pub(crate) struct Inner {
    pub(crate) store: Store,
    runner: Arc<dyn ScheduledRunner>,
    pub(crate) channels: Arc<dyn TenantChannels>,
    agents: Arc<dyn ScheduleAgents>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) settings: SchedulerSettings,
    pub(crate) gate: Arc<dyn RunGate>,
    /// Set once by [`Scheduler::set_delivery_check`].
    delivery_check: OnceLock<Arc<dyn DeliveryCheck>>,
    in_flight: Mutex<JoinSet<()>>,
    events: broadcast::Sender<ProposalEvent>,
}

impl Inner {
    /// `tenant`'s agent `id`, as of now.
    pub(crate) fn agent(&self, tenant: TenantId, id: &AgentId) -> Option<AgentSpec> {
        self.agents.by_slug(tenant, id)
    }

    /// `tenant`'s agent with the internal key `key`, as of now.
    pub(crate) fn agent_by_key(&self, tenant: TenantId, key: AgentKey) -> Option<AgentSpec> {
        self.agents
            .all()
            .into_iter()
            .find(|a| a.tenant_id == tenant && a.key == key)
    }

    /// Broadcasts a proposal decision (no subscribers is fine).
    pub(crate) fn emit(&self, event: ProposalEvent) {
        let _ = self.events.send(event);
    }

    /// Records the start of a run and executes it in the background. Returns
    /// `None` if the schedule no longer exists.
    pub(crate) async fn start(
        self: &Arc<Self>,
        agent: &AgentSpec,
        schedule: Schedule,
        trigger: Trigger,
    ) -> Result<Option<ScheduleRunId>, StoreError> {
        let Some(record) = self
            .store
            .tenant(agent.tenant_id)
            .start_run(agent.key, schedule.id)
            .await?
        else {
            return Ok(None);
        };
        let this = self.clone();
        let agent = agent.clone();
        let mut in_flight = self.in_flight.lock().unwrap();
        // Reap finished runs so the set does not grow without bound.
        while in_flight.try_join_next().is_some() {}
        in_flight.spawn(async move { this.execute(agent, schedule, record, trigger).await });
        Ok(Some(record))
    }

    async fn execute(
        &self,
        agent: AgentSpec,
        schedule: Schedule,
        record: ScheduleRunId,
        trigger: Trigger,
    ) {
        let destination =
            ScheduleDelivery::from_stored(&schedule.channel_kind, &schedule.channel_key);
        if let Some(check) = self.delivery_check.get()
            && let Err(e) = check.check(agent.tenant_id, &destination).await
        {
            // The destination is gone (e.g. a released LINE group): the
            // prompt is not run; the failure is recorded like a failed
            // delivery and the schedule stays enabled.
            tracing::warn!(agent = %agent.id, schedule = %schedule.id, "scheduled run not executed, its destination cannot receive results: {e}");
            self.record(
                &agent,
                &schedule,
                record,
                RunStatus::Failed,
                &format!("delivery failed: {e}"),
                &DeliveryStatus::Failed { error: e },
            )
            .await;
            return;
        }
        let run = self.runner.run(&agent, &schedule).await;

        let header = format!(
            "Schedule `{}` (`{}`, {}) · {}",
            schedule.id,
            schedule.cron,
            schedule.timezone,
            trigger.label()
        );
        let (mut status, mut detail) = if run.succeeded {
            (RunStatus::Succeeded, String::new())
        } else {
            (RunStatus::Failed, run.detail.clone())
        };
        let text = format!("{header}\n\n{}", run.text);

        let delivery = match self
            .deliver(agent.tenant_id, &agent, &schedule, &destination, text)
            .await
        {
            Ok(conversation) => {
                // Replies to a direct message are never processed, so only a
                // channel thread continues the run's conversation.
                if !destination.is_direct_message() {
                    self.runner.delivered(&agent, &run, &conversation).await;
                }
                DeliveryStatus::Delivered
            }
            Err(e) => {
                // Never redirected to another destination (e.g. a channel
                // instead of a closed direct message).
                tracing::warn!(agent = %agent.id, schedule = %schedule.id, "delivering scheduled run result failed: {e}");
                status = RunStatus::Failed;
                if !detail.is_empty() {
                    detail.push_str("; ");
                }
                detail.push_str(&format!("delivery failed: {e}"));
                DeliveryStatus::Failed { error: e }
            }
        };

        self.record(&agent, &schedule, record, status, &detail, &delivery)
            .await;
    }

    /// Records a finished run and its delivery outcome.
    async fn record(
        &self,
        agent: &AgentSpec,
        schedule: &Schedule,
        record: ScheduleRunId,
        status: RunStatus,
        detail: &str,
        delivery: &DeliveryStatus,
    ) {
        let store = self.store.tenant(agent.tenant_id);
        if let Err(e) = store.finish_run(agent.key, record, status, detail).await {
            tracing::error!(agent = %agent.id, schedule = %schedule.id, "recording run result failed: {e}");
        }
        if let Err(e) = store.record_delivery(agent.key, record, delivery).await {
            tracing::error!(agent = %agent.id, schedule = %schedule.id, "recording delivery status failed: {e}");
        }
    }

    async fn deliver(
        &self,
        tenant: TenantId,
        agent: &AgentSpec,
        schedule: &Schedule,
        destination: &ScheduleDelivery,
        text: String,
    ) -> Result<ConversationRef, String> {
        let adapter = destination.adapter_kind();
        let channel = self
            .channels
            .channel(tenant, adapter)
            .ok_or_else(|| format!("no `{adapter}` channel available"))?;
        // Adapters that bill deliveries (LINE push) record them as
        // scheduled results of this agent; the others ignore the context.
        channel
            .send_with(
                destination.target(thread_title(schedule)),
                OutboundMessage { text },
                OutboundContext {
                    purpose: OutboundPurpose::Schedule,
                    agent: Some(agent.key),
                },
            )
            .await
            .map_err(|e| e.to_string())
    }

    async fn tick(self: &Arc<Self>) -> Result<TickReport, StoreError> {
        let mut report = TickReport::default();
        let agents = self.agents.all();
        // Proposals expire whether or not the agent is enabled.
        for agent in &agents {
            report.proposals_expired += expire_due(self, agent, self.clock.now()).await?;
        }
        for agent in agents.iter().filter(|a| !a.disabled) {
            let now = self.clock.now();
            for schedule in self
                .store
                .tenant(agent.tenant_id)
                .due_schedules(agent.key, now)
                .await?
            {
                let Some(cron) = self.parse_or_pause(agent, &schedule).await? else {
                    continue;
                };
                match self.gate.check(agent.tenant_id, agent.key).await {
                    GateDecision::Run => {}
                    GateDecision::Skip(SkipReason::Quota) => {
                        if self.advance(agent, &schedule, &cron, now).await? {
                            self.record_quota_skip(agent, &schedule).await?;
                            report.skipped += 1;
                        }
                        continue;
                    }
                    GateDecision::Skip(reason) => {
                        tracing::debug!(agent = %agent.id, schedule = %schedule.id, %reason, "schedule not fired");
                        continue;
                    }
                }
                // A schedule held back (e.g. by a suspension) can be far
                // behind; the catch-up window applies to it as after a restart.
                let within_window = self.within_catch_up_window(&schedule, &cron, now);
                if !self.advance(agent, &schedule, &cron, now).await? {
                    continue;
                }
                if !within_window {
                    tracing::info!(agent = %agent.id, schedule = %schedule.id, "missed run outside the catch-up window; not executed");
                    continue;
                }
                if self
                    .store
                    .tenant(agent.tenant_id)
                    .has_unfinished_run(agent.key, schedule.id)
                    .await?
                {
                    tracing::info!(agent = %agent.id, schedule = %schedule.id, "previous run still in progress; skipping");
                    self.store
                        .tenant(agent.tenant_id)
                        .record_skipped_run(
                            agent.key,
                            schedule.id,
                            "previous run still in progress",
                        )
                        .await?;
                    report.skipped += 1;
                } else if self.start(agent, schedule, Trigger::Due).await?.is_some() {
                    report.started += 1;
                }
            }
        }
        Ok(report)
    }

    async fn startup(self: &Arc<Self>) -> Result<StartupReport, StoreError> {
        let mut report = StartupReport::default();
        for agent in &self.agents.all() {
            report.interrupted_runs_closed += self
                .store
                .tenant(agent.tenant_id)
                .fail_unfinished_runs(agent.key, "interrupted by a platform restart")
                .await?;
            expire_due(self, agent, self.clock.now()).await?;
            if agent.disabled {
                continue;
            }
            let now = self.clock.now();
            for schedule in self
                .store
                .tenant(agent.tenant_id)
                .due_schedules(agent.key, now)
                .await?
            {
                let Some(cron) = self.parse_or_pause(agent, &schedule).await? else {
                    continue;
                };
                match self.gate.check(agent.tenant_id, agent.key).await {
                    GateDecision::Run => {}
                    GateDecision::Skip(SkipReason::Quota) => {
                        if self.advance(agent, &schedule, &cron, now).await? {
                            self.record_quota_skip(agent, &schedule).await?;
                        }
                        continue;
                    }
                    GateDecision::Skip(_) => continue,
                }
                let within_window = self.within_catch_up_window(&schedule, &cron, now);
                if !self.advance(agent, &schedule, &cron, now).await? {
                    continue;
                }
                if within_window {
                    if self
                        .start(agent, schedule, Trigger::CatchUp)
                        .await?
                        .is_some()
                    {
                        report.caught_up += 1;
                    }
                } else {
                    tracing::info!(agent = %agent.id, schedule = %schedule.id, "missed run outside the catch-up window; not executed");
                }
            }
        }
        Ok(report)
    }

    /// Whether the most recent missed fire time of a due schedule is at most
    /// the catch-up window ago.
    fn within_catch_up_window(
        &self,
        schedule: &Schedule,
        cron: &CronSchedule,
        now: DateTime<Utc>,
    ) -> bool {
        let last_missed = cron
            .last_at_or_before(now)
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or(schedule.next_run_at)
            .max(schedule.next_run_at);
        (now - last_missed)
            .to_std()
            .is_ok_and(|age| age <= self.settings.catch_up_window)
    }

    async fn record_quota_skip(
        &self,
        agent: &AgentSpec,
        schedule: &Schedule,
    ) -> Result<(), StoreError> {
        tracing::info!(agent = %agent.id, schedule = %schedule.id, "monthly quota used up; skipping run");
        self.store
            .tenant(agent.tenant_id)
            .record_skipped_run(agent.key, schedule.id, SkipReason::Quota.as_str())
            .await?;
        Ok(())
    }

    /// Moves `next_run_at` to the first fire time after `now`. Returns false
    /// if there is none (the schedule is then paused).
    async fn advance(
        &self,
        agent: &AgentSpec,
        schedule: &Schedule,
        cron: &CronSchedule,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let Some(next) = cron.next_after(now) else {
            tracing::error!(agent = %agent.id, schedule = %schedule.id, "schedule has no future fire time; pausing it");
            self.store
                .tenant(agent.tenant_id)
                .set_schedule_paused(agent.key, schedule.id, true)
                .await?;
            return Ok(false);
        };
        self.store
            .tenant(agent.tenant_id)
            .set_schedule_next_run(agent.key, schedule.id, next.with_timezone(&Utc))
            .await?;
        Ok(true)
    }

    /// Schedules are validated on creation, so this only fails on corrupt
    /// data; such a schedule is paused instead of being retried every tick.
    async fn parse_or_pause(
        &self,
        agent: &AgentSpec,
        schedule: &Schedule,
    ) -> Result<Option<CronSchedule>, StoreError> {
        match CronSchedule::parse(&schedule.cron, &schedule.timezone) {
            Ok(cron) => Ok(Some(cron)),
            Err(e) => {
                tracing::error!(agent = %agent.id, schedule = %schedule.id, "stored schedule is invalid ({e}); pausing it");
                self.store
                    .tenant(agent.tenant_id)
                    .set_schedule_paused(agent.key, schedule.id, true)
                    .await?;
                Ok(None)
            }
        }
    }

    async fn wait_idle(&self) {
        loop {
            let mut set = std::mem::take(&mut *self.in_flight.lock().unwrap());
            if set.is_empty() {
                return;
            }
            while let Some(res) = set.join_next().await {
                if let Err(e) = res {
                    tracing::error!("scheduled run task failed: {e}");
                }
            }
        }
    }
}

/// Title of the conversation a run's result is posted to; identifies the schedule.
fn thread_title(schedule: &Schedule) -> String {
    const MAX_PROMPT_CHARS: usize = 60;
    let id = schedule.id.to_string();
    let short_id = &id[..8];
    let prompt = schedule
        .prompt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let excerpt: String = prompt.chars().take(MAX_PROMPT_CHARS).collect();
    let ellipsis = if prompt.chars().count() > MAX_PROMPT_CHARS {
        "…"
    } else {
        ""
    };
    format!("Schedule {short_id}: {excerpt}{ellipsis}")
}

/// Executes due schedules. Cheap to clone.
#[derive(Clone)]
pub struct Scheduler {
    inner: Arc<Inner>,
}

impl Scheduler {
    pub fn new(deps: SchedulerDeps) -> Self {
        Self {
            inner: Arc::new(Inner {
                store: deps.store,
                runner: deps.runner,
                channels: deps.channels,
                agents: deps.agents,
                clock: deps.clock,
                settings: deps.settings,
                gate: deps.gate,
                delivery_check: OnceLock::new(),
                in_flight: Mutex::new(JoinSet::new()),
                events: broadcast::channel(PROPOSAL_EVENT_CAPACITY).0,
            }),
        }
    }

    /// Consults `check` before every run from now on (see
    /// [`DeliveryCheck`]). Only the first call takes effect.
    pub fn set_delivery_check(&self, check: Arc<dyn DeliveryCheck>) {
        if self.inner.delivery_check.set(check).is_err() {
            tracing::warn!("a delivery check is already set; ignoring");
        }
    }

    /// Every proposal decision (approved, rejected, failed, expired) of
    /// every tenant from now on, so the Discord side can update the proposal
    /// card and reply in the proposal's thread.
    pub fn proposal_events(&self) -> broadcast::Receiver<ProposalEvent> {
        self.inner.events.subscribe()
    }

    /// The `/schedule` command backend of `tenant`, sharing this
    /// scheduler's state. It only sees `tenant`'s agents and schedules.
    pub fn service(&self, tenant: TenantId) -> ScheduleService {
        ScheduleService::new(self.inner.clone(), tenant)
    }

    /// Must run once before the first [`tick`](Self::tick):
    ///
    /// 1. Runs left unfinished by the previous process are marked failed, so
    ///    they do not block their schedules forever.
    /// 2. For each active schedule whose `next_run_at` has passed, the most
    ///    recent missed fire time is computed. If it is within the catch-up
    ///    window the schedule runs once (never once per missed fire time);
    ///    either way `next_run_at` is recomputed from now.
    pub async fn startup(&self) -> Result<StartupReport, StoreError> {
        self.inner.startup().await
    }

    /// Starts every due schedule of every enabled agent of every tenant. A schedule whose
    /// previous run is unfinished gets a skipped record instead. Either way
    /// `next_run_at` advances to the first fire time after now. Runs execute
    /// in the background; see [`wait_idle`](Self::wait_idle).
    pub async fn tick(&self) -> Result<TickReport, StoreError> {
        self.inner.tick().await
    }

    /// Waits until all runs started so far have finished.
    pub async fn wait_idle(&self) {
        self.inner.wait_idle().await;
    }

    /// Runs [`startup`](Self::startup), then [`tick`](Self::tick)s every
    /// [`SchedulerSettings::tick_interval`] until `shutdown` resolves. Runs
    /// still in progress are not awaited; call [`wait_idle`](Self::wait_idle)
    /// for that.
    pub async fn run(&self, shutdown: impl Future<Output = ()>) {
        match self.startup().await {
            Ok(r) => tracing::info!(
                interrupted_runs_closed = r.interrupted_runs_closed,
                caught_up = r.caught_up,
                "scheduler started"
            ),
            Err(e) => tracing::error!("scheduler startup failed: {e}"),
        }
        let mut interval = tokio::time::interval(self.inner.settings.tick_interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                _ = interval.tick() => {
                    if let Err(e) = self.tick().await {
                        tracing::error!("scheduler tick failed: {e}");
                    }
                }
            }
        }
    }
}
