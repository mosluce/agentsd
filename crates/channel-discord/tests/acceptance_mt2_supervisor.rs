//! Acceptance (multi-tenancy wave 2, track E, task 6.2): `BotSupervisor`
//! with a fake Discord client and a fake registry. Token replacement, one
//! tenant failing without affecting others, suspend / resume / delete,
//! close codes 4004 / 4014 (no retry), guild tracking for the console and
//! slash command re-registration. Tokens never show up in status views,
//! session debug output or logs.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_discord::{
    BackendError, BotConnection, BotConnectionState, BotConnector, BotRecord, BotRegistry,
    BotSession, BotSupervisor, CloseReason, EventSink, GatewayEvent, SupervisorEvent,
    SupervisorOptions,
};
use agents_core::{TenantId, TenantStatus};
use agents_store::{BotStatus, SecretString};
use async_trait::async_trait;

const TOK_A1: &str = "QUFBQUFBQUFBQUFBQUFBQUFB.AcceptA1.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1";
const TOK_A2: &str = "QUFBQUFBQUFBQUFBQUFBQUFB.AcceptA2.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2";
const TOK_B: &str = "QkJCQkJCQkJCQkJCQkJCQkJC.AcceptB0.bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb0";
const TOK_C: &str = "Q0NDQ0NDQ0NDQ0NDQ0NDQ0ND.AcceptC0.ccccccccccccccccccccccccccccccccccccc0";
const ALL: [&str; 4] = [TOK_A1, TOK_A2, TOK_B, TOK_C];

// ---------------------------------------------------------------- fakes

#[derive(Clone)]
struct Row {
    tenant_status: TenantStatus,
    bot_status: BotStatus,
    token: String,
    guilds: Vec<String>,
    fail_load: bool,
}

#[derive(Default)]
struct FakeRegistry {
    rows: Mutex<HashMap<TenantId, Row>>,
    status_writes: Mutex<Vec<(TenantId, BotStatus)>>,
}

impl FakeRegistry {
    fn put(&self, t: TenantId, token: &str, guilds: &[&str]) {
        self.rows.lock().unwrap().insert(
            t,
            Row {
                tenant_status: TenantStatus::Active,
                bot_status: BotStatus::Active,
                token: token.into(),
                guilds: guilds.iter().map(|g| g.to_string()).collect(),
                fail_load: false,
            },
        );
    }
    fn edit(&self, t: TenantId, f: impl FnOnce(&mut Row)) {
        f(self.rows.lock().unwrap().get_mut(&t).unwrap());
    }
    fn bot_status(&self, t: TenantId) -> BotStatus {
        self.rows.lock().unwrap()[&t].bot_status
    }
}

#[async_trait]
impl BotRegistry for FakeRegistry {
    async fn tenants_with_bot(&self) -> Result<Vec<TenantId>, BackendError> {
        Ok(self.rows.lock().unwrap().keys().copied().collect())
    }
    async fn load(&self, tenant: TenantId) -> Result<Option<BotRecord>, BackendError> {
        let rows = self.rows.lock().unwrap();
        match rows.get(&tenant) {
            None => Ok(None),
            Some(r) if r.fail_load => Err(BackendError("database is on fire".into())),
            Some(r) => Ok(Some(BotRecord {
                tenant_status: r.tenant_status,
                bot_status: r.bot_status,
                token: SecretString::new(r.token.clone()),
            })),
        }
    }
    async fn allowed_guilds(&self, tenant: TenantId) -> Result<Vec<String>, BackendError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .get(&tenant)
            .map(|r| r.guilds.clone())
            .unwrap_or_default())
    }
    async fn set_status(&self, tenant: TenantId, status: BotStatus) -> Result<(), BackendError> {
        self.status_writes.lock().unwrap().push((tenant, status));
        if let Some(r) = self.rows.lock().unwrap().get_mut(&tenant) {
            r.bot_status = status;
        }
        Ok(())
    }
}

/// `(register, clear)` guild lists of every `update_commands` call.
type CommandLog = Arc<Mutex<Vec<(Vec<String>, Vec<String>)>>>;

struct Conn {
    down: Arc<AtomicBool>,
    commands: CommandLog,
}

