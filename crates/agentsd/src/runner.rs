//! Runs agents through the platform's tool loop, shared by the chat path and
//! the scheduler.
//!
//! [`AgentRunner`] owns the [`AgentLoop`] (provider, store, pricing, limits,
//! budget guard), the tool sandbox and the platform tools, and adds what the
//! loop does not do on its own:
//!
//! - the agent's spec is taken from the [`AgentDirectory`] when the run
//!   starts (after waiting for its turn), so changes made in the console
//!   apply to every run that starts later, and a deleted agent never runs;
//! - each agent gets exactly its tools: the sandbox tools plus the tools of
//!   the connectors it enables, and for runs started by a channel message
//!   the schedule tools (unless the agent turned them off), every run the
//!   image generation tool when the agent turned it on and a credential is
//!   available (image-generation D6), every run the
//!   skill read tool and chat runs the skill change tools (unless the
//!   agent turned skill edits in chat off; skill-direct-apply D4); see
//!   [`AgentRunner::tools_for`];
//! - every run gets the agent's skill index (names and descriptions of
//!   its active skills) in its system prompt, loaded from the store when
//!   the run starts (agent-skills D2);
//! - the message of a chat run offered the skill change tools notes in its
//!   `[context]` block whether the sender may change skills
//!   (context-editing D4; `AgentRunner::skill_edits_note`);
//! - runs of one `(tenant, agent, channel kind, conversation key)` never
//!   overlap, so the messages they append cannot interleave (later runs
//!   wait, in arrival order);
//! - at most the tenant's concurrency limit and the platform-wide
//!   `max_concurrent_runs` execute at once ([`RunLimiter`]);
//! - a tenant whose monthly quota is used up starts no run with platform
//!   credentials; the loop's [`QuotaBudget`] stops such a run before a model
//!   call once the quota is reached ([`QuotaTracker`]). Runs that use the
//!   tenant's own model key are not limited by the quota;
//! - deleting an agent and suspending or deleting a tenant cancel its queued
//!   and running runs ([`RunCanceller`]); the loop then removes the run's
//!   container, and every container still labelled with the agent or tenant
//!   is removed afterwards;
//! - a platform shutdown cancels runs in progress;
//! - the queued and running run ids are the "active runs" the periodic
//!   orphan sweep never touches ([`AgentRunner::sweep_orphans`]).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use agents_agent_loop::trace::{RunEndEvent, RunStartEvent, TraceLimits, trace_relative_path};
use agents_agent_loop::{
    AgentLoop, BudgetGuard, ConversationTarget, MessageContext, RunInput, RunObserver, RunOutcome,
    RunResult, RunTrace, SkillEdits, SkillSummary, TraceEvent,
};
use agents_connector_gcal::CONNECTOR_ID as GCAL;
use agents_connector_gdrive::{CONNECTOR_ID as GDRIVE, GdriveConnector};
use agents_connector_github::CONNECTOR_ID as GITHUB;
use agents_core::channel::ConversationRef;
use agents_core::sandbox::{SandboxError, ToolSandbox};
use agents_core::tool::Tool;
use agents_core::{AgentKey, AgentSpec, RunId, TenantId, TenantStatus};
use agents_scheduler::{ScheduledRun, ScheduledRunner};
use agents_store::{
    CredentialSource, NewRun, RunResultKind, Schedule, ScheduleId, Store, Tenant, TriggerKind,
};
use agents_tenancy::{AgentDirectory, QuotaTracker, RunCanceller, RunLimiter, TenantEvent};
use agents_tool_image::ImageGeneration;
use async_trait::async_trait;
use tokio::sync::{OwnedMutexGuard, watch};

use crate::drive_sharing_tools::DriveSharingTooling;
use crate::messages;
use crate::schedule_tools::{ChatOrigin, ScheduleTooling};
use crate::skill_tools::{
    ChatRefusal, NoSkillNotices, SKILL_WRITE, SkillChangeNotices, SkillTooling, resolve_chat_actor,
};

/// What started a run; decides whether it gets the schedule tools
/// (agent-schedules design D4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunKind {
    /// A channel message by `ChatOrigin::requester`: the run may get the
    /// schedule tools, acting for that user.
    Chat(ChatOrigin),
    /// A schedule fired (or a run with no requesting user): never any
    /// schedule tools.
    Scheduled,
}

/// Serialization key of a run: one conversation of one agent of one tenant.
pub type ConversationKey = (TenantId, AgentKey, String, String);

/// How long cancelling waits for the cancelled runs to wind down (the loop
/// drops the in-flight call and removes the container).
const CANCEL_WAIT: Duration = Duration::from_secs(60);

/// Per-key async locks; entries disappear once nobody holds or waits for
/// them.
#[derive(Default)]
struct KeyedLocks {
    locks: Mutex<HashMap<ConversationKey, std::sync::Weak<tokio::sync::Mutex<()>>>>,
}

impl KeyedLocks {
    async fn acquire(&self, key: ConversationKey) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, weak| weak.strong_count() > 0);
            match locks.get(&key).and_then(std::sync::Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(key, Arc::downgrade(&lock));
                    lock
                }
            }
        };
        // `tokio::sync::Mutex` is fair: waiters get the lock in FIFO order.
        // The waiter takes its place in that queue on the first poll; from
        // then on the next message of the conversation may go ahead and
        // queue behind it (inbound-ingress-split D4).
        let mut acquire = std::pin::pin!(lock.lock_owned());
        let mut queued = false;
        std::future::poll_fn(|cx| {
            let polled = std::future::Future::poll(acquire.as_mut(), cx);
            if !queued {
                queued = true;
                agents_core::order::mark_queued();
            }
            polled
        })
        .await
    }
}

/// [`BudgetGuard`] of the loop backed by the tenant quota cache.
pub struct QuotaBudget(pub Arc<QuotaTracker>);

#[async_trait]
impl BudgetGuard for QuotaBudget {
    async fn allows(&self, agent: &AgentSpec) -> bool {
        !self.0.exhausted(agent.tenant_id).await
    }

    async fn recorded(&self, agent: &AgentSpec, cost_micros: u64) {
        self.0.record(agent.tenant_id, cost_micros).await;
    }
}

