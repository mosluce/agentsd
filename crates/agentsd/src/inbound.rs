//! The worker's consumer of the inbound queue (inbound-ingress-split D3-D5).
//!
//! [`InboundConsumer`] claims saved events from `inbound_events` and hands
//! each to the [`InboundDispatch`] of its source on a task of its own.
//! Ordering per chat comes from the claim rule (one `claimed` event per
//! `chat_key`); events of different chats run concurrently, at most
//! `dispatch_concurrency` at a time. Once a dispatch returns, its event is
//! finished (`done` / `skipped`) and its payload cleared.
//!
//! Delivery is at most once: an event whose dispatch panicked is not
//! finished nor renewed, so its lease runs out and the next sweep marks it
//! `skipped`; it is never dispatched again. The leases of events still in
//! flight are renewed periodically, so a slow dispatch keeps its claim.
//!
//! Housekeeping: at start and once a minute, expired leases are skipped and
//! pending events older than the replay age are skipped (Discord
//! interactions with their own, smaller age), and every dispatcher's
//! [`InboundDispatch::sweep`] runs; at start and once a day finished
//! records past retention are pruned.
//!
//! Only ids, kinds, counts and times are logged, never payloads.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use agents_core::config::Config;
use agents_core::inbound::{DispatchOutcome, InboundDispatch, InboundEvent};
use agents_store::{
    ClaimedInboundEvent, InboundOutcome, InboundSource, SkippedInboundEvents, Store, StoreError,
};
use chrono::Utc;
use tokio::sync::{Notify, watch};
use tokio::task::{Id as TaskId, JoinSet};
use tokio::time::{Instant, MissedTickBehavior};

/// Id prefix of saved Discord interactions; they have their own replay age.
pub const INTERACTION_ID_PREFIX: &str = "discord:ix:";
/// Lease of a claimed event.
pub const LEASE: Duration = Duration::from_secs(60);
/// How often the leases of in-flight events are renewed.
pub const RENEW_INTERVAL: Duration = Duration::from_secs(20);
/// How often expired leases and too-old events are swept.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// How often finished records are pruned.
pub const PRUNE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Timing and limits of the consumer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerSettings {
    /// Queue polling period (`[ingress] poll_interval_ms`).
    pub poll_interval: Duration,
    /// Dispatches in flight at most (`[ingress] dispatch_concurrency`).
    pub dispatch_concurrency: usize,
    /// Pending events received longer ago are skipped.
    pub replay_max_age: Duration,
    /// The same for Discord interactions (ids `discord:ix:`).
    pub interaction_replay_max_age: Duration,
    /// Finished records are deleted after this long.
    pub retention: Duration,
    pub lease: Duration,
    pub renew_interval: Duration,
    pub sweep_interval: Duration,
    pub prune_interval: Duration,
}

impl ConsumerSettings {
    /// The settings of `config` (`[ingress]` with its `[line]` fallbacks).
    pub fn from_config(config: &Config) -> Self {
        Self {
            poll_interval: Duration::from_millis(config.ingress.poll_interval_ms),
            dispatch_concurrency: config.ingress.dispatch_concurrency,
            replay_max_age: Duration::from_secs(config.inbound_replay_max_age_secs()),
            interaction_replay_max_age: Duration::from_secs(
                config.interaction_replay_max_age_secs(),
            ),
            retention: Duration::from_secs(
                u64::from(config.inbound_event_retention_days()) * 24 * 60 * 60,
            ),
            lease: LEASE,
            renew_interval: RENEW_INTERVAL,
            sweep_interval: SWEEP_INTERVAL,
            prune_interval: PRUNE_INTERVAL,
        }
    }
}

/// One dispatch in flight.
struct InFlight {
    id: String,
    kind: String,
    source: InboundSource,
}

/// Claims inbound events and dispatches them (design D5).
pub struct InboundConsumer {
    store: Store,
    worker: String,
    dispatchers: HashMap<InboundSource, Arc<dyn InboundDispatch>>,
    wake: Option<Arc<Notify>>,
    settings: ConsumerSettings,
}

fn chrono_duration(d: Duration) -> chrono::Duration {
    chrono::Duration::from_std(d).unwrap_or(chrono::Duration::MAX)
}

