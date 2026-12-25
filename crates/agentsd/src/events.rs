//! Tenant changes reaching the running components (multi-tenancy design
//! D5, D6, D8).
//!
//! Two sources feed the [`TenantEventHub`]:
//!
//! - the web console, in-process: it is the console's [`TenantEventSink`],
//!   so bot, guild, agent and deletion changes apply at once;
//! - the `tenant_events` table, polled every [`POLL_INTERVAL`]: changes made
//!   by the operator CLI (`agentsd tenant suspend | resume | set-quota |
//!   set-concurrency`) or by another process. The hub keeps the id of the
//!   last event it handled, so every row is dispatched exactly once; it
//!   starts at the newest row present when the daemon starts (earlier
//!   changes are already reflected in the state loaded at startup).
//!
//! Each event goes to the bot supervisor (connect / disconnect / commands)
//! and to the runner, which applies it to itself, the agent directory, the
//! quota tracker and the run limiter. Handlers are idempotent: a workspace
//! deleted in the console is dispatched in-process and again when its
//! logged `deleted` row is polled, which changes nothing the second time.
//!
//! Where the bots run depends on `[ingress] mode` (inbound-ingress-split
//! D1, D8):
//!
//! - embedded: the supervisor is in this process; the hub notifies it
//!   in-process ([`TenantEventHub::new`] with `Some(bots)`);
//! - external: the supervisor runs in `agentsd ingress`, which reads
//!   `tenant_events` itself. The hub is runner-only
//!   ([`TenantEventHub::runner_only`]) and, as the console's sink, writes
//!   every console change to `tenant_events` ([`StoreEventSink`]) before
//!   applying it to the runner.
//!
//! The worker's outbound Discord clients and cached tenant states
//! ([`OutboundCaches`]: `DiscordApis`, `DiscordDispatch`) are invalidated on
//! every bot-relevant event, in both modes.
//!
//! A deleted tenant's LINE groups lose their claims with the tenant's
//! data; the LINE side is woken right away ([`TenantEventHub::with_line`])
//! to leave those groups instead of waiting for its periodic pass.
//!
//! Only ids are logged.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use agents_channel_discord::{BotSupervisor, SupervisorEvent};
use agents_channel_line::LineService;
use agents_core::TenantId;
use agents_store::{Store, StoreError};
use agents_tenancy::TenantEvent;
use agents_web::console::{ConsoleEvent, StoreEventSink, TenantEventSink};
use async_trait::async_trait;
use tokio::sync::Mutex;
use tokio::time::MissedTickBehavior;

use crate::runner::AgentRunner;

/// How often the `tenant_events` table is polled.
pub const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Rows read per query; a backlog is drained in several queries.
const POLL_BATCH: u32 = 100;

/// The supervisor event for a runtime tenant event, if bots care about it.
pub fn supervisor_event(event: TenantEvent) -> Option<SupervisorEvent> {
    match event {
        TenantEvent::BotChanged { tenant_id } => Some(SupervisorEvent::BotChanged(tenant_id)),
        TenantEvent::Suspended { tenant_id } => Some(SupervisorEvent::Suspended(tenant_id)),
        TenantEvent::Resumed { tenant_id } => Some(SupervisorEvent::Resumed(tenant_id)),
        TenantEvent::Deleted { tenant_id } => Some(SupervisorEvent::Deleted(tenant_id)),
        TenantEvent::GuildsChanged { tenant_id } => Some(SupervisorEvent::GuildsChanged(tenant_id)),
        TenantEvent::SharedGuildsChanged { tenant_id } => {
            Some(SupervisorEvent::SharedGuildsChanged(tenant_id))
        }
        TenantEvent::LimitsChanged { .. } | TenantEvent::AgentChanged { .. } => None,
    }
}

/// What the worker caches per tenant for Discord (its REST client, its
/// connection state): dropped when the tenant's bot, status or guilds
/// change.
#[async_trait]
pub trait OutboundCaches: Send + Sync {
    async fn invalidate(&self, tenant: TenantId);
}

/// Dispatches tenant events to the bot supervisor and the runner.
pub struct TenantEventHub {
    store: Store,
    runner: Arc<AgentRunner>,
    bots: Option<BotSupervisor>,
    /// Woken when a tenant is deleted (its groups are left).
    line: Option<Arc<LineService>>,
    /// Invalidated on bot-relevant events.
    caches: Option<Arc<dyn OutboundCaches>>,
    /// Set in external mode: console changes are written to
    /// `tenant_events` for the ingress.
    console_log: Option<StoreEventSink>,
    /// Id of the last `tenant_events` row handled. Also serializes polls.
    cursor: Mutex<i64>,
}