/// A queued or running run that can be cancelled.
struct ActiveRun {
    tenant: TenantId,
    key: AgentKey,
    cancel: watch::Sender<bool>,
}

/// Queued and running runs.
struct Registry {
    runs: Mutex<HashMap<RunId, ActiveRun>>,
    /// Bumped whenever a run leaves the registry.
    changed: watch::Sender<u64>,
}

impl Registry {
    fn new() -> Self {
        Self {
            runs: Mutex::new(HashMap::new()),
            changed: watch::Sender::new(0),
        }
    }

    fn runs(&self) -> MutexGuard<'_, HashMap<RunId, ActiveRun>> {
        self.runs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn register(&self, run_id: RunId, tenant: TenantId, key: AgentKey) -> RunTicket<'_> {
        let (cancel, cancelled) = watch::channel(false);
        self.runs().insert(
            run_id,
            ActiveRun {
                tenant,
                key,
                cancel,
            },
        );
        RunTicket {
            registry: self,
            run_id,
            cancelled,
        }
    }

    /// Signals the matching runs and waits (bounded) until they all left.
    async fn cancel_where(&self, matches: impl Fn(&ActiveRun) -> bool) -> usize {
        let mut changed = self.changed.subscribe();
        let ids: Vec<RunId> = self
            .runs()
            .iter()
            .filter(|(_, run)| matches(run))
            .map(|(id, run)| {
                run.cancel.send_replace(true);
                *id
            })
            .collect();
        if ids.is_empty() {
            return 0;
        }
        let wait = async {
            loop {
                if !ids.iter().any(|id| self.runs().contains_key(id)) {
                    break;
                }
                if changed.changed().await.is_err() {
                    break;
                }
            }
        };
        if tokio::time::timeout(CANCEL_WAIT, wait).await.is_err() {
            tracing::warn!(runs = ids.len(), "cancelled runs did not stop in time");
        }
        ids.len()
    }
}

/// A run's registration; removing it on drop wakes cancellers.
struct RunTicket<'a> {
    registry: &'a Registry,
    run_id: RunId,
    cancelled: watch::Receiver<bool>,
}

impl RunTicket<'_> {
    fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }
}