impl InboundConsumer {
    /// `worker`: this process' instance id (recorded as `claimed_by`).
    /// `wake`: notified by an in-process ingress after it saved an event
    /// (embedded mode); without it the queue is only polled.
    pub fn new(
        store: Store,
        worker: impl Into<String>,
        dispatchers: HashMap<InboundSource, Arc<dyn InboundDispatch>>,
        wake: Option<Arc<Notify>>,
        settings: ConsumerSettings,
    ) -> Self {
        Self {
            store,
            worker: worker.into(),
            dispatchers,
            wake,
            settings,
        }
    }

    /// Runs until `stop` turns `true` (or its sender is dropped): then stops
    /// claiming, waits for the dispatches in flight to finish and returns.
    /// Unclaimed events stay `pending` for the next worker.
    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        if *stop.borrow_and_update() {
            return;
        }
        self.sweep_queue().await;
        self.prune().await;
        let concurrency = self.settings.dispatch_concurrency.max(1);
        let mut in_flight: JoinSet<DispatchOutcome> = JoinSet::new();
        let mut running: HashMap<TaskId, InFlight> = HashMap::new();
        let mut poll = tokio::time::interval(self.settings.poll_interval);
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut renew = every(self.settings.renew_interval);
        let mut sweep = every(self.settings.sweep_interval);
        let mut prune = every(self.settings.prune_interval);
        let wake = self.wake.clone().unwrap_or_else(|| Arc::new(Notify::new()));
        loop {
            // Claim while there is room; an empty queue or an error waits for
            // the next tick or wake-up.
            while in_flight.len() < concurrency {
                match self.claim().await {
                    Ok(Some(event)) => self.spawn(event, &mut in_flight, &mut running),
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!(error = %e, "cannot claim inbound events; retrying");
                        break;
                    }
                }
            }
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow_and_update() {
                        break;
                    }
                }
                Some(joined) = in_flight.join_next_with_id(), if !in_flight.is_empty() => {
                    self.finished(joined, &mut running).await;
                }
                () = wake.notified() => {}
                _ = poll.tick() => {}
                _ = renew.tick() => self.renew(&running).await,
                _ = sweep.tick() => self.sweep().await,
                _ = prune.tick() => self.prune().await,
            }
        }
        if !in_flight.is_empty() {
            tracing::info!(
                in_flight = in_flight.len(),
                "inbound consumer stopping; waiting for dispatches in flight"
            );
        }
        while !in_flight.is_empty() {
            tokio::select! {
                Some(joined) = in_flight.join_next_with_id() => {
                    self.finished(joined, &mut running).await;
                }
                _ = renew.tick() => self.renew(&running).await,
            }
        }
        tracing::info!("inbound consumer stopped");
    }

    async fn claim(&self) -> Result<Option<ClaimedInboundEvent>, StoreError> {
        self.store
            .inbound_events()
            .claim_next(
                &self.worker,
                chrono_duration(self.settings.lease),
                Utc::now(),
            )
            .await
    }

    fn spawn(
        &self,
        claimed: ClaimedInboundEvent,
        in_flight: &mut JoinSet<DispatchOutcome>,
        running: &mut HashMap<TaskId, InFlight>,
    ) {
        let source = claimed.source;
        let event = InboundEvent {
            id: claimed.id,
            kind: claimed.kind,
            connection: claimed.connection,
            chat_key: claimed.chat_key,
            event_ts_ms: claimed.event_ts_ms,
            received_at: claimed.received_at,
            payload_v: claimed.payload_v,
            payload: claimed.payload,
        };
        let info = InFlight {
            id: event.id.clone(),
            kind: event.kind.clone(),
            source,
        };
        let dispatcher = self.dispatchers.get(&source).cloned();
        let handle = in_flight.spawn(async move {
            match dispatcher {
                Some(d) => d.dispatch(event).await,
                None => DispatchOutcome::Skipped("no_dispatcher"),
            }
        });
        running.insert(handle.id(), info);
    }

    /// Finishes the event of a dispatch task that ended.
    async fn finished(
        &self,
        joined: Result<(TaskId, DispatchOutcome), tokio::task::JoinError>,
        running: &mut HashMap<TaskId, InFlight>,
    ) {
        let (task, outcome) = match joined {
            Ok((task, outcome)) => (task, Ok(outcome)),
            Err(e) => (e.id(), Err(e)),
        };
        let Some(info) = running.remove(&task) else {
            return;
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(e) => {
                // Not finished nor renewed: the lease runs out and a sweep
                // marks the event skipped (at most once, design D3).
                tracing::warn!(
                    event_id = %info.id,
                    source = info.source.as_str(),
                    kind = %info.kind,
                    panicked = e.is_panic(),
                    "inbound dispatch failed; the event is skipped once its lease expires"
                );
                return;
            }
        };
        let (stored, class) = match outcome {
            DispatchOutcome::Done => (InboundOutcome::Done, "done"),
            DispatchOutcome::Skipped(reason) => (InboundOutcome::Skipped, reason),
        };
        if matches!(outcome, DispatchOutcome::Skipped(_)) {
            tracing::warn!(
                event_id = %info.id,
                source = info.source.as_str(),
                kind = %info.kind,
                outcome = class,
                "inbound event skipped"
            );
        } else {
            tracing::debug!(
                event_id = %info.id,
                source = info.source.as_str(),
                kind = %info.kind,
                outcome = class,
                "inbound event dispatched"
            );
        }
        match self
            .store
            .inbound_events()
            .finish(&info.id, &self.worker, stored, Utc::now())
            .await
        {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                event_id = %info.id,
                "inbound event was no longer claimed by this worker when its dispatch ended"
            ),
            Err(e) => tracing::warn!(
                event_id = %info.id,
                error = %e,
                "cannot finish inbound event; it is skipped once its lease expires"
            ),
        }
    }

    async fn renew(&self, running: &HashMap<TaskId, InFlight>) {
        if running.is_empty() {
            return;
        }
        let ids: Vec<String> = running.values().map(|f| f.id.clone()).collect();
        let until = Utc::now() + chrono_duration(self.settings.lease);
        if let Err(e) = self
            .store
            .inbound_events()
            .renew_leases(&ids, &self.worker, until)
            .await
        {
            tracing::warn!(error = %e, "cannot renew inbound event leases; retrying");
        }
    }

    /// The minute sweep: the queue, then each dispatcher's housekeeping.
    async fn sweep(&self) {
        self.sweep_queue().await;
        for (source, dispatcher) in &self.dispatchers {
            let dispatcher = dispatcher.clone();
            // A panic in a dispatcher's sweep must not end the consumer.
            if let Err(e) = tokio::spawn(async move { dispatcher.sweep().await }).await {
                tracing::warn!(
                    source = source.as_str(),
                    panicked = e.is_panic(),
                    "inbound dispatcher sweep failed"
                );
            }
        }
    }

    /// Skips expired leases and pending events past their replay age.
    async fn sweep_queue(&self) {
        let events = self.store.inbound_events();
        let now = Utc::now();
        match events.expire_leases(now).await {
            Ok(ids) if !ids.is_empty() => tracing::warn!(
                count = ids.len(),
                "inbound events skipped: their lease expired during dispatch"
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "cannot expire inbound event leases"),
        }
        let interactions = events
            .skip_older_than(
                now - chrono_duration(self.settings.interaction_replay_max_age),
                Some(INTERACTION_ID_PREFIX),
                now,
            )
            .await;
        let general = events
            .skip_older_than(
                now - chrono_duration(self.settings.replay_max_age),
                None,
                now,
            )
            .await;
        let mut skipped: Option<SkippedInboundEvents> = None;
        for result in [interactions, general] {
            match result {
                Ok(Some(s)) => {
                    skipped = Some(match skipped {
                        None => s,
                        Some(acc) => SkippedInboundEvents {
                            count: acc.count + s.count,
                            oldest_received_at: acc.oldest_received_at.min(s.oldest_received_at),
                            newest_received_at: acc.newest_received_at.max(s.newest_received_at),
                        },
                    });
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(error = %e, "cannot skip old inbound events"),
            }
        }
        if let Some(s) = skipped {
            tracing::warn!(
                count = s.count,
                oldest = %s.oldest_received_at,
                newest = %s.newest_received_at,
                replay_max_age_secs = self.settings.replay_max_age.as_secs(),
                interaction_replay_max_age_secs = self.settings.interaction_replay_max_age.as_secs(),
                "inbound events skipped: older than the replay age"
            );
        }
    }

    async fn prune(&self) {
        match self
            .store
            .inbound_events()
            .prune(chrono_duration(self.settings.retention))
            .await
        {
            Ok(p) if p.finished > 0 || p.expired_unfinished > 0 => tracing::info!(
                finished = p.finished,
                expired_unfinished = p.expired_unfinished,
                "pruned inbound event records"
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "cannot prune inbound event records"),
        }
    }
}

