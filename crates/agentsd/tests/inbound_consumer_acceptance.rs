//! Blind acceptance tests (round 1) of inbound-ingress-split tasks 6.1, 5.1
//! and 5.2: the worker's `InboundConsumer` (spec 同一聊天室依序處理, 每個事件
//! 最多處理一次, 重播時限, 保存事件的資料; design D3/D5), the ingress'
//! `IngressEvents` polling of `tenant_events` (D8) and the console's
//! `StoreEventSink` writing the new event kinds.
//!
//! Only public APIs are used. Raw rows are read through a separate SQLite
//! pool on the same database file.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_channel_discord::SupervisorEvent;
use agents_core::TenantId;
use agents_core::config::Config;
use agents_core::inbound::{DispatchOutcome, InboundDispatch, InboundEvent};
use agents_store::{InboundSource, NewInboundEvent, Store, TenantEventKind};
use agents_web::console::{ConsoleEvent, StoreEventSink, TenantEventSink};
use agentsd::inbound::{ConsumerSettings, INTERACTION_ID_PREFIX, InboundConsumer};
use agentsd::ingress_events::{IngressEvents, IngressReconcile, SupervisorTarget};
use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::{Notify, Semaphore, watch};

// ----- harness -----------------------------------------------------------------

struct Db {
    store: Store,
    path: PathBuf,
    _dir: tempfile::TempDir,
}

impl Db {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.db");
        let store = Store::open(&path).await.unwrap();
        Self {
            store,
            path,
            _dir: dir,
        }
    }

    /// Saves an event received `age` ago. Returns whether it was new.
    async fn insert(&self, id: &str, chat: &str, age: Duration, payload: &str) -> bool {
        self.store
            .inbound_events()
            .insert_new(
                &NewInboundEvent {
                    id: id.to_owned(),
                    source: InboundSource::Discord,
                    kind: if id.starts_with(INTERACTION_ID_PREFIX) {
                        "command".into()
                    } else {
                        "message".into()
                    },
                    connection: "shared".into(),
                    chat_key: chat.to_owned(),
                    event_ts_ms: (Utc::now() - chrono::Duration::from_std(age).unwrap())
                        .timestamp_millis(),
                    payload_v: 1,
                    payload: payload.to_owned(),
                },
                Utc::now() - chrono::Duration::from_std(age).unwrap(),
            )
            .await
            .unwrap()
    }

    /// `(state, payload)` of the row `id`, read through a separate pool.
    async fn row(&self, id: &str) -> Option<(String, Option<String>)> {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", self.path.display()))
            .await
            .unwrap();
        let r: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT state, payload FROM inbound_events WHERE id = ?")
                .bind(id)
                .fetch_optional(&pool)
                .await
                .unwrap();
        pool.close().await;
        r
    }
}

fn settings() -> ConsumerSettings {
    ConsumerSettings {
        poll_interval: Duration::from_millis(20),
        dispatch_concurrency: 8,
        replay_max_age: Duration::from_secs(30 * 60),
        interaction_replay_max_age: Duration::from_secs(840),
        retention: Duration::from_secs(7 * 24 * 3600),
        lease: Duration::from_secs(60),
        renew_interval: Duration::from_secs(20),
        sweep_interval: Duration::from_secs(60),
        prune_interval: Duration::from_secs(24 * 3600),
    }
}

/// What a dispatcher does with an event.
#[derive(Clone, Copy)]
enum Behaviour {
    Sleep(u64),
    Panic,
}

/// Records dispatches: order, overlap per chat, global concurrency.
#[derive(Default)]
struct Rec {
    order: Mutex<Vec<String>>,
    active_chats: Mutex<HashMap<String, usize>>,
    chat_overlap: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    behaviour: Mutex<HashMap<String, Behaviour>>,
    /// Events whose dispatch waits for a permit.
    gated: Mutex<HashMap<String, Arc<Semaphore>>>,
    /// Notified at the start of each dispatch.
    started: Notify,
}

