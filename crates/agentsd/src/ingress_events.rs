//! Tenant changes reaching the ingress' bots (inbound-ingress-split D8).
//!
//! The console and the operator CLI write every bot-relevant change (bot
//! registered or removed, suspension, deletion, allowed guilds, shared
//! guild claims) to `tenant_events`. [`IngressEvents`] reads that log with
//! a cursor of its own, every [`POLL_INTERVAL`], maps each row through
//! [`supervisor_event`] and hands it to the bot supervisor. The cursor
//! starts at the newest row present when the ingress starts: the
//! supervisor's start-up already reflects earlier changes.
//!
//! As a backstop for a change that was never logged, a full reconcile
//! ([`IngressReconcile`]) runs every [`RECONCILE_INTERVAL`].
//!
//! Only ids and kinds are logged.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use agents_channel_discord::{BotSupervisor, SupervisorEvent};
use agents_store::{Store, StoreError};
use agents_tenancy::TenantEvent;
use async_trait::async_trait;
use tokio::sync::Mutex;
use tokio::time::{Instant, MissedTickBehavior};

use crate::events::supervisor_event;

/// How often `tenant_events` is read.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How often the full reconcile runs.
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Rows read per query; a backlog is drained in several queries.
const POLL_BATCH: u32 = 100;

/// Receives the supervisor events (the ingress' [`BotSupervisor`]).
pub trait SupervisorTarget: Send + Sync {
    fn notify(&self, event: SupervisorEvent);
}

impl SupervisorTarget for BotSupervisor {
    fn notify(&self, event: SupervisorEvent) {
        BotSupervisor::notify(self, event);
    }
}

/// The periodic full reconcile: re-read the tenants with bots, their
/// states and the shared guild claims, and connect, disconnect or update
/// commands where the running connections differ.
#[async_trait]
pub trait IngressReconcile: Send + Sync {
    async fn reconcile(&self);
}

#[async_trait]
impl IngressReconcile for BotSupervisor {
    async fn reconcile(&self) {
        BotSupervisor::reconcile(self).await;
    }
}

/// Polls `tenant_events` for the ingress.
pub struct IngressEvents {
    store: Store,
    target: Arc<dyn SupervisorTarget>,
    reconcile: Option<Arc<dyn IngressReconcile>>,
    poll_interval: Duration,
    reconcile_interval: Duration,
    /// Id of the last row handled. Also serializes polls.
    cursor: Mutex<i64>,
}

impl IngressEvents {
    /// Starts after the newest row present now.
    pub async fn start(
        store: Store,
        target: Arc<dyn SupervisorTarget>,
    ) -> Result<Self, StoreError> {
        let cursor = store.operator().latest_event_id().await?;
        Ok(Self::new(store, target, cursor))
    }

    /// Starts after the row `cursor`.
    pub fn new(store: Store, target: Arc<dyn SupervisorTarget>, cursor: i64) -> Self {
        Self {
            store,
            target,
            reconcile: None,
            poll_interval: POLL_INTERVAL,
            reconcile_interval: RECONCILE_INTERVAL,
            cursor: Mutex::new(cursor),
        }
    }

    /// Runs `reconcile` every reconcile interval.
    pub fn with_reconcile(mut self, reconcile: Arc<dyn IngressReconcile>) -> Self {
        self.reconcile = Some(reconcile);
        self
    }

    /// Custom periods (tests).
    pub fn with_intervals(mut self, poll: Duration, reconcile: Duration) -> Self {
        self.poll_interval = poll;
        self.reconcile_interval = reconcile;
        self
    }

    /// Id of the last row handled.
    pub async fn cursor(&self) -> i64 {
        *self.cursor.lock().await
    }