/// An interval whose first tick is one `period` from now.
fn every(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(Instant::now() + period, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agents_store::NewInboundEvent;
    use async_trait::async_trait;
    use sqlx::sqlite::SqlitePoolOptions;
    use tokio::sync::Semaphore;

    use super::*;

    /// Records dispatched ids and gates each dispatch on a semaphore permit
    /// (unbounded unless `gated`).
    struct FakeDispatch {
        seen: Mutex<Vec<String>>,
        active: AtomicUsize,
        max_active: AtomicUsize,
        gate: Semaphore,
        delay: Duration,
        panic_on: Option<String>,
        sweeps: AtomicUsize,
    }

    impl FakeDispatch {
        fn new() -> Arc<Self> {
            Self::with(Duration::ZERO, false, None)
        }

        fn with(delay: Duration, gated: bool, panic_on: Option<&str>) -> Arc<Self> {
            Arc::new(Self {
                seen: Mutex::new(Vec::new()),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                gate: Semaphore::new(if gated { 0 } else { Semaphore::MAX_PERMITS }),
                delay,
                panic_on: panic_on.map(str::to_owned),
                sweeps: AtomicUsize::new(0),
            })
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl InboundDispatch for FakeDispatch {
        async fn dispatch(&self, event: InboundEvent) -> DispatchOutcome {
            self.seen.lock().unwrap().push(event.id.clone());
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(now, Ordering::SeqCst);
            let permit = self.gate.acquire().await.unwrap();
            permit.forget();
            tokio::time::sleep(self.delay).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            if self.panic_on.as_deref() == Some(event.id.as_str()) {
                panic!("dispatch failed on purpose");
            }
            DispatchOutcome::Done
        }

        async fn sweep(&self) {
            self.sweeps.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn ev(id: &str, source: InboundSource, chat: &str) -> NewInboundEvent {
        NewInboundEvent {
            id: id.to_owned(),
            source,
            kind: "message".to_owned(),
            connection: "shared".to_owned(),
            chat_key: chat.to_owned(),
            event_ts_ms: 0,
            payload_v: 1,
            payload: "{}".to_owned(),
        }
    }

    fn settings() -> ConsumerSettings {
        ConsumerSettings {
            poll_interval: Duration::from_millis(20),
            dispatch_concurrency: 8,
            replay_max_age: Duration::from_secs(1800),
            interaction_replay_max_age: Duration::from_secs(840),
            retention: Duration::from_secs(7 * 24 * 3600),
            lease: LEASE,
            renew_interval: RENEW_INTERVAL,
            sweep_interval: SWEEP_INTERVAL,
            prune_interval: PRUNE_INTERVAL,
        }
    }

    struct Queue {
        _dir: tempfile::TempDir,
        path: std::path::PathBuf,
        store: Store,
    }

    impl Queue {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("agents.db");
            let store = Store::open(&path).await.unwrap();
            Self {
                _dir: dir,
                path,
                store,
            }
        }

        async fn add(&self, event: NewInboundEvent) {
            self.add_at(event, Utc::now()).await;
        }

        async fn add_at(&self, event: NewInboundEvent, at: chrono::DateTime<Utc>) {
            assert!(
                self.store
                    .inbound_events()
                    .insert_new(&event, at)
                    .await
                    .unwrap()
            );
        }

        async fn state(&self, id: &str) -> String {
            state_of(&self.path, id).await
        }

        fn consumer(
            &self,
            dispatchers: &[(InboundSource, Arc<dyn InboundDispatch>)],
            wake: Option<Arc<Notify>>,
            settings: ConsumerSettings,
        ) -> InboundConsumer {
            InboundConsumer::new(
                self.store.clone(),
                "worker-test",
                dispatchers.iter().cloned().collect(),
                wake,
                settings,
            )
        }
    }

    async fn state_of(path: &Path, id: &str) -> String {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM inbound_events WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        state
    }

    /// Runs `consumer` in the background; the sender stops it.
    fn start(consumer: InboundConsumer) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let (tx, rx) = watch::channel(false);
        (tx, tokio::spawn(consumer.run(rx)))
    }

    async fn until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn stop(tx: watch::Sender<bool>, task: tokio::task::JoinHandle<()>) {
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("consumer stops")
            .unwrap();
    }

    #[tokio::test]
    async fn events_of_one_chat_are_dispatched_in_order_one_at_a_time() {
        let q = Queue::new().await;
        let base = Utc::now();
        for i in 0..5 {
            q.add_at(
                ev(
                    &format!("discord:msg:{i}"),
                    InboundSource::Discord,
                    "discord:ch:1",
                ),
                base + chrono::Duration::milliseconds(i),
            )
            .await;
        }
        let d = FakeDispatch::with(Duration::from_millis(20), false, None);
        let (tx, task) =
            start(q.consumer(&[(InboundSource::Discord, d.clone())], None, settings()));
        until("all dispatched", || d.seen().len() == 5).await;
        stop(tx, task).await;
        assert_eq!(
            d.seen(),
            (0..5)
                .map(|i| format!("discord:msg:{i}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(d.max_active.load(Ordering::SeqCst), 1);
        for i in 0..5 {
            assert_eq!(q.state(&format!("discord:msg:{i}")).await, "done");
        }
    }

    #[tokio::test]
    async fn two_chats_are_dispatched_concurrently() {
        let q = Queue::new().await;
        q.add(ev("discord:msg:a", InboundSource::Discord, "discord:ch:a"))
            .await;
        q.add(ev("discord:msg:b", InboundSource::Discord, "discord:ch:b"))
            .await;
        let d = FakeDispatch::with(Duration::ZERO, true, None);
        let (tx, task) =
            start(q.consumer(&[(InboundSource::Discord, d.clone())], None, settings()));
        // Both are in flight although neither may finish yet.
        until("both in flight", || d.active.load(Ordering::SeqCst) == 2).await;
        d.gate.add_permits(2);
        until("both done", || d.active.load(Ordering::SeqCst) == 0).await;
        stop(tx, task).await;
        assert_eq!(q.state("discord:msg:a").await, "done");
        assert_eq!(q.state("discord:msg:b").await, "done");
    }

    #[tokio::test]
    async fn the_concurrency_cap_is_respected() {
        let q = Queue::new().await;
        for i in 0..6 {
            q.add(ev(
                &format!("line:{i}"),
                InboundSource::Line,
                &format!("line:user:{i}"),
            ))
            .await;
        }
        let d = FakeDispatch::with(Duration::ZERO, true, None);
        let mut s = settings();
        s.dispatch_concurrency = 2;
        let (tx, task) = start(q.consumer(&[(InboundSource::Line, d.clone())], None, s));
        until("two in flight", || d.active.load(Ordering::SeqCst) == 2).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(d.seen().len(), 2, "no third claim while two are in flight");
        d.gate.add_permits(6);
        until("all dispatched", || d.seen().len() == 6).await;
        until("all done", || d.active.load(Ordering::SeqCst) == 0).await;
        stop(tx, task).await;
        assert_eq!(d.max_active.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_panicking_dispatch_is_skipped_by_lease_expiry_and_not_redispatched() {
        let q = Queue::new().await;
        let base = Utc::now();
        q.add_at(
            ev("discord:msg:boom", InboundSource::Discord, "discord:ch:1"),
            base,
        )
        .await;
        q.add_at(
            ev("discord:msg:next", InboundSource::Discord, "discord:ch:1"),
            base + chrono::Duration::milliseconds(1),
        )
        .await;
        q.add_at(
            ev("discord:msg:other", InboundSource::Discord, "discord:ch:2"),
            base + chrono::Duration::milliseconds(2),
        )
        .await;
        let d = FakeDispatch::with(Duration::ZERO, false, Some("discord:msg:boom"));
        let mut s = settings();
        s.lease = Duration::from_millis(300);
        s.renew_interval = Duration::from_millis(100);
        s.sweep_interval = Duration::from_millis(200);
        let (tx, task) = start(q.consumer(&[(InboundSource::Discord, d.clone())], None, s));
        // The consumer survives the panic: the other chat proceeds.
        until("other chat dispatched", || {
            d.seen().contains(&"discord:msg:other".to_owned())
        })
        .await;
        // Once the lease ran out, the chat's next event is dispatched.
        until("next dispatched", || {
            d.seen().contains(&"discord:msg:next".to_owned())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        stop(tx, task).await;
        assert_eq!(q.state("discord:msg:boom").await, "skipped");
        assert_eq!(q.state("discord:msg:next").await, "done");
        assert_eq!(
            d.seen()
                .iter()
                .filter(|id| *id == "discord:msg:boom")
                .count(),
            1,
            "never dispatched again"
        );
    }

    #[tokio::test]
    async fn too_old_events_are_skipped_at_start() {
        let q = Queue::new().await;
        let now = Utc::now();
        q.add_at(
            ev("line:old", InboundSource::Line, "line:user:1"),
            now - chrono::Duration::seconds(3600),
        )
        .await;
        // Within the general age, but past the interaction age.
        q.add_at(
            ev("discord:ix:old", InboundSource::Discord, "discord:ch:1"),
            now - chrono::Duration::seconds(1000),
        )
        .await;
        q.add_at(
            ev("discord:msg:recent", InboundSource::Discord, "discord:ch:2"),
            now - chrono::Duration::seconds(1000),
        )
        .await;
        q.add(ev(
            "discord:ix:fresh",
            InboundSource::Discord,
            "discord:ch:3",
        ))
        .await;
        let discord = FakeDispatch::new();
        let line = FakeDispatch::new();
        let (tx, task) = start(q.consumer(
            &[
                (InboundSource::Discord, discord.clone()),
                (InboundSource::Line, line.clone()),
            ],
            None,
            settings(),
        ));
        until("fresh ones dispatched", || discord.seen().len() == 2).await;
        stop(tx, task).await;
        let mut seen = discord.seen();
        seen.sort();
        assert_eq!(seen, ["discord:ix:fresh", "discord:msg:recent"]);
        assert!(line.seen().is_empty());
        assert_eq!(q.state("line:old").await, "skipped");
        assert_eq!(q.state("discord:ix:old").await, "skipped");
        assert_eq!(q.state("discord:msg:recent").await, "done");
    }

    #[derive(Clone, Default)]
    struct LogBuf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// The skip summary has counts and times, never content.
    #[tokio::test]
    async fn the_start_skip_summary_has_no_content() {
        let buf = LogBuf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        // The test runtime is single-threaded: the consumer's tasks log here.
        agents_core::testing::ensure_log_capture();
        let _guard = tracing::subscriber::set_default(subscriber);
        let q = Queue::new().await;
        let old = Utc::now() - chrono::Duration::seconds(3600);
        for (i, id) in ["line:old1", "discord:ix:old2"].into_iter().enumerate() {
            let mut e = ev(id, InboundSource::Line, &format!("line:user:{i}"));
            e.payload = "{\"text\":\"SECRET-CONTENT\"}".to_owned();
            q.add_at(e, old).await;
        }
        let d = FakeDispatch::new();
        let (tx, task) = start(q.consumer(&[(InboundSource::Line, d.clone())], None, settings()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop(tx, task).await;
        assert!(d.seen().is_empty());
        let logs = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let summary: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains("older than the replay age"))
            .collect();
        assert_eq!(summary.len(), 1, "one summary line: {logs}");
        assert!(summary[0].contains("count=2"), "{}", summary[0]);
        assert!(!logs.contains("SECRET-CONTENT"));
    }

    /// A dispatcher's skip (e.g. an unknown payload version) ends the event
    /// `skipped`.
    #[tokio::test]
    async fn a_skip_outcome_ends_the_event_skipped() {
        struct Skipper;

        #[async_trait]
        impl InboundDispatch for Skipper {
            async fn dispatch(&self, event: InboundEvent) -> DispatchOutcome {
                if event.payload_v > 1 {
                    DispatchOutcome::Skipped("unknown_payload_version")
                } else {
                    DispatchOutcome::Done
                }
            }
        }

        let q = Queue::new().await;
        let mut future = ev("line:v9", InboundSource::Line, "line:user:1");
        future.payload_v = 9;
        q.add(future).await;
        q.add(ev("line:v1", InboundSource::Line, "line:user:2"))
            .await;
        let (tx, task) = start(q.consumer(
            &[(InboundSource::Line, Arc::new(Skipper))],
            None,
            settings(),
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        while q.state("line:v9").await == "pending" || q.state("line:v1").await == "pending" {
            assert!(Instant::now() < deadline, "both handled");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop(tx, task).await;
        assert_eq!(q.state("line:v9").await, "skipped");
        assert_eq!(q.state("line:v1").await, "done");
    }

    #[tokio::test]
    async fn events_of_a_source_without_dispatcher_are_skipped() {
        let q = Queue::new().await;
        q.add(ev("line:1", InboundSource::Line, "line:user:1"))
            .await;
        q.add(ev("discord:msg:1", InboundSource::Discord, "discord:ch:1"))
            .await;
        let d = FakeDispatch::new();
        let (tx, task) =
            start(q.consumer(&[(InboundSource::Discord, d.clone())], None, settings()));
        until("discord dispatched", || d.seen().len() == 1).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while q.state("line:1").await != "skipped" {
            assert!(Instant::now() < deadline, "line event skipped");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop(tx, task).await;
        assert_eq!(q.state("discord:msg:1").await, "done");
    }

    #[tokio::test]
    async fn a_wake_up_claims_at_once() {
        let q = Queue::new().await;
        let wake = Arc::new(Notify::new());
        let d = FakeDispatch::new();
        let mut s = settings();
        s.poll_interval = Duration::from_secs(3600);
        let (tx, task) =
            start(q.consumer(&[(InboundSource::Line, d.clone())], Some(wake.clone()), s));
        // Let the consumer reach its idle wait (the first poll tick is
        // immediate).
        tokio::time::sleep(Duration::from_millis(100)).await;
        q.add(ev("line:w", InboundSource::Line, "line:user:1"))
            .await;
        wake.notify_one();
        tokio::time::timeout(
            Duration::from_secs(2),
            until("dispatched", || d.seen().len() == 1),
        )
        .await
        .expect("woken before the next poll");
        stop(tx, task).await;
    }

    #[tokio::test]
    async fn stop_waits_for_in_flight_dispatches_and_leaves_the_rest_pending() {
        let q = Queue::new().await;
        let base = Utc::now();
        q.add_at(ev("line:a", InboundSource::Line, "line:user:1"), base)
            .await;
        q.add_at(
            ev("line:b", InboundSource::Line, "line:user:2"),
            base + chrono::Duration::milliseconds(1),
        )
        .await;
        let d = FakeDispatch::with(Duration::ZERO, true, None);
        let mut s = settings();
        s.dispatch_concurrency = 1;
        let (tx, task) = start(q.consumer(&[(InboundSource::Line, d.clone())], None, s));
        until("first in flight", || d.active.load(Ordering::SeqCst) == 1).await;
        tx.send(true).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!task.is_finished(), "waits for the dispatch in flight");
        d.gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("stops")
            .unwrap();
        assert_eq!(d.seen(), ["line:a"]);
        assert_eq!(q.state("line:a").await, "done");
        assert_eq!(q.state("line:b").await, "pending");
    }

    #[tokio::test]
    async fn the_minute_sweep_runs_dispatcher_sweeps() {
        let q = Queue::new().await;
        let d = FakeDispatch::new();
        let mut s = settings();
        s.sweep_interval = Duration::from_millis(50);
        let (tx, task) = start(q.consumer(&[(InboundSource::Line, d.clone())], None, s));
        until("swept twice", || d.sweeps.load(Ordering::SeqCst) >= 2).await;
        stop(tx, task).await;
    }

    #[test]
    fn settings_follow_the_config() {
        let config = Config::parse(
            r#"
data_dir = "/var/lib/agents"
public_url = "https://agents.example.com"

[runtime_image]
image = "agents-tools:0.1.0"

[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
price.input_per_mtok_micros = 4000000
price.output_per_mtok_micros = 20000000
price.cache_write_per_mtok_micros = 5000000
price.cache_read_per_mtok_micros = 200000
"#,
        )
        .unwrap();
        let s = ConsumerSettings::from_config(&config);
        assert_eq!(s.poll_interval, Duration::from_millis(200));
        assert_eq!(s.dispatch_concurrency, 8);
        assert_eq!(s.replay_max_age, Duration::from_secs(1800));
        assert_eq!(s.interaction_replay_max_age, Duration::from_secs(840));
        assert_eq!(s.retention, Duration::from_secs(7 * 24 * 3600));
        assert_eq!(s.lease, Duration::from_secs(60));
        assert_eq!(s.renew_interval, Duration::from_secs(20));
    }
}