impl TenantEventHub {
    /// `cursor`: the id of the newest event already reflected in the
    /// loaded state (see [`agents_store::OperatorStore::latest_event_id`]).
    pub fn new(
        store: Store,
        runner: Arc<AgentRunner>,
        bots: Option<BotSupervisor>,
        cursor: i64,
    ) -> Self {
        Self {
            store,
            runner,
            bots,
            line: None,
            caches: None,
            console_log: None,
            cursor: Mutex::new(cursor),
        }
    }

    /// The hub of a worker whose bots run in the external ingress: no
    /// supervisor here; console changes are written to `tenant_events`
    /// (which the ingress polls) and applied to the runner.
    pub fn runner_only(store: Store, runner: Arc<AgentRunner>, cursor: i64) -> Self {
        let mut hub = Self::new(store.clone(), runner, None, cursor);
        hub.console_log = Some(StoreEventSink::new(store));
        hub
    }

    /// Whether a bot supervisor runs in this process.
    pub fn has_bots(&self) -> bool {
        self.bots.is_some()
    }

    /// Wakes `line`'s departure pass whenever a tenant is deleted.
    pub fn with_line(mut self, line: Option<Arc<LineService>>) -> Self {
        self.line = line;
        self
    }

    /// Invalidates `caches` on every bot-relevant event.
    pub fn with_outbound(mut self, caches: Arc<dyn OutboundCaches>) -> Self {
        self.caches = Some(caches);
        self
    }

    /// Id of the last polled event handled.
    pub async fn cursor(&self) -> i64 {
        *self.cursor.lock().await
    }

    /// Applies `event`. Bots go first, so a suspended tenant's bot goes
    /// offline without waiting for its runs to wind down.
    pub async fn dispatch(&self, event: TenantEvent) {
        if let Some(e) = supervisor_event(event) {
            if let Some(bots) = &self.bots {
                bots.notify(e);
            }
            if let Some(caches) = &self.caches {
                caches.invalidate(event.tenant_id()).await;
            }
        }
        self.runner.handle_tenant_event(event).await;
        // The deletion removed the tenant's group claims (each recorded as a
        // departure): leave those groups now.
        if let (TenantEvent::Deleted { .. }, Some(line)) = (event, &self.line) {
            line.wake_departures();
        }
    }

    /// Applies a change made in the web console.
    pub async fn dispatch_console(&self, event: ConsoleEvent) {
        match event {
            ConsoleEvent::Tenant(e) => self.dispatch(e).await,
            ConsoleEvent::GuildsChanged(tenant) => {
                if let Some(bots) = &self.bots {
                    bots.notify(SupervisorEvent::GuildsChanged(tenant));
                }
                self.invalidate(tenant).await;
            }
            ConsoleEvent::SharedGuildsChanged(tenant) => {
                if let Some(bots) = &self.bots {
                    bots.notify(SupervisorEvent::SharedGuildsChanged(tenant));
                }
                self.invalidate(tenant).await;
            }
        }
    }

    async fn invalidate(&self, tenant: TenantId) {
        if let Some(caches) = &self.caches {
            caches.invalidate(tenant).await;
        }
    }

    /// Dispatches every `tenant_events` row after the cursor, oldest first,
    /// and advances the cursor past each. Returns how many rows were read.
    pub async fn poll_once(&self) -> Result<usize, StoreError> {
        let mut cursor = self.cursor.lock().await;
        let mut read = 0;
        loop {
            let events = self
                .store
                .operator()
                .events_after(*cursor, POLL_BATCH)
                .await?;
            let n = events.len();
            for stored in events {
                *cursor = stored.id;
                read += 1;
                if let Some(event) = TenantEvent::from_store(&stored) {
                    tracing::info!(event_id = stored.id, tenant = %stored.tenant_id, kind = stored.kind.as_str(), "tenant event");
                    self.dispatch(event).await;
                }
            }
            if n < POLL_BATCH as usize {
                return Ok(read);
            }
        }
    }

    /// Polls every [`POLL_INTERVAL`] until `shutdown` resolves. Failures are
    /// logged and retried on the next tick.
    pub async fn run_poller(self: Arc<Self>, shutdown: impl Future<Output = ()>) {
        self.run_poller_every(POLL_INTERVAL, shutdown).await;
    }