impl Rec {
    fn count(&self, id: &str) -> usize {
        self.order
            .lock()
            .unwrap()
            .iter()
            .filter(|x| *x == id)
            .count()
    }
    fn order(&self) -> Vec<String> {
        self.order.lock().unwrap().clone()
    }
    fn gate(&self, id: &str) -> Arc<Semaphore> {
        let s = Arc::new(Semaphore::new(0));
        self.gated.lock().unwrap().insert(id.to_owned(), s.clone());
        s
    }
}

struct Disp(Arc<Rec>);

#[async_trait]
impl InboundDispatch for Disp {
    async fn dispatch(&self, event: InboundEvent) -> DispatchOutcome {
        let r = &self.0;
        r.order.lock().unwrap().push(event.id.clone());
        {
            let mut a = r.active_chats.lock().unwrap();
            let n = a.entry(event.chat_key.clone()).or_default();
            *n += 1;
            if *n > 1 {
                r.chat_overlap.fetch_add(1, Ordering::SeqCst);
            }
        }
        let now = r.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        r.max_in_flight.fetch_max(now, Ordering::SeqCst);
        r.started.notify_waiters();

        let gate = r.gated.lock().unwrap().get(&event.id).cloned();
        if let Some(g) = gate {
            let _p = g.acquire().await.unwrap();
        }
        let b = r
            .behaviour
            .lock()
            .unwrap()
            .get(&event.id)
            .copied()
            .unwrap_or(Behaviour::Sleep(30));
        match b {
            Behaviour::Sleep(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
            Behaviour::Panic => {
                r.in_flight.fetch_sub(1, Ordering::SeqCst);
                *r.active_chats
                    .lock()
                    .unwrap()
                    .get_mut(&event.chat_key)
                    .unwrap() -= 1;
                panic!("dispatcher panic (test)");
            }
        }
        r.in_flight.fetch_sub(1, Ordering::SeqCst);
        *r.active_chats
            .lock()
            .unwrap()
            .get_mut(&event.chat_key)
            .unwrap() -= 1;
        DispatchOutcome::Done
    }
}

fn dispatchers(rec: &Arc<Rec>) -> HashMap<InboundSource, Arc<dyn InboundDispatch>> {
    let mut m: HashMap<InboundSource, Arc<dyn InboundDispatch>> = HashMap::new();
    m.insert(InboundSource::Discord, Arc::new(Disp(rec.clone())));
    m.insert(InboundSource::Line, Arc::new(Disp(rec.clone())));
    m
}

struct Running {
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    async fn stop(self) {
        self.stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("consumer stops")
            .expect("consumer task did not panic");
    }
}

fn start(db: &Db, worker: &str, rec: &Arc<Rec>, s: ConsumerSettings) -> Running {
    let (tx, rx) = watch::channel(false);
    let consumer = InboundConsumer::new(db.store.clone(), worker, dispatchers(rec), None, s);
    let task = tokio::spawn(consumer.run(rx));
    Running { stop: tx, task }
}

async fn wait_until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ----- InboundConsumer ---------------------------------------------------------

/// Spec 同一聊天室依序處理: events of one chat are dispatched in the order
/// received, never two at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_chat_in_order_never_concurrently() {
    let db = Db::new().await;
    for i in 0..6u64 {
        assert!(
            db.insert(
                &format!("discord:msg:{i}"),
                "discord:ch:A",
                Duration::from_secs(60 - i),
                "{}"
            )
            .await
        );
    }
    let rec = Arc::new(Rec::default());
    let run = start(&db, "w1", &rec, settings());
    wait_until("all dispatched", 10, || rec.order().len() == 6).await;
    run.stop().await;
    let want: Vec<String> = (0..6).map(|i| format!("discord:msg:{i}")).collect();
    assert_eq!(rec.order(), want);
    assert_eq!(rec.chat_overlap.load(Ordering::SeqCst), 0);
}

/// Spec 不同聊天室互不阻擋: while chat A's event is in dispatch, chat B's
/// event is dispatched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn different_chats_overlap() {
    let db = Db::new().await;
    db.insert(
        "discord:msg:a1",
        "discord:ch:A",
        Duration::from_secs(5),
        "{}",
    )
    .await;
    db.insert(
        "discord:msg:b1",
        "discord:ch:B",
        Duration::from_secs(4),
        "{}",
    )
    .await;
    let rec = Arc::new(Rec::default());
    let gate_a = rec.gate("discord:msg:a1");
    let run = start(&db, "w1", &rec, settings());
    wait_until("B dispatched while A is held", 10, || {
        rec.count("discord:msg:b1") == 1
    })
    .await;
    assert_eq!(rec.count("discord:msg:a1"), 1, "A is in dispatch");
    gate_a.add_permits(1);
    run.stop().await;
    assert_eq!(rec.order().len(), 2);
}