impl Drop for RunTicket<'_> {
    fn drop(&mut self) {
        self.registry.runs().remove(&self.run_id);
        self.registry
            .changed
            .send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// Everything [`AgentRunner`] needs.
pub struct RunnerDeps {
    pub agent_loop: AgentLoop,
    pub store: Store,
    pub directory: Arc<AgentDirectory>,
    pub quota: Arc<QuotaTracker>,
    pub limiter: Arc<RunLimiter>,
    pub sandbox: Arc<dyn ToolSandbox>,
    /// Tools of the Google Drive connector (`None` without `[google]`).
    pub gdrive_tools: Option<Vec<Arc<dyn Tool>>>,
    /// Tools of the Google Calendar connector (`None` unless `[google]`
    /// has `calendar = true`).
    pub gcal_tools: Option<Vec<Arc<dyn Tool>>>,
    /// Tools of the GitHub connector (`None` without `[github]`).
    pub github_tools: Option<Vec<Arc<dyn Tool>>>,
    /// Image generation (`generate_image`; image-generation D6). `None`
    /// without `[google]` (the platform has no Google Drive to save the
    /// results to).
    pub image_generation: Option<Arc<ImageGeneration>>,
    /// Sandbox tools offered to every agent.
    pub sandbox_tools: Vec<Arc<dyn Tool>>,
    /// Becomes `true` on platform shutdown; runs in progress are cancelled.
    pub shutdown: watch::Receiver<bool>,
}

/// Runs agents; shared behind an `Arc`.
pub struct AgentRunner {
    agent_loop: AgentLoop,
    store: Store,
    directory: Arc<AgentDirectory>,
    quota: Arc<QuotaTracker>,
    limiter: Arc<RunLimiter>,
    sandbox: Arc<dyn ToolSandbox>,
    gdrive_tools: Option<Vec<Arc<dyn Tool>>>,
    gcal_tools: Option<Vec<Arc<dyn Tool>>>,
    github_tools: Option<Vec<Arc<dyn Tool>>>,
    image_generation: Option<Arc<ImageGeneration>>,
    sandbox_tools: Vec<Arc<dyn Tool>>,
    locks: KeyedLocks,
    registry: Registry,
    /// Suspended or deleted tenants: no run starts.
    blocked: Mutex<HashSet<TenantId>>,
    shutdown: watch::Receiver<bool>,
    /// Set once the scheduler exists (it is built after the runner).
    schedule_tools: OnceLock<ScheduleTooling>,
    /// Where skill changes made in chat are announced; until set, nowhere.
    skill_notices: OnceLock<Arc<dyn SkillChangeNotices>>,
    /// `gdrive_set_link_sharing` for chat runs of agents with Drive
    /// (gdrive-share-link D5); unset without the platform's Drive.
    drive_sharing: OnceLock<DriveSharingTooling>,
    /// `data_dir` under which runs write their trace (`[trace] enabled`,
    /// run-cost-trace D3); unset: no trace files, run records only.
    trace_dir: OnceLock<PathBuf>,
}

/// Prefix of the conversation key a scheduled run starts under, before its
/// result is posted (the conversation then moves to the result thread).
pub const SCHEDULE_KEY_PREFIX: &str = "schedule:";

fn not_run(result: RunResult) -> RunOutcome {
    RunOutcome {
        result,
        conversation_id: None,
        context_lost: false,
        model_calls: 0,
        credential_source: None,
    }
}

impl AgentRunner {
    /// Builds the runner, gives the loop the quota guard and registers the
    /// runner as the directory's canceller.
    pub fn new(deps: RunnerDeps) -> Arc<Self> {
        let agent_loop = deps
            .agent_loop
            .with_budget(Arc::new(QuotaBudget(deps.quota.clone())));
        let runner = Arc::new(Self {
            agent_loop,
            store: deps.store,
            directory: deps.directory,
            quota: deps.quota,
            limiter: deps.limiter,
            sandbox: deps.sandbox,
            gdrive_tools: deps.gdrive_tools,
            gcal_tools: deps.gcal_tools,
            github_tools: deps.github_tools,
            image_generation: deps.image_generation,
            sandbox_tools: deps.sandbox_tools,
            locks: KeyedLocks::default(),
            registry: Registry::new(),
            blocked: Mutex::new(HashSet::new()),
            shutdown: deps.shutdown,
            schedule_tools: OnceLock::new(),
            skill_notices: OnceLock::new(),
            drive_sharing: OnceLock::new(),
            trace_dir: OnceLock::new(),
        });
        let canceller: Weak<dyn RunCanceller> = Arc::downgrade(&runner) as Weak<dyn RunCanceller>;
        runner.directory.set_canceller(canceller);
        runner
    }

    pub fn agent_loop(&self) -> &AgentLoop {
        &self.agent_loop
    }

    pub fn directory(&self) -> &Arc<AgentDirectory> {
        &self.directory
    }

    pub fn quota(&self) -> &Arc<QuotaTracker> {
        &self.quota
    }

    pub fn limiter(&self) -> &Arc<RunLimiter> {
        &self.limiter
    }

    /// Number of queued and running runs.
    pub fn active_runs(&self) -> usize {
        self.registry.runs().len()
    }

    /// Whether `run_id` is an active run: registered before any check of the
    /// run (so before its sandbox can start) and removed only after the loop
    /// returned, i.e. after [`agents_core::tool::LazySandbox::stop`]
    /// completed. Containers of other run ids are not in use by this
    /// instance.
    pub fn is_run_active(&self, run_id: RunId) -> bool {
        self.registry.runs().contains_key(&run_id)
    }

    /// Ids of the active runs (see [`AgentRunner::is_run_active`]).
    pub fn active_run_ids(&self) -> HashSet<RunId> {
        self.registry.runs().keys().copied().collect()
    }

    /// One tick of the periodic orphan cleanup: removes this instance's
    /// containers that belong to no active run and were created at least
    /// `min_age` ago (gvisor-sandbox design D5). Returns how many were
    /// removed.
    pub async fn sweep_orphans(&self, min_age: Duration) -> Result<usize, SandboxError> {
        let is_active = |run_id: RunId| self.is_run_active(run_id);
        self.sandbox.sweep_orphans(&is_active, min_age).await
    }

    /// Prepare `agent`'s workspace before the platform writes into it outside
    /// a run (see [`ToolSandbox::prepare_workspace`]). Best effort: a
    /// failure is logged and the caller goes on.
    pub async fn prepare_workspace(&self, agent: &AgentSpec) {
        if let Err(e) = self.sandbox.prepare_workspace(agent).await {
            tracing::warn!(agent = %agent.id, error = %e, "cannot prepare the agent workspace");
        }
    }

    /// Offers the schedule tools to chat runs from now on (the scheduler is
    /// built after the runner). Only the first call has an effect.
    pub fn enable_schedule_tools(&self, tooling: ScheduleTooling) {
        if self.schedule_tools.set(tooling).is_err() {
            tracing::warn!("schedule tools were already enabled");
        }
    }

    /// Announces skill changes made in chat through `notices` from now on
    /// (the notifier needs the channels, built after the runner). Only the
    /// first call has an effect.
    pub fn enable_skill_notices(&self, notices: Arc<dyn SkillChangeNotices>) {
        if self.skill_notices.set(notices).is_err() {
            tracing::warn!("skill change notices were already enabled");
        }
    }

    /// Offers `gdrive_set_link_sharing` to chat runs of agents that enable
    /// the Drive connector from now on (gdrive-share-link D5), backed by the
    /// platform's Drive `connector`. Only the first call has an effect.
    pub fn enable_drive_link_sharing(&self, connector: Arc<GdriveConnector>) {
        let tooling = DriveSharingTooling::new(connector, self.store.clone());
        if self.drive_sharing.set(tooling).is_err() {
            tracing::warn!("Drive link sharing tool was already enabled");
        }
    }

    /// Writes a trace file of every run that starts from now on under
    /// `<data_dir>/runs/` (`[trace] enabled`, run-cost-trace D3). Without
    /// this call runs keep only their run record. Only the first call has
    /// an effect.
    pub fn enable_run_traces(&self, data_dir: PathBuf) {
        if self.trace_dir.set(data_dir).is_err() {
            tracing::warn!("run traces were already enabled");
        }
    }

    fn skill_tooling(&self) -> SkillTooling {
        let notices = self
            .skill_notices
            .get()
            .cloned()
            .unwrap_or_else(|| Arc::new(NoSkillNotices));
        SkillTooling::new(self.store.clone(), notices)
    }

    /// The tools a run of `agent` may use: the sandbox tools, the tools of
    /// its enabled connectors (with Drive, chat runs also get
    /// `gdrive_set_link_sharing` bound to the run's requester once
    /// [`AgentRunner::enable_drive_link_sharing`] was called;
    /// gdrive-share-link D5), `generate_image` (when the
    /// agent's image generation toggle is on and a credential is available;
    /// image-generation D6), `skill_read` and, only for [`RunKind::Chat`]
    /// runs, the schedule tools bound to the run's requester and thread
    /// (when the agent's `schedule_tools_enabled` setting is on) and
    /// `skill_write`, `skill_history` and `skill_revert` (when its "allow
    /// skill edits in chat" setting is on; offered whoever sent the
    /// message, the tools check on every call who may use them,
    /// skill-direct-apply D4, line-group-skill-edit-mode D2). Whether
    /// `skill_write` is in the list also decides the run's "# Skills"
    /// wording (the loop derives `skill_edits_offered` from the tools it is
    /// given; line-group-skill-edit-mode D6). Nothing else. Scheduled runs never get the
    /// schedule or skill change tools; the settings are read from the
    /// store on every run and a failed read leaves the tools out.
    pub async fn tools_for(&self, agent: &AgentSpec, kind: &RunKind) -> Vec<Arc<dyn Tool>> {
        let mut tools = self.sandbox_tools.clone();
        if agent.has_connector(GDRIVE)
            && let Some(gdrive) = &self.gdrive_tools
        {
            tools.extend(gdrive.iter().cloned());
            if let RunKind::Chat(origin) = kind
                && let Some(sharing) = self.drive_sharing.get()
            {
                tools.push(sharing.tool(origin));
            }
        }
        if agent.has_connector(GCAL)
            && let Some(gcal) = &self.gcal_tools
        {
            tools.extend(gcal.iter().cloned());
        }
        if agent.has_connector(GITHUB)
            && let Some(github) = &self.github_tools
        {
            tools.extend(github.iter().cloned());
        }
        if let Some(tool) = self.image_tool(agent).await {
            tools.push(tool);
        }
        // Not in a console member's direct message (console-webchat D9):
        // it has no delivery of its own.
        if let RunKind::Chat(origin) = kind
            && origin.route != agents_core::channel::InboundRoute::ConsoleDirect
            && let Some(tooling) = self.schedule_tools.get()
            && self.schedule_tools_enabled(agent).await
        {
            tools.extend(tooling.tools(origin));
        }
        let skills = self.skill_tooling();
        tools.push(skills.read_tool());
        if let RunKind::Chat(origin) = kind
            && self.chat_skill_edits_enabled(agent).await
        {
            tools.extend(skills.chat_tools(origin));
        }
        tools
    }

    /// What the `[context]` block of a run's message says about the
    /// sender's skill changes (context-editing D4): only for a chat run
    /// that is offered `skill_write` (so `None` for scheduled runs and when
    /// the agent turned skill edits in chat off), decided by the same
    /// [`resolve_chat_actor`] the tools call (lookup errors fail closed:
    /// not allowed). A hint only; the tools decide again on every call.
    /// The tools and the system prompt do not depend on it, so senders
    /// taking turns in a group keep the prompt cache.
    async fn skill_edits_note(
        &self,
        agent: &AgentSpec,
        kind: &RunKind,
        tools: &[Arc<dyn Tool>],
    ) -> Option<SkillEdits> {
        let RunKind::Chat(origin) = kind else {
            return None;
        };
        if !tools.iter().any(|t| t.name() == SKILL_WRITE) {
            return None;
        }
        Some(
            match resolve_chat_actor(&self.store, agent.tenant_id, origin).await {
                Ok(_) => SkillEdits::Allowed,
                Err(ChatRefusal::LineGroupOwnerOnly) => SkillEdits::NotAllowedLineGroupOwnerOnly,
                Err(ChatRefusal::NotAMember) => SkillEdits::NotAllowed,
            },
        )
    }

    /// The run's `generate_image` tool (image-generation D6): offered when
    /// the platform has image generation (it has Google Drive), the agent's
    /// image generation toggle is on and a credential is available (the
    /// tenant's OpenAI key, else the platform image key; see
    /// [`ImageGeneration::tool_for`]). Whether the agent has connected
    /// Google Drive does not matter: the tool then tells the user how to
    /// connect it. Decided once per run, for chat and scheduled runs alike.
    async fn image_tool(&self, agent: &AgentSpec) -> Option<Arc<dyn Tool>> {
        let images = self.image_generation.as_ref()?;
        if !self.image_generation_enabled(agent).await {
            return None;
        }
        images.tool_for(agent).await
    }

    /// The agent's image generation toggle; off when it cannot be read.
    async fn image_generation_enabled(&self, agent: &AgentSpec) -> bool {
        match self
            .store
            .tenant(agent.tenant_id)
            .image_generation_enabled(agent.key)
            .await
        {
            Ok(Some(enabled)) => enabled,
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(agent = %agent.id, error = %e, "cannot read the image generation setting; image generation not offered");
                false
            }
        }
    }

    /// The agent's "allow skill edits in chat" setting; off when it cannot
    /// be read.
    async fn chat_skill_edits_enabled(&self, agent: &AgentSpec) -> bool {
        match self
            .store
            .tenant(agent.tenant_id)
            .chat_skill_edits_enabled(agent.key)
            .await
        {
            Ok(Some(enabled)) => enabled,
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(agent = %agent.id, error = %e, "cannot read the skill edits in chat setting; skill change tools not offered");
                false
            }
        }
    }

    /// The index of `agent`'s active skills for its system prompt; empty
    /// (no index) when it cannot be read.
    pub async fn skill_index(&self, agent: &AgentSpec) -> Vec<SkillSummary> {
        match self
            .store
            .tenant(agent.tenant_id)
            .skill_index(agent.key)
            .await
        {
            Ok(index) => index
                .into_iter()
                .map(|s| SkillSummary::new(s.name, s.description))
                .collect(),
            Err(e) => {
                tracing::warn!(agent = %agent.id, error = %e, "cannot read the agent's skills; run without the skill index");
                Vec::new()
            }
        }
    }

    /// The agent's "help manage schedules" setting; off when it cannot be
    /// read.
    async fn schedule_tools_enabled(&self, agent: &AgentSpec) -> bool {
        match self
            .store
            .tenant(agent.tenant_id)
            .schedule_tools_enabled(agent.key)
            .await
        {
            Ok(Some(enabled)) => enabled,
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(agent = %agent.id, error = %e, "cannot read the schedule tools setting; schedule tools not offered");
                false
            }
        }
    }

    fn blocked(&self) -> MutexGuard<'_, HashSet<TenantId>> {
        self.blocked.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_blocked(&self, tenant: TenantId) -> bool {
        self.blocked().contains(&tenant)
    }

    /// Whether the store says `tenant` may run now. The in-memory blocked
    /// set only covers changes seen as events; this also covers tenants that
    /// were already suspended or being deleted when the daemon started.
    /// Fails closed: a missing tenant or a store error refuses the run.
    /// Returns the tenant as read when it may run, so the run can use its
    /// settings (the time zone, workspace-timezone D2) without reading it
    /// again.
    async fn tenant_may_run(&self, tenant: TenantId) -> Option<Tenant> {
        if self.is_blocked(tenant) {
            return None;
        }
        match self.store.operator().tenant(tenant).await {
            Ok(Some(t)) if t.status == TenantStatus::Active => Some(t),
            Ok(Some(_)) => None,
            Ok(None) => {
                tracing::warn!(%tenant, "tenant not found; run refused");
                None
            }
            Err(e) => {
                tracing::error!(%tenant, error = %e, "cannot read the tenant's status; run refused");
                None
            }
        }
    }

    /// Runs the agent `agent` names (by tenant and key) on `user_text` in
    /// the conversation `target` names. Only `agent.tenant_id` and
    /// `agent.key` are used: the definition itself is read from the
    /// directory when the run starts. A run without a requesting user: no
    /// schedule tools (see [`AgentRunner::run_as`]).
    pub async fn run(
        &self,
        agent: &AgentSpec,
        target: ConversationTarget,
        user_text: String,
        context: MessageContext,
    ) -> RunOutcome {
        self.run_as(agent, target, user_text, context, RunKind::Scheduled)
            .await
    }

    /// [`AgentRunner::run`] for a run of `kind`; the chat path passes
    /// [`RunKind::Chat`] with the triggering message's author and thread.
    pub async fn run_as(
        &self,
        agent: &AgentSpec,
        target: ConversationTarget,
        user_text: String,
        context: MessageContext,
        kind: RunKind,
    ) -> RunOutcome {
        self.run_observed(agent, target, user_text, context, kind, None)
            .await
    }

    /// [`AgentRunner::run_as`] reporting the loop's progress events to
    /// `observer` (the chat path; discord-progress-feedback design D1).
    pub async fn run_observed(
        &self,
        agent: &AgentSpec,
        target: ConversationTarget,
        user_text: String,
        context: MessageContext,
        kind: RunKind,
        observer: Option<Arc<dyn RunObserver>>,
    ) -> RunOutcome {
        self.run_agent_observed(
            agent.tenant_id,
            agent.key,
            target,
            user_text,
            context,
            kind,
            observer,
        )
        .await
    }

    /// Runs `tenant`'s agent `key`.
    ///
    /// Waits for earlier runs of the same conversation, then for a slot of
    /// the tenant and of the platform. Without calling the model or starting
    /// a sandbox it refuses: an agent that no longer exists or a suspended
    /// tenant, including one already suspended or being deleted in the
    /// store ([`RunResult::Stopped`]), a disabled agent (callers check this
    /// first), and a tenant whose quota is used up
    /// ([`RunResult::QuotaExhausted`]).
    pub async fn run_agent(
        &self,
        tenant: TenantId,
        key: AgentKey,
        target: ConversationTarget,
        user_text: String,
        context: MessageContext,
    ) -> RunOutcome {
        self.run_agent_as(tenant, key, target, user_text, context, RunKind::Scheduled)
            .await
    }

    /// [`AgentRunner::run_agent`] for a run of `kind`.
    pub async fn run_agent_as(
        &self,
        tenant: TenantId,
        key: AgentKey,
        target: ConversationTarget,
        user_text: String,
        context: MessageContext,
        kind: RunKind,
    ) -> RunOutcome {
        self.run_agent_observed(tenant, key, target, user_text, context, kind, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_agent_observed(
        &self,
        tenant: TenantId,
        key: AgentKey,
        target: ConversationTarget,
        user_text: String,
        context: MessageContext,
        kind: RunKind,
        observer: Option<Arc<dyn RunObserver>>,
    ) -> RunOutcome {
        let run_id = RunId::new();
        // Registered before any check, so a cancellation that happens from
        // here on reaches this run.
        let ticket = self.registry.register(run_id, tenant, key);
        // A run of an agent that does not exist has nothing to belong to:
        // no run record (run-cost-trace D2).
        let Some(agent) = self.directory.get_in(tenant, key) else {
            return not_run(RunResult::Stopped);
        };
        let record = self.start_run_record(run_id, &agent, &target, &kind).await;
        // The conversation's turn is held until the record is closed, so
        // whoever waits for the turn (e.g. `/new`) sees the run finished
        // and its outcome handed back as before.
        let (outcome, result, _turn) = self
            .run_recorded(
                run_id,
                &ticket,
                tenant,
                key,
                target,
                user_text,
                context,
                kind,
                observer,
                record.trace.clone(),
            )
            .await;
        self.finish_run_record(record, &outcome, result).await;
        outcome
    }

    /// The checks and the run of [`AgentRunner::run_agent_observed`] once
    /// its run record exists; every exit returns the run's outcome, the
    /// result kind its record is closed with and, once taken, the
    /// conversation's turn (released by the caller after closing the
    /// record).
    #[allow(clippy::too_many_arguments)]
    async fn run_recorded(
        &self,
        run_id: RunId,
        ticket: &RunTicket<'_>,
        tenant: TenantId,
        key: AgentKey,
        target: ConversationTarget,
        user_text: String,
        context: MessageContext,
        kind: RunKind,
        observer: Option<Arc<dyn RunObserver>>,
        trace: Option<Arc<RunTrace>>,
    ) -> (RunOutcome, RunResultKind, Option<OwnedMutexGuard<()>>) {
        let stopped = || (not_run(RunResult::Stopped), RunResultKind::Stopped, None);
        match self.directory.get_in(tenant, key) {
            _ if self.is_blocked(tenant) => return stopped(),
            None => return stopped(),
            Some(agent) if agent.disabled => {
                return (not_run(disabled(&agent)), RunResultKind::Stopped, None);
            }
            Some(_) => {}
        }
        let (channel_kind, conversation_key) = target_parts(&target);

        let mut cancelled = ticket.cancelled.clone();
        let mut shutdown = self.shutdown.clone();
        let wait = async {
            let turn = self
                .locks
                .acquire((
                    tenant,
                    key,
                    channel_kind.to_owned(),
                    conversation_key.to_owned(),
                ))
                .await;
            let permit = self.limiter.acquire(tenant).await;
            (turn, permit)
        };
        let (turn, _permit) = tokio::select! {
            biased;
            _ = cancelled.wait_for(|c| *c) => return stopped(),
            // A dropped sender means the platform is going away as well.
            _ = shutdown.wait_for(|stop| *stop) => {
                return (not_run(RunResult::Cancelled), RunResultKind::Cancelled, None);
            }
            slots = wait => slots,
        };
        let turn = Some(turn);

        // The definition as of now: changes made while waiting apply.
        let stopped = || (not_run(RunResult::Stopped), RunResultKind::Stopped);
        let agent = match self.directory.get_in(tenant, key) {
            _ if ticket.is_cancelled() || self.is_blocked(tenant) => {
                let (o, r) = stopped();
                return (o, r, turn);
            }
            None => {
                let (o, r) = stopped();
                return (o, r, turn);
            }
            Some(agent) if agent.disabled => {
                return (not_run(disabled(&agent)), RunResultKind::Stopped, turn);
            }
            Some(agent) => agent,
        };
        let workspace = self.tenant_may_run(tenant).await;
        let Some(workspace) = workspace.filter(|_| !ticket.is_cancelled()) else {
            tracing::info!(agent = %agent.id, %tenant, %run_id, "tenant not active; run not started");
            let (o, r) = stopped();
            return (o, r, turn);
        };
        if self.quota.exhausted(tenant).await && !self.uses_tenant_key(&agent).await {
            tracing::info!(agent = %agent.id, %tenant, %run_id, "tenant quota exhausted; run not started");
            let mut outcome = not_run(RunResult::QuotaExhausted {
                text: String::new(),
            });
            outcome.credential_source = Some(CredentialSource::Platform);
            return (outcome, RunResultKind::QuotaExhausted, turn);
        }

        tracing::info!(agent = %agent.id, %tenant, %run_id, "run started");
        let tools = self.tools_for(&agent, &kind).await;
        let mut context = context;
        context.skill_edits = self.skill_edits_note(&agent, &kind, &tools).await;
        // workspace-timezone D2: every run shows the current time in the
        // workspace's zone, read now so a change applies to the next run.
        context.timezone = workspace.time_zone();
        let input = RunInput {
            agent: &agent,
            run_id,
            conversation: target,
            user_text,
            context,
            tools,
            sandbox: self.sandbox.clone(),
            observer,
            skills: self.skill_index(&agent).await,
            trace,
        };
        let mut shutdown = self.shutdown.clone();
        let mut cancelled = ticket.cancelled.clone();
        let cancel = async move {
            tokio::select! {
                _ = shutdown.wait_for(|stop| *stop) => {}
                _ = cancelled.wait_for(|c| *c) => {}
            }
        };
        let mut outcome = self.agent_loop.run_until(input, cancel).await;
        if matches!(outcome.result, RunResult::Cancelled)
            && ticket.is_cancelled()
            && !*self.shutdown.borrow()
        {
            outcome.result = RunResult::Stopped;
        }
        let result = result_kind(&outcome.result);
        (outcome, result, turn)
    }

    /// Records the start of a run of `agent` (run-cost-trace D2) and, with
    /// traces on, creates its trace and writes `run_start` (D3). Failures
    /// are logged; the run goes on without a record or trace.
    async fn start_run_record(
        &self,
        run_id: RunId,
        agent: &AgentSpec,
        target: &ConversationTarget,
        kind: &RunKind,
    ) -> RunRecordHandle {
        let started = std::time::Instant::now();
        let started_at = chrono::Utc::now();
        let (channel_kind, conversation_key) = target_parts(target);
        let (trigger, schedule_id) = run_trigger(kind, conversation_key);
        let tenant = agent.tenant_id;
        let trace = self.trace_dir.get().map(|data_dir| {
            let relative = trace_relative_path(
                &tenant.to_string(),
                &agent.key.to_string(),
                started_at,
                &run_id.to_string(),
            );
            let trace = Arc::new(RunTrace::new(data_dir.join(&relative)));
            (relative.to_string_lossy().into_owned(), trace)
        });
        let (trace_path, trace) = trace.unzip();
        let new = NewRun {
            run_id,
            agent_key: agent.key,
            conversation_id: None,
            channel_kind: Some(channel_kind.to_owned()),
            trigger,
            schedule_id,
            trace_path,
        };
        let recorded = match self.store.tenant(tenant).start_agent_run(&new).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(agent = %agent.id, %tenant, %run_id, error = %e, "cannot record the run start");
                false
            }
        };
        if let Some(trace) = &trace {
            let event = self.run_start_event(run_id, agent, started_at, &new).await;
            trace.event(TraceEvent::RunStart(event));
        }
        RunRecordHandle {
            run_id,
            tenant,
            started,
            recorded,
            trace,
        }
    }

    /// The `run_start` event of a run of `agent` (D4): the model, provider,
    /// credential source and effort the run is planned to use.
    async fn run_start_event(
        &self,
        run_id: RunId,
        agent: &AgentSpec,
        ts: chrono::DateTime<chrono::Utc>,
        new: &NewRun,
    ) -> RunStartEvent {
        let planned = match self.agent_loop.planned_run(agent).await {
            Ok(planned) => planned,
            Err(e) => {
                tracing::warn!(agent = %agent.id, error = %e, "cannot plan the run's model for its trace");
                None
            }
        };
        let (model, provider, source, effort) = match planned {
            Some(p) => (
                p.model,
                p.provider.map_or("unknown", |k| k.as_str()).to_owned(),
                p.source.as_str().to_owned(),
                effort_str(p.effort),
            ),
            None => (agent.model.clone(), "unknown".into(), "none".into(), None),
        };
        let limits = self.agent_loop.limits();
        RunStartEvent {
            ts,
            run_id: run_id.to_string(),
            tenant: agent.tenant_id.to_string(),
            agent_key: agent.key.to_string(),
            agent_slug: Some(agent.id.to_string()),
            channel_kind: new.channel_kind.clone(),
            trigger: new.trigger.as_str().to_owned(),
            schedule_id: new.schedule_id.map(|s| s.to_string()),
            model,
            provider,
            source,
            effort,
            limits: TraceLimits {
                max_model_calls: limits.max_model_calls,
                max_tokens: limits.max_tokens,
                timeout_s: limits.run_timeout.as_secs(),
            },
        }
    }

    /// Closes a run on every exit path (run-cost-trace D2): writes
    /// `run_end` first (so background compaction events follow it), then
    /// records the conversation, result and model calls.
    async fn finish_run_record(
        &self,
        record: RunRecordHandle,
        outcome: &RunOutcome,
        result: RunResultKind,
    ) {
        if let Some(trace) = &record.trace {
            trace.event(TraceEvent::RunEnd(RunEndEvent {
                ts: chrono::Utc::now(),
                result: result.as_str().to_owned(),
                model_calls: outcome.model_calls,
                ms: u64::try_from(record.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            }));
        }
        if !record.recorded {
            return;
        }
        let store = self.store.tenant(record.tenant);
        let run_id = record.run_id;
        if let Some(conversation) = outcome.conversation_id
            && let Err(e) = store.set_agent_run_conversation(run_id, conversation).await
        {
            tracing::warn!(tenant = %record.tenant, %run_id, error = %e, "cannot record the run's conversation");
        }
        if let Err(e) = store
            .finish_agent_run(run_id, result, u64::from(outcome.model_calls))
            .await
        {
            tracing::warn!(tenant = %record.tenant, %run_id, error = %e, "cannot record the run end");
        }
    }

    /// Waits for the turn of the conversation `(tenant, key, channel_kind,
    /// conversation_key)` (the same per-conversation lock runs take; FIFO,
    /// so runs queued earlier finish first and runs queued later wait) and
    /// awaits `work` while holding it. Used to reset a conversation between
    /// runs (owner-dm-agent design 3).
    pub async fn in_conversation_turn<T>(
        &self,
        tenant: TenantId,
        key: AgentKey,
        channel_kind: &str,
        conversation_key: &str,
        work: impl std::future::Future<Output = T>,
    ) -> T {
        let _turn = self
            .locks
            .acquire((
                tenant,
                key,
                channel_kind.to_owned(),
                conversation_key.to_owned(),
            ))
            .await;
        work.await
    }

    /// Whether a run of `agent` would use the tenant's own model key (then
    /// the monthly quota does not apply). Unknown (store error) counts as
    /// platform credentials: the quota check fails closed.
    async fn uses_tenant_key(&self, agent: &AgentSpec) -> bool {
        match self.agent_loop.planned_source(agent).await {
            Ok(source) => source == Some(CredentialSource::Tenant),
            Err(e) => {
                tracing::warn!(agent = %agent.id, error = %e, "cannot read the tenant's model keys");
                false
            }
        }
    }

    /// Refuses new runs of `tenant` and cancels its queued and running runs
    /// (suspension or deletion). Returns once they stopped.
    pub async fn suspend_tenant(&self, tenant: TenantId) -> usize {
        self.blocked().insert(tenant);
        self.cancel_tenant(tenant).await
    }

    /// Accepts runs of `tenant` again.
    pub fn resume_tenant(&self, tenant: TenantId) {
        self.blocked().remove(&tenant);
    }

    /// Applies a tenant change to the runner, the directory, the quota
    /// cache and the run limiter. Bot changes are the Discord channel's.
    pub async fn handle_tenant_event(&self, event: TenantEvent) {
        match event {
            TenantEvent::BotChanged { .. }
            | TenantEvent::GuildsChanged { .. }
            | TenantEvent::SharedGuildsChanged { .. } => {}
            TenantEvent::Suspended { tenant_id } => {
                let n = self.suspend_tenant(tenant_id).await;
                tracing::info!(tenant = %tenant_id, cancelled_runs = n, "tenant suspended");
            }
            TenantEvent::Resumed { tenant_id } => {
                self.resume_tenant(tenant_id);
                tracing::info!(tenant = %tenant_id, "tenant resumed");
            }
            TenantEvent::Deleted { tenant_id } => {
                let n = self.suspend_tenant(tenant_id).await;
                self.directory.remove_tenant(tenant_id).await;
                self.quota.forget(tenant_id).await;
                self.agent_loop.resolver().forget_tenant(tenant_id);
                self.limiter.forget(tenant_id);
                tracing::info!(tenant = %tenant_id, cancelled_runs = n, "tenant deleted");
            }
            TenantEvent::LimitsChanged { tenant_id } => {
                if let Err(e) = self.quota.refresh_limits(tenant_id).await {
                    tracing::warn!(tenant = %tenant_id, error = %e, "cannot reload the tenant's quota");
                }
                self.limiter.refresh(tenant_id).await;
            }
            TenantEvent::AgentChanged { tenant_id, key } => {
                match self.directory.reload_agent(tenant_id, key).await {
                    // Deleted elsewhere (another process): stop its runs and
                    // remove what is left of its containers.
                    Ok(()) if self.directory.get_in(tenant_id, key).is_none() => {
                        let n = self.cancel_agent(tenant_id, key).await;
                        tracing::info!(tenant = %tenant_id, agent = %key, cancelled_runs = n, "agent no longer exists");
                    }
                    Ok(()) => {}
                    Err(e) => {
                        tracing::warn!(tenant = %tenant_id, agent = %key, error = %e, "cannot reload the agent");
                    }
                }
            }
        }
    }
}