impl BotConnection for Conn {
    fn shutdown(&self) {
        self.down.store(true, Ordering::SeqCst);
    }
    fn update_commands(&self, register: Vec<String>, clear: Vec<String>) {
        self.commands.lock().unwrap().push((register, clear));
    }
}

struct Opened {
    tenant: TenantId,
    token: String,
    guilds: Vec<String>,
    sink: EventSink,
    debug: String,
    down: Arc<AtomicBool>,
    commands: CommandLog,
}

#[derive(Default)]
struct FakeConnector(Mutex<Vec<Opened>>);

impl FakeConnector {
    fn count(&self, t: TenantId) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|o| o.tenant == t)
            .count()
    }
    /// Index of the latest connection of `t`.
    fn last(&self, t: TenantId) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .rposition(|o| o.tenant == t)
            .expect("tenant connected")
    }
    fn sink(&self, i: usize) -> EventSink {
        self.0.lock().unwrap()[i].sink.clone()
    }
    fn token(&self, i: usize) -> String {
        self.0.lock().unwrap()[i].token.clone()
    }
    fn is_down(&self, i: usize) -> bool {
        self.0.lock().unwrap()[i].down.load(Ordering::SeqCst)
    }
    fn commands(&self, i: usize) -> Vec<(Vec<String>, Vec<String>)> {
        self.0.lock().unwrap()[i].commands.lock().unwrap().clone()
    }
}

impl BotConnector for FakeConnector {
    fn connect(&self, s: BotSession) -> Box<dyn BotConnection> {
        let debug = format!("{s:?}");
        let down = Arc::new(AtomicBool::new(false));
        let commands = Arc::new(Mutex::new(Vec::new()));
        self.0.lock().unwrap().push(Opened {
            tenant: s.tenant,
            token: s.token.expose().to_owned(),
            guilds: s.allowed_guilds.clone(),
            sink: s.events.clone(),
            debug,
            down: down.clone(),
            commands: commands.clone(),
        });
        Box::new(Conn { down, commands })
    }
}

fn fast() -> SupervisorOptions {
    SupervisorOptions {
        retry_base: Duration::from_millis(20),
        retry_max: Duration::from_millis(40),
    }
}

fn tid() -> TenantId {
    TenantId::random()
}

fn spawn(reg: &Arc<FakeRegistry>, conn: &Arc<FakeConnector>) -> BotSupervisor {
    BotSupervisor::spawn(reg.clone(), conn.clone(), fast()).0
}