    /// [`TenantEventHub::run_poller`] with a custom period (tests).
    pub async fn run_poller_every(
        self: Arc<Self>,
        period: Duration,
        shutdown: impl Future<Output = ()>,
    ) {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => return,
                _ = interval.tick() => {
                    if let Err(e) = self.poll_once().await {
                        tracing::warn!(error = %e, "cannot read tenant events; retrying");
                    }
                }
            }
        }
    }
}

#[async_trait]
impl TenantEventSink for TenantEventHub {
    async fn emit(&self, event: ConsoleEvent) -> Result<(), StoreError> {
        // Logged first: when the write fails, the console reports the error
        // and nothing was applied.
        if let Some(log) = &self.console_log {
            log.emit(event).await?;
        }
        self.dispatch_console(event).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_agent_loop::testing::FakeProvider;
    use agents_agent_loop::{AgentLoop, LoopLimits, Pricing};
    use agents_core::ResourceLimits;
    use agents_core::testing_tool_sandbox::FakeToolSandbox;
    use agents_core::{AgentKey, TenantId};
    use agents_store::TenantEventKind;
    use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
    use tokio::sync::watch;

    use crate::runner::RunnerDeps;

    struct Rig {
        _dir: tempfile::TempDir,
        store: Store,
        runner: Arc<AgentRunner>,
        tenant: TenantId,
        _shutdown: watch::Sender<bool>,
    }

    async fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let tenant = store
            .operator()
            .create_tenant("Acme", "owner-1")
            .await
            .unwrap()
            .id;
        let directory = Arc::new(
            AgentDirectory::load(
                store.clone(),
                DirectoryConfig {
                    data_dir: dir.path().to_path_buf(),
                    default_resources: ResourceLimits {
                        cpus: 0.5,
                        memory_mb: 256,
                        pids: 64,
                    },
                },
            )
            .await
            .unwrap(),
        );
        let (shutdown, shutdown_rx) = watch::channel(false);
        let runner = AgentRunner::new(RunnerDeps {
            agent_loop: AgentLoop::new(
                Arc::new(FakeProvider::new()),
                store.clone(),
                Pricing::new(vec![]),
                LoopLimits::default(),
            ),
            store: store.clone(),
            directory,
            quota: Arc::new(QuotaTracker::new(store.clone(), 50_000_000)),
            limiter: Arc::new(RunLimiter::new(store.clone(), 10, 10)),
            sandbox: Arc::new(FakeToolSandbox::default()),
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
            image_generation: None,
            sandbox_tools: vec![],
            shutdown: shutdown_rx,
        });
        Rig {
            _dir: dir,
            store,
            runner,
            tenant,
            _shutdown: shutdown,
        }
    }