    /// Hands every row after the cursor to the supervisor, oldest first.
    /// Returns how many rows were read.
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
                if let Some(event) = TenantEvent::from_store(&stored).and_then(supervisor_event) {
                    tracing::info!(event_id = stored.id, tenant = %stored.tenant_id, kind = stored.kind.as_str(), "bots updated for a tenant change");
                    self.target.notify(event);
                }
            }
            if n < POLL_BATCH as usize {
                return Ok(read);
            }
        }
    }

    /// Polls and reconciles until `shutdown` resolves. Failures are logged
    /// and retried on the next tick.
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        let mut poll = tokio::time::interval(self.poll_interval);
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut reconcile = tokio::time::interval_at(
            Instant::now() + self.reconcile_interval,
            self.reconcile_interval,
        );
        reconcile.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => return,
                _ = poll.tick() => {
                    if let Err(e) = self.poll_once().await {
                        tracing::warn!(error = %e, "ingress cannot read tenant events; retrying");
                    }
                }
                _ = reconcile.tick() => {
                    if let Some(r) = &self.reconcile {
                        r.reconcile().await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agents_core::TenantId;
    use agents_store::TenantEventKind;

    use super::*;

    #[derive(Default)]
    struct Recorder(StdMutex<Vec<SupervisorEvent>>);

    impl Recorder {
        fn events(&self) -> Vec<SupervisorEvent> {
            self.0.lock().unwrap().clone()
        }
    }

    impl SupervisorTarget for Recorder {
        fn notify(&self, event: SupervisorEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[derive(Default)]
    struct CountingReconcile(AtomicUsize);

    #[async_trait]
    impl IngressReconcile for CountingReconcile {
        async fn reconcile(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn store_with_tenant() -> (Store, TenantId) {
        let store = Store::open_in_memory().await.unwrap();
        let t = store
            .operator()
            .create_tenant("Acme", "owner-1")
            .await
            .unwrap()
            .id;
        (store, t)
    }

    async fn until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn earlier_events_are_not_replayed() {
        let (store, t) = store_with_tenant().await;
        store
            .operator()
            .append_event(t, TenantEventKind::Suspended)
            .await
            .unwrap();
        let rec = Arc::new(Recorder::default());
        let ingress = IngressEvents::start(store.clone(), rec.clone())
            .await
            .unwrap();
        assert_eq!(ingress.poll_once().await.unwrap(), 0);
        assert!(rec.events().is_empty());
    }

    #[tokio::test]
    async fn new_events_reach_the_supervisor_within_one_poll() {
        let (store, t) = store_with_tenant().await;
        let rec = Arc::new(Recorder::default());
        let ingress = IngressEvents::start(store.clone(), rec.clone())
            .await
            .unwrap()
            .with_intervals(Duration::from_millis(50), Duration::from_secs(3600));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(ingress.run(async {
            let _ = stop_rx.await;
        }));
        let ops = store.operator();
        ops.append_event(t, TenantEventKind::BotChanged)
            .await
            .unwrap();
        // Not a bot event: not delivered.
        ops.append_event(t, TenantEventKind::QuotaChanged)
            .await
            .unwrap();
        ops.append_event(t, TenantEventKind::GuildsChanged)
            .await
            .unwrap();
        ops.append_event(t, TenantEventKind::SharedGuildsChanged)
            .await
            .unwrap();
        ops.append_event(t, TenantEventKind::Suspended)
            .await
            .unwrap();
        until("events delivered", || rec.events().len() == 4).await;
        stop_tx.send(()).unwrap();
        task.await.unwrap();
        assert_eq!(
            rec.events(),
            [
                SupervisorEvent::BotChanged(t),
                SupervisorEvent::GuildsChanged(t),
                SupervisorEvent::SharedGuildsChanged(t),
                SupervisorEvent::Suspended(t),
            ]
        );
    }

    #[tokio::test]
    async fn a_backlog_is_drained_in_one_poll() {
        let (store, t) = store_with_tenant().await;
        let rec = Arc::new(Recorder::default());
        let ingress = IngressEvents::start(store.clone(), rec.clone())
            .await
            .unwrap();
        for _ in 0..(POLL_BATCH + 5) {
            store
                .operator()
                .append_event(t, TenantEventKind::GuildsChanged)
                .await
                .unwrap();
        }
        assert_eq!(ingress.poll_once().await.unwrap(), POLL_BATCH as usize + 5);
        assert_eq!(rec.events().len(), POLL_BATCH as usize + 5);
        assert_eq!(
            ingress.cursor().await,
            store.operator().latest_event_id().await.unwrap()
        );
        assert_eq!(ingress.poll_once().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn the_reconcile_runs_on_its_interval() {
        let (store, _) = store_with_tenant().await;
        let rec = Arc::new(Recorder::default());
        let reconcile = Arc::new(CountingReconcile::default());
        let ingress = IngressEvents::start(store, rec)
            .await
            .unwrap()
            .with_reconcile(reconcile.clone())
            .with_intervals(Duration::from_millis(20), Duration::from_millis(60));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(ingress.run(async {
            let _ = stop_rx.await;
        }));
        // Not at start: the supervisor's start-up already reconciled.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(reconcile.0.load(Ordering::SeqCst), 0);
        until("reconciled twice", || {
            reconcile.0.load(Ordering::SeqCst) >= 2
        })
        .await;
        stop_tx.send(()).unwrap();
        task.await.unwrap();
    }
}