fn disabled(agent: &AgentSpec) -> RunResult {
    RunResult::Internal(format!("agent {} is disabled", agent.id))
}

/// A started run's record and trace, closed by
/// `AgentRunner::finish_run_record`.
struct RunRecordHandle {
    run_id: RunId,
    tenant: TenantId,
    started: std::time::Instant,
    /// Whether the `runs` row was written (it is closed only then).
    recorded: bool,
    trace: Option<Arc<RunTrace>>,
}

/// `(channel_kind, conversation_key)` of a run's conversation.
fn target_parts(target: &ConversationTarget) -> (&str, &str) {
    match target {
        ConversationTarget::Continue {
            channel_kind,
            conversation_key,
        }
        | ConversationTarget::New {
            channel_kind,
            conversation_key,
        } => (channel_kind, conversation_key),
    }
}

/// What started a run: the schedule its conversation key names
/// (`schedule:<id>`), else a chat message for [`RunKind::Chat`], else
/// unknown.
fn run_trigger(kind: &RunKind, conversation_key: &str) -> (TriggerKind, Option<ScheduleId>) {
    if let Some(id) = conversation_key
        .strip_prefix(SCHEDULE_KEY_PREFIX)
        .and_then(|raw| raw.parse().ok())
    {
        return (TriggerKind::Schedule, Some(ScheduleId(id)));
    }
    match kind {
        RunKind::Chat(_) => (TriggerKind::Message, None),
        RunKind::Scheduled => (TriggerKind::Unknown, None),
    }
}