    async fn kinds_after(store: &Store, cursor: i64) -> Vec<TenantEventKind> {
        store
            .operator()
            .events_after(cursor, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    /// External mode: no supervisor in the worker; console changes reach
    /// the ingress through `tenant_events`.
    #[tokio::test]
    async fn a_runner_only_hub_writes_console_changes_to_the_log() {
        let r = rig().await;
        let t = r.tenant;
        let start = r.store.operator().latest_event_id().await.unwrap();
        let hub = TenantEventHub::runner_only(r.store.clone(), r.runner.clone(), start);
        assert!(!hub.has_bots());
        hub.emit(ConsoleEvent::Tenant(TenantEvent::BotChanged {
            tenant_id: t,
        }))
        .await
        .unwrap();
        hub.emit(ConsoleEvent::GuildsChanged(t)).await.unwrap();
        hub.emit(ConsoleEvent::SharedGuildsChanged(t))
            .await
            .unwrap();
        hub.emit(ConsoleEvent::Tenant(TenantEvent::AgentChanged {
            tenant_id: t,
            key: AgentKey::random(),
        }))
        .await
        .unwrap();
        assert_eq!(
            kinds_after(&r.store, start).await,
            [
                TenantEventKind::BotChanged,
                TenantEventKind::GuildsChanged,
                TenantEventKind::SharedGuildsChanged,
            ]
        );
        // Its own poll reads them back and applies them to the runner only.
        assert_eq!(hub.poll_once().await.unwrap(), 3);
    }

    /// Embedded mode keeps the in-process path: nothing is written.
    #[tokio::test]
    async fn an_in_process_hub_does_not_write_console_changes() {
        let r = rig().await;
        let t = r.tenant;
        let start = r.store.operator().latest_event_id().await.unwrap();
        let hub = TenantEventHub::new(r.store.clone(), r.runner.clone(), None, start);
        hub.emit(ConsoleEvent::GuildsChanged(t)).await.unwrap();
        hub.emit(ConsoleEvent::Tenant(TenantEvent::BotChanged {
            tenant_id: t,
        }))
        .await
        .unwrap();
        assert!(kinds_after(&r.store, start).await.is_empty());
    }

    /// Operator changes logged by another process reach a runner-only hub.
    #[tokio::test]
    async fn a_runner_only_hub_applies_polled_events() {
        let r = rig().await;
        let t = r.tenant;
        let start = r.store.operator().latest_event_id().await.unwrap();
        let hub = TenantEventHub::runner_only(r.store.clone(), r.runner.clone(), start);
        r.store
            .operator()
            .append_event(t, TenantEventKind::Suspended)
            .await
            .unwrap();
        assert_eq!(hub.poll_once().await.unwrap(), 1);
        assert_eq!(
            hub.cursor().await,
            r.store.operator().latest_event_id().await.unwrap()
        );
    }

    #[derive(Default)]
    struct Invalidated(std::sync::Mutex<Vec<TenantId>>);

    #[async_trait]
    impl OutboundCaches for Invalidated {
        async fn invalidate(&self, tenant: TenantId) {
            self.0.lock().unwrap().push(tenant);
        }
    }

    /// The worker's Discord caches are dropped on bot, status and guild
    /// changes from the console and from the log, not on other changes.
    #[tokio::test]
    async fn bot_relevant_events_invalidate_the_outbound_caches() {
        let r = rig().await;
        let t = r.tenant;
        let start = r.store.operator().latest_event_id().await.unwrap();
        let caches = Arc::new(Invalidated::default());
        let hub = TenantEventHub::runner_only(r.store.clone(), r.runner.clone(), start)
            .with_outbound(caches.clone());
        hub.emit(ConsoleEvent::Tenant(TenantEvent::BotChanged {
            tenant_id: t,
        }))
        .await
        .unwrap();
        hub.emit(ConsoleEvent::SharedGuildsChanged(t))
            .await
            .unwrap();
        hub.emit(ConsoleEvent::Tenant(TenantEvent::AgentChanged {
            tenant_id: t,
            key: AgentKey::random(),
        }))
        .await
        .unwrap();
        assert_eq!(caches.0.lock().unwrap().len(), 2);
        let other = r
            .store
            .operator()
            .create_tenant("Other", "owner-2")
            .await
            .unwrap()
            .id;
        // Read back: the two console rows, a suspension by the CLI and a
        // quota change (not bot-relevant).
        r.store
            .operator()
            .append_event(other, TenantEventKind::Suspended)
            .await
            .unwrap();
        r.store
            .operator()
            .append_event(other, TenantEventKind::QuotaChanged)
            .await
            .unwrap();
        hub.poll_once().await.unwrap();
        let seen = caches.0.lock().unwrap().clone();
        assert_eq!(seen.len(), 5, "{seen:?}");
        assert_eq!(seen.iter().filter(|x| **x == other).count(), 1);
    }

    #[test]
    fn only_bot_relevant_events_reach_the_supervisor() {
        let t = TenantId::random();
        assert_eq!(
            supervisor_event(TenantEvent::Suspended { tenant_id: t }),
            Some(SupervisorEvent::Suspended(t))
        );
        assert_eq!(
            supervisor_event(TenantEvent::Resumed { tenant_id: t }),
            Some(SupervisorEvent::Resumed(t))
        );
        assert_eq!(
            supervisor_event(TenantEvent::Deleted { tenant_id: t }),
            Some(SupervisorEvent::Deleted(t))
        );
        assert_eq!(
            supervisor_event(TenantEvent::BotChanged { tenant_id: t }),
            Some(SupervisorEvent::BotChanged(t))
        );
        assert_eq!(
            supervisor_event(TenantEvent::GuildsChanged { tenant_id: t }),
            Some(SupervisorEvent::GuildsChanged(t))
        );
        assert_eq!(
            supervisor_event(TenantEvent::SharedGuildsChanged { tenant_id: t }),
            Some(SupervisorEvent::SharedGuildsChanged(t))
        );
        assert_eq!(
            supervisor_event(TenantEvent::LimitsChanged { tenant_id: t }),
            None
        );
        assert_eq!(
            supervisor_event(TenantEvent::AgentChanged {
                tenant_id: t,
                key: AgentKey::random()
            }),
            None
        );
    }
}