/// D5: at most `dispatch_concurrency` dispatches in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn at_most_dispatch_concurrency_in_flight() {
    let db = Db::new().await;
    for i in 0..10u64 {
        db.insert(
            &format!("discord:msg:{i}"),
            &format!("discord:ch:{i}"),
            Duration::from_secs(30 - i),
            "{}",
        )
        .await;
    }
    let rec = Arc::new(Rec::default());
    for i in 0..10 {
        rec.behaviour
            .lock()
            .unwrap()
            .insert(format!("discord:msg:{i}"), Behaviour::Sleep(150));
    }
    let mut s = settings();
    s.dispatch_concurrency = 3;
    let run = start(&db, "w1", &rec, s);
    wait_until("all dispatched", 15, || {
        rec.order().len() == 10 && rec.in_flight.load(Ordering::SeqCst) == 0
    })
    .await;
    run.stop().await;
    let max = rec.max_in_flight.load(Ordering::SeqCst);
    assert!(max <= 3, "max in flight {max} > 3");
    assert!(
        max >= 2,
        "different chats should run concurrently (max {max})"
    );
}

/// Spec 每個事件最多處理一次: a dispatch that panics is never retried, not
/// by this consumer (after its lease expires and a sweep runs) nor by a
/// second consumer on the same store after the first stopped. The chat is
/// not blocked forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn panicked_event_is_never_dispatched_again() {
    let db = Db::new().await;
    db.insert(
        "discord:msg:p1",
        "discord:ch:P",
        Duration::from_secs(10),
        "{}",
    )
    .await;
    db.insert(
        "discord:msg:p2",
        "discord:ch:P",
        Duration::from_secs(9),
        "{}",
    )
    .await;
    let rec = Arc::new(Rec::default());
    rec.behaviour
        .lock()
        .unwrap()
        .insert("discord:msg:p1".into(), Behaviour::Panic);
    let mut s = settings();
    s.lease = Duration::from_millis(300);
    s.renew_interval = Duration::from_millis(100);
    s.sweep_interval = Duration::from_millis(150);
    let run = start(&db, "w1", &rec, s.clone());
    // The next event of the chat goes once the panicked one is resolved.
    wait_until("p2 dispatched after p1's lease", 10, || {
        rec.count("discord:msg:p2") == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    run.stop().await;
    assert_eq!(rec.count("discord:msg:p1"), 1);

    let (state, payload) = db.row("discord:msg:p1").await.unwrap();
    assert_eq!(state, "skipped", "panicked dispatch ends skipped");
    assert_eq!(payload, None);

    // A second consumer (restart) on the same store never dispatches it.
    let run2 = start(&db, "w2", &rec, s);
    db.insert(
        "discord:msg:p3",
        "discord:ch:P",
        Duration::from_secs(0),
        "{}",
    )
    .await;
    wait_until("p3 dispatched by the second consumer", 10, || {
        rec.count("discord:msg:p3") == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    run2.stop().await;
    assert_eq!(rec.count("discord:msg:p1"), 1);
    assert_eq!(rec.count("discord:msg:p2"), 1);
    // Re-saving the same id (redelivery) is refused: deduplication.
    assert!(
        !db.insert("discord:msg:p1", "discord:ch:P", Duration::ZERO, "{}")
            .await
    );
}

/// Spec 每個事件最多處理一次 across a restart: events already handled by
/// the first consumer are not dispatched by the second.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_does_not_redispatch_finished_events() {
    let db = Db::new().await;
    for i in 0..3u64 {
        db.insert(
            &format!("discord:msg:r{i}"),
            &format!("discord:ch:R{i}"),
            Duration::from_secs(10 - i),
            "{}",
        )
        .await;
    }
    let rec = Arc::new(Rec::default());
    let run = start(&db, "w1", &rec, settings());
    wait_until("all dispatched", 10, || {
        rec.order().len() == 3 && rec.in_flight.load(Ordering::SeqCst) == 0
    })
    .await;
    run.stop().await;
    let run2 = start(&db, "w2", &rec, settings());
    tokio::time::sleep(Duration::from_millis(400)).await;
    run2.stop().await;
    assert_eq!(rec.order().len(), 3);
}

/// Spec 保存事件的資料: once handled, the row keeps no payload; the id is
/// kept for deduplication.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_events_have_no_payload() {
    let db = Db::new().await;
    db.insert(
        "discord:msg:f1",
        "discord:ch:F",
        Duration::from_secs(1),
        "{\"content\":\"payload-marker-f1\"}",
    )
    .await;
    let rec = Arc::new(Rec::default());
    let run = start(&db, "w1", &rec, settings());
    wait_until("dispatched", 10, || rec.count("discord:msg:f1") == 1).await;
    run.stop().await;
    let (state, payload) = db.row("discord:msg:f1").await.unwrap();
    assert_eq!(state, "done");
    assert_eq!(payload, None);
    assert!(
        !db.insert("discord:msg:f1", "discord:ch:F", Duration::ZERO, "{}")
            .await
    );
}

/// D5 關機: stopping waits for the dispatch in flight and leaves the
/// unclaimed events `pending`, which the next consumer handles in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_leaves_unclaimed_events_pending() {
    let db = Db::new().await;
    db.insert(
        "discord:msg:s1",
        "discord:ch:S",
        Duration::from_secs(5),
        "{}",
    )
    .await;
    db.insert(
        "discord:msg:s2",
        "discord:ch:S",
        Duration::from_secs(4),
        "{}",
    )
    .await;
    let rec = Arc::new(Rec::default());
    let gate = rec.gate("discord:msg:s1");
    let run = start(&db, "w1", &rec, settings());
    wait_until("s1 in dispatch", 10, || rec.count("discord:msg:s1") == 1).await;

    let Running { stop, task } = run;
    stop.send(true).unwrap();
    // `run` waits for the dispatch in flight.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!task.is_finished(), "run returned before s1 finished");
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("consumer stops")
        .unwrap();
    assert_eq!(rec.order(), vec!["discord:msg:s1".to_owned()]);
    let (state, payload) = db.row("discord:msg:s1").await.unwrap();
    assert_eq!(state, "done");
    assert_eq!(payload, None);
    let (state, payload) = db.row("discord:msg:s2").await.unwrap();
    assert_eq!(state, "pending");
    assert_eq!(payload.as_deref(), Some("{}"));

    let run2 = start(&db, "w2", &rec, settings());
    wait_until("s2 dispatched by next consumer", 10, || {
        rec.count("discord:msg:s2") == 1
    })
    .await;
    run2.stop().await;
    assert_eq!(
        rec.order(),
        vec!["discord:msg:s1".to_owned(), "discord:msg:s2".to_owned()]
    );
}