/// The stable result string of a run's record (D2). Platform-side
/// failures ([`RunResult::Internal`]) carry error text and have no kind of
/// their own: `unknown`.
pub fn result_kind(result: &RunResult) -> RunResultKind {
    match result {
        RunResult::Reply { .. } => RunResultKind::Reply,
        RunResult::EmptyReply => RunResultKind::Empty,
        RunResult::Refused { .. } => RunResultKind::Refused,
        RunResult::StepLimit { .. } => RunResultKind::StepLimit,
        RunResult::ProviderError(_) => RunResultKind::ProviderError,
        RunResult::SandboxUnavailable(_) => RunResultKind::SandboxUnavailable,
        RunResult::TimedOut => RunResultKind::TimedOut,
        RunResult::Cancelled => RunResultKind::Cancelled,
        RunResult::Stopped => RunResultKind::Stopped,
        RunResult::QuotaExhausted { .. } => RunResultKind::QuotaExhausted,
        RunResult::ModelUnavailable { .. } => RunResultKind::ModelUnavailable,
        RunResult::Internal(_) => RunResultKind::Unknown,
    }
}

/// `effort` as written to `run_start` (its lowercase config name).
fn effort_str(effort: agents_core::agent::Effort) -> Option<String> {
    serde_json::to_value(effort)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
}