fn assert_no_token(text: &str) {
    for t in ALL {
        assert!(!text.contains(t), "token leaked: {text}");
    }
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn startup_connects_only_eligible_tenants() {
    let reg = Arc::new(FakeRegistry::default());
    let (a, b, s, inv, im) = (tid(), tid(), tid(), tid(), tid());
    reg.put(a, TOK_A1, &["g1", "g2"]);
    reg.put(b, TOK_B, &[]);
    reg.put(s, TOK_C, &[]);
    reg.edit(s, |r| r.tenant_status = TenantStatus::Suspended);
    reg.put(inv, TOK_C, &[]);
    reg.edit(inv, |r| r.bot_status = BotStatus::Invalid);
    reg.put(im, TOK_C, &[]);
    reg.edit(im, |r| r.bot_status = BotStatus::IntentMissing);
    let conn = Arc::new(FakeConnector::default());
    let sup = spawn(&reg, &conn);
    sup.flush().await;

    assert_eq!(conn.count(a), 1);
    assert_eq!(conn.count(b), 1);
    assert_eq!(conn.count(s), 0, "suspended tenant stays offline");
    assert_eq!(conn.count(inv), 0, "invalid token is not retried");
    // The contract only excludes `invalid`; intent_missing is tried again.
    assert_eq!(conn.count(im), 1);
    let ia = conn.last(a);
    assert_eq!(conn.token(ia), TOK_A1);
    assert_eq!(
        conn.0.lock().unwrap()[ia].guilds,
        vec!["g1".to_owned(), "g2".to_owned()]
    );

    assert_eq!(sup.status(a).state, BotConnectionState::Connecting);
    assert_eq!(sup.status(inv).state, BotConnectionState::Invalid);
    assert_eq!(sup.status(tid()).state, BotConnectionState::NotRegistered);
    assert_eq!(BotConnectionState::NotRegistered.as_str(), "not_registered");
    assert_eq!(BotConnectionState::IntentMissing.as_str(), "intent_missing");

    // Session debug output and status views never carry the token.
    for o in conn.0.lock().unwrap().iter() {
        assert_no_token(&o.debug);
    }
    for t in [a, b, s, inv, im] {
        assert_no_token(&format!("{:?}", sup.status(t)));
    }
    sup.stop().await;
}

#[tokio::test]
async fn token_replacement_closes_old_connection_and_ignores_its_events() {
    let reg = Arc::new(FakeRegistry::default());
    let (a, b) = (tid(), tid());
    reg.put(a, TOK_A1, &["g1"]);
    reg.put(b, TOK_B, &[]);
    let conn = Arc::new(FakeConnector::default());
    let sup = spawn(&reg, &conn);
    sup.flush().await;
    let old = conn.last(a);
    let b_conn = conn.last(b);
    conn.sink(old).send(GatewayEvent::Ready {
        bot_user_id: "1".into(),
    });
    conn.sink(old).send(GatewayEvent::GuildCreate {
        guild_id: "g1".into(),
        name: "One".into(),
    });
    sup.flush().await;
    assert_eq!(sup.status(a).state, BotConnectionState::Connected);
    assert_eq!(sup.status(a).guilds.len(), 1);

    reg.edit(a, |r| r.token = TOK_A2.into());
    sup.notify(SupervisorEvent::BotChanged(a));
    sup.flush().await;
    let new = conn.last(a);
    assert_ne!(old, new);
    assert!(conn.is_down(old), "old client must be shut down");
    assert!(!conn.is_down(new));
    assert_eq!(conn.token(new), TOK_A2);
    assert_eq!(sup.status(a).state, BotConnectionState::Connecting);
    assert!(
        sup.status(a).guilds.is_empty(),
        "guilds of old client dropped"
    );

    // Late events of the replaced connection change nothing.
    conn.sink(old)
        .send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
    conn.sink(old).send(GatewayEvent::GuildCreate {
        guild_id: "g-old".into(),
        name: "Old".into(),
    });
    sup.flush().await;
    assert_eq!(sup.status(a).state, BotConnectionState::Connecting);
    assert!(sup.status(a).guilds.is_empty());
    assert_eq!(reg.bot_status(a), BotStatus::Active);
    assert_eq!(conn.count(a), 2);

    // The other tenant was never touched.
    assert!(!conn.is_down(b_conn));
    assert_eq!(conn.count(b), 1);
    sup.stop().await;
}

#[tokio::test]
async fn auth_failure_of_one_tenant_is_not_retried_and_isolated() {
    let reg = Arc::new(FakeRegistry::default());
    let (a, b) = (tid(), tid());
    reg.put(a, TOK_A1, &[]);
    reg.put(b, TOK_B, &[]);
    let conn = Arc::new(FakeConnector::default());
    let sup = spawn(&reg, &conn);
    sup.flush().await;
    let ib = conn.last(b);
    conn.sink(ib).send(GatewayEvent::Ready {
        bot_user_id: "2".into(),
    });
    conn.sink(conn.last(a))
        .send(GatewayEvent::Closed(CloseReason::from_close_code(4004)));
    sup.flush().await;
    // Wait well beyond the retry delay: no reconnect for A.
    tokio::time::sleep(Duration::from_millis(200)).await;
    sup.flush().await;

    assert_eq!(conn.count(a), 1, "4004 must not be retried");
    assert_eq!(reg.bot_status(a), BotStatus::Invalid);
    assert_eq!(sup.status(a).state, BotConnectionState::Invalid);
    assert!(sup.api(a).is_none());
    assert_eq!(sup.status(b).state, BotConnectionState::Connected);
    assert!(!conn.is_down(ib));
    assert_eq!(conn.count(b), 1);
    sup.stop().await;
}

#[tokio::test]
async fn disallowed_intents_set_intent_missing_without_retry() {
    let reg = Arc::new(FakeRegistry::default());
    let a = tid();
    reg.put(a, TOK_A1, &[]);
    let conn = Arc::new(FakeConnector::default());
    let sup = spawn(&reg, &conn);
    sup.flush().await;
    conn.sink(conn.last(a))
        .send(GatewayEvent::Closed(CloseReason::from_close_code(4014)));
    sup.flush().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    sup.flush().await;
    assert_eq!(conn.count(a), 1);
    assert_eq!(reg.bot_status(a), BotStatus::IntentMissing);
    assert_eq!(sup.status(a).state, BotConnectionState::IntentMissing);
    sup.stop().await;
}

#[tokio::test]
async fn other_disconnects_are_retried() {
    let reg = Arc::new(FakeRegistry::default());
    let a = tid();
    reg.put(a, TOK_A1, &[]);
    let conn = Arc::new(FakeConnector::default());
    let sup = spawn(&reg, &conn);
    sup.flush().await;
    conn.sink(conn.last(a))
        .send(GatewayEvent::Closed(CloseReason::from_close_code(1006)));
    sup.flush().await;
    for _ in 0..50 {
        if conn.count(a) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    sup.flush().await;
    assert_eq!(conn.count(a), 2, "transient close must reconnect");
    assert_eq!(reg.bot_status(a), BotStatus::Active);
    sup.stop().await;
}

#[tokio::test]
async fn failing_registry_load_for_one_tenant_does_not_block_others() {
    let reg = Arc::new(FakeRegistry::default());
    let (a, b) = (tid(), tid());
    reg.put(a, TOK_A1, &[]);
    reg.edit(a, |r| r.fail_load = true);
    reg.put(b, TOK_B, &[]);
    let conn = Arc::new(FakeConnector::default());
    let sup = spawn(&reg, &conn);
    sup.flush().await;
    assert_eq!(conn.count(b), 1);
    assert_eq!(conn.count(a), 0);

    // When the database recovers, the retry connects A.
    reg.edit(a, |r| r.fail_load = false);
    for _ in 0..50 {
        if conn.count(a) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    sup.flush().await;
    assert_eq!(conn.count(a), 1);
    assert_eq!(conn.count(b), 1);
    sup.stop().await;
}

#[tokio::test]
async fn suspend_resume_and_delete() {
    let reg = Arc::new(FakeRegistry::default());
    let (a, b) = (tid(), tid());
    reg.put(a, TOK_A1, &[]);
    reg.put(b, TOK_B, &[]);
    let conn = Arc::new(FakeConnector::default());
    let sup = spawn(&reg, &conn);
    sup.flush().await;
    let first = conn.last(a);
    let ib = conn.last(b);

    reg.edit(a, |r| r.tenant_status = TenantStatus::Suspended);
    sup.notify(SupervisorEvent::Suspended(a));
    sup.flush().await;
    assert!(conn.is_down(first));
    assert_ne!(sup.status(a).state, BotConnectionState::Connected);
    assert_ne!(sup.status(a).state, BotConnectionState::Connecting);
    // An event of the suspended connection must not bring it back online.
    conn.sink(first).send(GatewayEvent::Ready {
        bot_user_id: "1".into(),
    });
    sup.flush().await;
    assert_ne!(sup.status(a).state, BotConnectionState::Connected);

    reg.edit(a, |r| r.tenant_status = TenantStatus::Active);
    sup.notify(SupervisorEvent::Resumed(a));
    sup.flush().await;
    assert_eq!(conn.count(a), 2);
    let second = conn.last(a);
    conn.sink(second).send(GatewayEvent::Ready {
        bot_user_id: "1".into(),
    });
    sup.flush().await;
    assert_eq!(sup.status(a).state, BotConnectionState::Connected);

    // Delete: disconnect and forget.
    reg.rows.lock().unwrap().remove(&a);
    sup.notify(SupervisorEvent::Deleted(a));
    sup.flush().await;
    assert!(conn.is_down(second));
    assert_eq!(sup.status(a).state, BotConnectionState::NotRegistered);
    assert!(sup.api(a).is_none());
    conn.sink(second).send(GatewayEvent::GuildCreate {
        guild_id: "g".into(),
        name: "x".into(),
    });
    sup.flush().await;
    assert_eq!(sup.status(a).state, BotConnectionState::NotRegistered);
    assert!(sup.status(a).guilds.is_empty());

    // B was never affected.
    assert!(!conn.is_down(ib));
    assert_eq!(conn.count(b), 1);
    sup.stop().await;
}

#[tokio::test]
async fn guild_tracking_and_command_reregistration() {
    let reg = Arc::new(FakeRegistry::default());
    let a = tid();
    reg.put(a, TOK_A1, &["g1", "g2"]);
    let conn = Arc::new(FakeConnector::default());
    let sup = spawn(&reg, &conn);
    sup.flush().await;
    let i = conn.last(a);
    let sink = conn.sink(i);
    sink.send(GatewayEvent::Ready {
        bot_user_id: "1".into(),
    });
    sink.send(GatewayEvent::GuildCreate {
        guild_id: "g1".into(),
        name: "Allowed".into(),
    });
    sink.send(GatewayEvent::GuildCreate {
        guild_id: "g9".into(),
        name: "Not allowed".into(),
    });
    sup.flush().await;
    let mut ids: Vec<_> = sup.status(a).guilds.into_iter().map(|g| g.id).collect();
    ids.sort();
    assert_eq!(ids, vec!["g1".to_owned(), "g9".to_owned()]);

    sink.send(GatewayEvent::GuildDelete {
        guild_id: "g9".into(),
    });
    sup.flush().await;
    let ids: Vec<_> = sup.status(a).guilds.into_iter().map(|g| g.id).collect();
    assert_eq!(ids, vec!["g1".to_owned()]);

    // Allow-list: g2 removed, g3 added -> register in g1+g3, clear g2.
    reg.edit(a, |r| r.guilds = vec!["g1".into(), "g3".into()]);
    sup.notify(SupervisorEvent::GuildsChanged(a));
    sup.flush().await;
    let calls = conn.commands(i);
    assert_eq!(calls.len(), 1, "{calls:?}");
    let (mut register, clear) = calls[0].clone();
    register.sort();
    assert_eq!(register, vec!["g1".to_owned(), "g3".to_owned()]);
    assert_eq!(clear, vec!["g2".to_owned()]);
    assert_eq!(conn.count(a), 1, "allow-list change must not reconnect");
    sup.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn supervisor_logs_never_contain_tokens() {
    let logs = Capture::default();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(logs.clone());
    let reg = Arc::new(FakeRegistry::default());
    let (a, b, c) = (tid(), tid(), tid());
    reg.put(a, TOK_A1, &["g1"]);
    reg.put(b, TOK_B, &[]);
    reg.put(c, TOK_C, &[]);
    let conn = Arc::new(FakeConnector::default());
    let sup = spawn(&reg, &conn);
    sup.flush().await;
    conn.sink(conn.last(a))
        .send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
    conn.sink(conn.last(b))
        .send(GatewayEvent::Closed(CloseReason::DisallowedIntents));
    conn.sink(conn.last(c))
        .send(GatewayEvent::Closed(CloseReason::Other("reset".into())));
    reg.edit(a, |r| {
        r.token = TOK_A2.into();
        r.bot_status = BotStatus::Active;
    });
    sup.notify(SupervisorEvent::BotChanged(a));
    sup.notify(SupervisorEvent::Suspended(b));
    sup.flush().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    sup.stop().await;
    let text = logs.text();
    assert!(!text.trim().is_empty(), "expected some supervisor logs");
    assert_no_token(&text);
}

// ------------------------------------------------------- log capture

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<String>>);

impl Capture {
    fn text(&self) -> String {
        self.0.lock().unwrap().clone()
    }
}

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, " {}={:?}", field.name(), value);
    }
}

impl tracing::Subscriber for Capture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let mut f = Fields(String::new());
        attrs.record(&mut f);
        self.0.lock().unwrap().push_str(&f.0);
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        let mut f = Fields(String::new());
        values.record(&mut f);
        self.0.lock().unwrap().push_str(&f.0);
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut f = Fields(format!("\n{}", event.metadata().level()));
        event.record(&mut f);
        self.0.lock().unwrap().push_str(&f.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