// ----- replay age --------------------------------------------------------------

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Logs {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// Spec 重播時限 / 停機太久的訊息: an event older than the replay age is
/// skipped at start, never dispatched, its payload cleared, and the log
/// line has no content.
///
/// Single-threaded runtime so the thread-default capture subscriber sees
/// the consumer's tasks.
#[tokio::test(flavor = "current_thread")]
async fn too_old_events_are_skipped_without_content_in_log() {
    let logs = Logs::default();
    let sub = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(sub);
    // Forces per-event filtering (callsites first hit on other threads may
    // have cached "never" interest otherwise).
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    let db = Db::new().await;
    let secret = "very-private-message-text-9c1";
    db.insert(
        "discord:msg:old",
        "discord:ch:O",
        Duration::from_secs(2 * 3600),
        &format!("{{\"content\":\"{secret}\"}}"),
    )
    .await;
    db.insert(
        "discord:msg:new",
        "discord:ch:O",
        Duration::from_secs(1),
        "{}",
    )
    .await;
    let rec = Arc::new(Rec::default());
    let run = start(&db, "w1", &rec, settings());
    wait_until("fresh event dispatched", 10, || {
        rec.count("discord:msg:new") == 1
    })
    .await;
    run.stop().await;
    assert_eq!(rec.count("discord:msg:old"), 0);
    let (state, payload) = db.row("discord:msg:old").await.unwrap();
    assert_eq!(state, "skipped");
    assert_eq!(payload, None);

    let text = logs.text();
    assert!(!text.contains(secret), "log has payload text: {text}");
    assert!(
        text.to_lowercase().contains("skip"),
        "a summary line of skipped events is logged: {text}"
    );
}

/// D7 時限: interactions use `min(replay_max_age, 840 s)`; a message of the
/// same age is still dispatched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interactions_use_the_840s_cap() {
    let db = Db::new().await;
    let age = Duration::from_secs(15 * 60);
    db.insert("discord:ix:i1", "discord:ch:I", age, "{}").await;
    db.insert("discord:msg:m1", "discord:ch:M", age, "{}").await;
    db.insert(
        "discord:ix:i2",
        "discord:ch:J",
        Duration::from_secs(60),
        "{}",
    )
    .await;
    let rec = Arc::new(Rec::default());
    let run = start(&db, "w1", &rec, settings());
    wait_until("message and fresh interaction dispatched", 10, || {
        rec.count("discord:msg:m1") == 1 && rec.count("discord:ix:i2") == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    run.stop().await;
    assert_eq!(rec.count("discord:ix:i1"), 0, "15-minute-old interaction");
    assert_eq!(db.row("discord:ix:i1").await.unwrap().0, "skipped");
}

/// `ConsumerSettings::from_config`: default replay age 30 min, interactions
/// capped at 840 s, retention 7 days; a smaller replay age also caps
/// interactions.
#[test]
fn settings_from_config_cap_interactions() {
    const MINIMAL: &str = r#"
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
"#;
    let cfg = Config::parse(MINIMAL).unwrap();
    let s = ConsumerSettings::from_config(&cfg);
    assert_eq!(s.replay_max_age, Duration::from_secs(1800));
    assert_eq!(s.interaction_replay_max_age, Duration::from_secs(840));
    assert_eq!(s.retention, Duration::from_secs(7 * 24 * 3600));
    assert_eq!(s.dispatch_concurrency, 8);
    assert_eq!(s.poll_interval, Duration::from_millis(200));

    let cfg = Config::parse(&format!(
        "{MINIMAL}\n[ingress]\nreplay_max_age_secs = 600\n"
    ))
    .unwrap();
    let s = ConsumerSettings::from_config(&cfg);
    assert_eq!(s.replay_max_age, Duration::from_secs(600));
    assert_eq!(s.interaction_replay_max_age, Duration::from_secs(600));
}

// ----- IngressEvents (5.1) -----------------------------------------------------

#[derive(Default)]
struct Target(Mutex<Vec<SupervisorEvent>>);

impl SupervisorTarget for Target {
    fn notify(&self, event: SupervisorEvent) {
        self.0.lock().unwrap().push(event);
    }
}

impl Target {
    fn events(&self) -> Vec<SupervisorEvent> {
        self.0.lock().unwrap().clone()
    }
}

async fn tenant(store: &Store, name: &str) -> TenantId {
    store
        .operator()
        .create_tenant(name, "500000000000000001")
        .await
        .unwrap()
        .id
}

/// D8: the cursor starts at the newest row; an event appended before start
/// is not replayed, one appended after is delivered.
#[tokio::test]
async fn ingress_events_deliver_only_events_after_start() {
    let db = Db::new().await;
    let t = tenant(&db.store, "Acme").await;
    db.store
        .operator()
        .append_event(t, TenantEventKind::GuildsChanged)
        .await
        .unwrap();
    let target = Arc::new(Target::default());
    let ie = IngressEvents::start(db.store.clone(), target.clone())
        .await
        .unwrap();
    assert_eq!(ie.poll_once().await.unwrap(), 0);
    assert!(target.events().is_empty(), "{:?}", target.events());

    db.store
        .operator()
        .append_event(t, TenantEventKind::GuildsChanged)
        .await
        .unwrap();
    db.store
        .operator()
        .append_event(t, TenantEventKind::SharedGuildsChanged)
        .await
        .unwrap();
    assert_eq!(ie.poll_once().await.unwrap(), 2);
    assert_eq!(
        target.events(),
        vec![
            SupervisorEvent::GuildsChanged(t),
            SupervisorEvent::SharedGuildsChanged(t)
        ]
    );
    // Not delivered twice.
    assert_eq!(ie.poll_once().await.unwrap(), 0);
    assert_eq!(target.events().len(), 2);
    assert_eq!(
        ie.cursor().await,
        db.store.operator().latest_event_id().await.unwrap()
    );
}

/// D8: `run` delivers a new event within a poll period, and runs the
/// reconcile backstop periodically.
#[derive(Default)]
struct Reconcile(AtomicUsize);

#[async_trait]
impl IngressReconcile for Reconcile {
    async fn reconcile(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn ingress_events_run_polls_and_reconciles() {
    let db = Db::new().await;
    let t = tenant(&db.store, "Acme").await;
    let target = Arc::new(Target::default());
    let rec = Arc::new(Reconcile::default());
    let ie = IngressEvents::start(db.store.clone(), target.clone())
        .await
        .unwrap()
        .with_reconcile(rec.clone())
        .with_intervals(Duration::from_millis(50), Duration::from_millis(100));
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(ie.run(async move {
        let _ = rx.await;
    }));
    db.store
        .operator()
        .append_event(t, TenantEventKind::BotChanged)
        .await
        .unwrap();
    wait_until("event delivered", 5, || {
        target.events() == vec![SupervisorEvent::BotChanged(t)]
    })
    .await;
    wait_until("reconcile ran", 5, || rec.0.load(Ordering::SeqCst) >= 1).await;
    tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("run stops on shutdown")
        .unwrap();
}

/// `IngressEvents::new` with an explicit cursor delivers rows after it.
#[tokio::test]
async fn ingress_events_new_with_cursor() {
    let db = Db::new().await;
    let t = tenant(&db.store, "Acme").await;
    let before = db.store.operator().latest_event_id().await.unwrap();
    db.store
        .operator()
        .append_event(t, TenantEventKind::Suspended)
        .await
        .unwrap();
    let target = Arc::new(Target::default());
    let ie = IngressEvents::new(db.store.clone(), target.clone(), before);
    assert_eq!(ie.poll_once().await.unwrap(), 1);
    assert_eq!(target.events(), vec![SupervisorEvent::Suspended(t)]);
}

// ----- StoreEventSink (5.2) ----------------------------------------------------

/// D8: guild changes are written as their own kinds, not folded into
/// `bot_changed`.
#[tokio::test]
async fn store_event_sink_writes_guild_kinds() {
    let db = Db::new().await;
    let t = tenant(&db.store, "Acme").await;
    let cursor = db.store.operator().latest_event_id().await.unwrap();
    let sink = StoreEventSink::new(db.store.clone());
    sink.emit(ConsoleEvent::GuildsChanged(t)).await.unwrap();
    sink.emit(ConsoleEvent::SharedGuildsChanged(t))
        .await
        .unwrap();
    sink.emit(ConsoleEvent::Tenant(
        agents_tenancy::TenantEvent::BotChanged { tenant_id: t },
    ))
    .await
    .unwrap();
    let rows = db.store.operator().events_after(cursor, 100).await.unwrap();
    let kinds: Vec<_> = rows.iter().map(|r| (r.tenant_id, r.kind)).collect();
    assert_eq!(
        kinds,
        vec![
            (t, TenantEventKind::GuildsChanged),
            (t, TenantEventKind::SharedGuildsChanged),
            (t, TenantEventKind::BotChanged),
        ]
    );
    assert_eq!(TenantEventKind::GuildsChanged.as_str(), "guilds_changed");
    assert_eq!(
        TenantEventKind::SharedGuildsChanged.as_str(),
        "shared_guilds_changed"
    );

    // And the ingress maps them to the matching supervisor events.
    let target = Arc::new(Target::default());
    let ie = IngressEvents::new(db.store.clone(), target.clone(), cursor);
    ie.poll_once().await.unwrap();
    assert_eq!(
        target.events(),
        vec![
            SupervisorEvent::GuildsChanged(t),
            SupervisorEvent::SharedGuildsChanged(t),
            SupervisorEvent::BotChanged(t),
        ]
    );
}