/// Cancelling runs is followed by removing every container left of the agent
/// or tenant (selected by its tenant-id / agent-key labels): a container a
/// crashed process or an engine that was slow to create it left behind would
/// otherwise outlive the deletion (gvisor-sandbox design D4).
#[async_trait]
impl RunCanceller for AgentRunner {
    async fn cancel_agent(&self, tenant: TenantId, key: AgentKey) -> usize {
        let n = self
            .registry
            .cancel_where(|run| run.tenant == tenant && run.key == key)
            .await;
        match self.sandbox.remove_by_agent(tenant, key).await {
            Ok(0) => {}
            Ok(removed) => {
                tracing::info!(%tenant, agent = %key, removed, "removed leftover containers of the agent")
            }
            Err(e) => {
                tracing::warn!(%tenant, agent = %key, error = %e, "cannot remove leftover containers of the agent")
            }
        }
        n
    }

    async fn cancel_tenant(&self, tenant: TenantId) -> usize {
        let n = self.registry.cancel_where(|run| run.tenant == tenant).await;
        match self.sandbox.remove_by_tenant(tenant).await {
            Ok(0) => {}
            Ok(removed) => {
                tracing::info!(%tenant, removed, "removed leftover containers of the tenant")
            }
            Err(e) => {
                tracing::warn!(%tenant, error = %e, "cannot remove leftover containers of the tenant")
            }
        }
        n
    }
}

#[async_trait]
impl ScheduledRunner for AgentRunner {
    async fn run(&self, agent: &AgentSpec, schedule: &Schedule) -> ScheduledRun {
        let target = ConversationTarget::New {
            channel_kind: schedule.channel_kind.clone(),
            conversation_key: format!("{SCHEDULE_KEY_PREFIX}{}", schedule.id),
        };
        let outcome = self
            .run_as(
                agent,
                target,
                schedule.prompt.clone(),
                MessageContext::default(),
                RunKind::Scheduled,
            )
            .await;
        let timeout = self.agent_loop.limits().run_timeout;
        let succeeded = outcome.result.is_success();
        ScheduledRun {
            succeeded,
            text: messages::outcome_text(&outcome, timeout),
            detail: if succeeded {
                String::new()
            } else {
                messages::failure_detail(&outcome.result)
            },
            conversation: outcome.conversation_id,
        }
    }

    async fn delivered(
        &self,
        agent: &AgentSpec,
        run: &ScheduledRun,
        conversation: &ConversationRef,
    ) {
        let Some(id) = run.conversation else {
            return;
        };
        let moved = match self.store.tenant(agent.tenant_id).agent(agent.key).await {
            Ok(store) => {
                store
                    .move_conversation(id, &conversation.conversation_key)
                    .await
            }
            Err(e) => Err(e),
        };
        match moved {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(agent = %agent.id, conversation = %id, "scheduled run conversation is no longer active")
            }
            Err(e) => {
                tracing::warn!(agent = %agent.id, conversation = %id, error = %e, "cannot continue the scheduled run's conversation in its result thread")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: &str) -> ConversationKey {
        (
            agents_core::TenantId::from_u128(1),
            AgentKey::derive(
                agents_core::TenantId::from_u128(1),
                &agents_core::AgentId::new("a").unwrap(),
            ),
            "discord".into(),
            k.into(),
        )
    }

    #[tokio::test]
    async fn keyed_locks_serialize_one_key_only() {
        let locks = Arc::new(KeyedLocks::default());
        let held = locks.acquire(key("1")).await;
        // Another key is free.
        let other = tokio::time::timeout(Duration::from_millis(100), locks.acquire(key("2"))).await;
        assert!(other.is_ok());
        // The same key waits until released.
        let waiting = {
            let locks = locks.clone();
            tokio::spawn(async move {
                let _g = locks.acquire(key("1")).await;
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        drop(held);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
        drop(other);
        // Entries are dropped once unused.
        let _ = locks.acquire(key("3")).await;
        assert!(locks.locks.lock().unwrap().len() <= 1);
    }

    #[tokio::test]
    async fn same_conversation_key_of_two_tenants_does_not_serialize() {
        let locks = KeyedLocks::default();
        let slug = agents_core::AgentId::new("assistant").unwrap();
        let (a, b) = (TenantId::random(), TenantId::random());
        let ka = (a, AgentKey::derive(a, &slug), "discord".into(), "c".into());
        let kb = (b, AgentKey::derive(b, &slug), "discord".into(), "c".into());
        let _held = locks.acquire(ka).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), locks.acquire(kb))
                .await
                .is_ok()
        );
    }
}
