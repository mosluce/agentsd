//! Acceptance tests for durable LINE events over the inbound queue
//! (line-channel spec: "webhook 簽章驗證", "重新啟動期間的 LINE 事件",
//! "LINE 事件保存的資料"; inbound-ingress-split D1-D5).
//!
//! The webhook saves events to `inbound_events`; the worker's consumer
//! (a later part of the change) claims them and hands each to
//! [`LineService::dispatcher`]. These tests stand in for the consumer with
//! [`consume`]: claim, dispatch, finish. A restart is simulated by starting
//! a new [`LineService`] over the same database file. The replay age limit,
//! lease expiry and pruning belong to the consumer and are tested there.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_line::dispatch::TenantHandlers;
use agents_channel_line::testing::{
    Call, FakeLineApi, FakeState, SentVia, json, sign, webhook_body,
};
use agents_channel_line::webhook::{SIGNATURE_HEADER, ingress_router};
use agents_channel_line::{DM_CHANNEL_KEY, KIND, LineService, LineServiceDeps, WEBHOOK_PATH};
use agents_core::channel::{
    ChannelError, ConversationRef, InboundHandler, InboundMessage, InboundRoute, OutboundContext,
    OutboundMessage, OutboundPurpose, OutboundTarget,
};
use agents_core::config::{LineConfig, LineSettings};
use agents_core::inbound::{DispatchOutcome, InboundDispatch, InboundEvent};
use agents_core::testing::agent_spec;
use agents_core::{AgentKey, TenantId};
use agents_store::testing::register_test_agents;
use agents_store::{InboundOutcome, LineCodeKind, Store};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::sync::watch;
use tower::ServiceExt;

const SECRET: &str = "test-channel-secret-0123456789ab";
const TOKEN: &str = "test-access-token";
const CONSOLE: &str = "https://agents.example.com";
/// Base event time of the fixtures (ms); every test offsets from it.
const T0: i64 = 1_762_560_000_000;

// ---------------------------------------------------------------------------
// Recording handlers
// ---------------------------------------------------------------------------

type Log = Arc<Mutex<Vec<(TenantId, InboundMessage)>>>;

struct Recorder {
    tenant: TenantId,
    log: Log,
}

#[async_trait]
impl InboundHandler for Recorder {
    async fn handle(&self, msg: InboundMessage) {
        self.log.lock().unwrap().push((self.tenant, msg));
    }

    async fn reset_direct_conversation(
        &self,
        _owner: &agents_core::channel::Author,
        _conversation: ConversationRef,
    ) -> Result<(), ChannelError> {
        Ok(())
    }

    async fn reset_conversation(&self, _conversation: ConversationRef) -> Result<(), ChannelError> {
        Ok(())
    }
}

struct Handlers {
    log: Log,
}

impl TenantHandlers for Handlers {
    fn handler(&self, tenant: TenantId) -> Arc<dyn InboundHandler> {
        Arc::new(Recorder {
            tenant,
            log: self.log.clone(),
        })
    }
}

fn new_log() -> Log {
    Arc::new(Mutex::new(Vec::new()))
}

fn texts(log: &Log) -> Vec<String> {
    log.lock()
        .unwrap()
        .iter()
        .map(|(_, m)| m.text.clone())
        .collect()
}

/// Waits (up to 5 s) until `log` holds at least `n` messages.
async fn wait_for(log: &Log, n: usize) {
    for _ in 0..250 {
        if log.lock().unwrap().len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("expected {n} handled messages, got {:?}", texts(log));
}

/// Lets background work settle.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(200)).await;
}

// ---------------------------------------------------------------------------
// Database file, direct SQL
// ---------------------------------------------------------------------------

struct Db {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agents.db");
        Self { _dir: dir, path }
    }

    /// A new connection to the file, as a restarted process would open it.
    async fn open(&self) -> Store {
        Store::open(&self.path).await.expect("store")
    }

    async fn sql(&self) -> SqlitePool {
        sql_pool(&self.path).await
    }
}

async fn sql_pool(path: &Path) -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("sql pool")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    id: String,
    source: String,
    kind: String,
    connection: String,
    chat_key: String,
    event_ts_ms: i64,
    payload_v: i64,
    payload: Option<String>,
    state: String,
    finished_at: Option<String>,
}

type RawRow = (
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
    Option<String>,
    String,
    Option<String>,
);

async fn rows(pool: &SqlitePool) -> Vec<Row> {
    sqlx::query_as::<_, RawRow>(
        "SELECT id, source, kind, connection, chat_key, event_ts_ms, payload_v, payload, state,
                finished_at
         FROM inbound_events ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .expect("select")
    .into_iter()
    .map(
        |(
            id,
            source,
            kind,
            connection,
            chat_key,
            event_ts_ms,
            payload_v,
            payload,
            state,
            finished_at,
        )| Row {
            id,
            source,
            kind,
            connection,
            chat_key,
            event_ts_ms,
            payload_v,
            payload,
            state,
            finished_at,
        },
    )
    .collect()
}

async fn row(pool: &SqlitePool, id: &str) -> Option<Row> {
    rows(pool).await.into_iter().find(|r| r.id == id)
}

/// Moves the receipt time of `id` to `at` (a long drain).
async fn set_received_at(pool: &SqlitePool, id: &str, at: DateTime<Utc>) {
    let done = sqlx::query("UPDATE inbound_events SET received_at = ? WHERE id = ?")
        .bind(at)
        .bind(id)
        .execute(pool)
        .await
        .expect("update");
    assert_eq!(done.rows_affected(), 1, "no row {id}");
}

/// Stands in for the worker's consumer: claims every claimable event, hands
/// it to `dispatcher` and finishes it. Returns the outcomes.
async fn consume(store: &Store, dispatcher: &Arc<dyn InboundDispatch>) -> Vec<DispatchOutcome> {
    let q = store.inbound_events();
    let mut out = Vec::new();
    while let Some(c) = q
        .claim_next("worker", chrono::TimeDelta::seconds(60), Utc::now())
        .await
        .expect("claim")
    {
        let id = c.id.clone();
        let outcome = dispatcher
            .dispatch(InboundEvent {
                id: c.id,
                kind: c.kind,
                connection: c.connection,
                chat_key: c.chat_key,
                event_ts_ms: c.event_ts_ms,
                received_at: c.received_at,
                payload_v: c.payload_v,
                payload: c.payload,
            })
            .await;
        let end = match outcome {
            DispatchOutcome::Done => InboundOutcome::Done,
            DispatchOutcome::Skipped(_) => InboundOutcome::Skipped,
        };
        q.finish(&id, "worker", end, Utc::now())
            .await
            .expect("finish");
        out.push(outcome);
    }
    out
}

// ---------------------------------------------------------------------------
// Service over a database file ("a process")
// ---------------------------------------------------------------------------

struct Proc {
    svc: Arc<LineService>,
    store: Store,
    api: Arc<FakeLineApi>,
    router: axum::Router,
    log: Log,
    _stop: watch::Sender<bool>,
}

fn settings() -> LineSettings {
    LineSettings::new(
        SECRET,
        TOKEN,
        &LineConfig {
            enabled: true,
            max_groups: 50,
            max_groups_per_tenant: 10,
            reply_window_secs: 50,
            replay_max_age_secs: 1800,
            event_retention_days: 7,
            history_runs: 10,
        },
    )
}

/// Starts a service on `store` with its handlers attached.
async fn start(store: Store) -> Proc {
    let mut state = FakeState::default();
    state.member_counts.insert("Cg1".into(), 5);
    let api = Arc::new(FakeLineApi::with_state(state));
    let (stop, stop_rx) = watch::channel(false);
    let svc = LineService::start(
        LineServiceDeps {
            settings: settings(),
            api: api.clone(),
            store: store.clone(),
            console_url: CONSOLE.into(),
            data_base: "http://127.0.0.1:9".into(),
        },
        stop_rx,
    )
    .await
    .expect("service");
    let router = svc.webhook_router();
    let log = new_log();
    svc.attach(Arc::new(Handlers { log: log.clone() }));
    Proc {
        svc,
        store,
        api,
        router,
        log,
        _stop: stop,
    }
}

impl Proc {
    async fn consume(&self) -> Vec<DispatchOutcome> {
        consume(&self.store, &self.svc.dispatcher()).await
    }
}

async fn post(router: &axum::Router, events: &[Value]) -> StatusCode {
    let body = webhook_body(events);
    post_raw(router, &body, Some(&sign(SECRET.as_bytes(), &body))).await
}

async fn post_raw(router: &axum::Router, body: &[u8], signature: Option<&str>) -> StatusCode {
    let mut req = Request::builder()
        .method("POST")
        .uri(WEBHOOK_PATH)
        .header("content-type", "application/json");
    if let Some(sig) = signature {
        req = req.header(SIGNATURE_HEADER, sig);
    }
    let req = req.body(Body::from(body.to_vec())).unwrap();
    router.clone().oneshot(req).await.unwrap().status()
}

// ---------------------------------------------------------------------------
// Tenants, groups, links
// ---------------------------------------------------------------------------

async fn tenant_with_agent(store: &Store, name: &str, owner: &str) -> (TenantId, AgentKey) {
    let t = store
        .operator()
        .create_tenant(name, owner)
        .await
        .expect("tenant")
        .id;
    let mut spec = agent_spec("assistant");
    spec.tenant_id = t;
    spec.key = AgentKey::derive(t, &spec.id);
    let key = spec.key;
    register_test_agents(store, &[spec]).await.expect("agent");
    (t, key)
}

/// A claimed group `group` bound to the tenant's agent.
async fn bound_group(store: &Store, owner: &str, group: &str) -> (TenantId, AgentKey) {
    let (t, key) = tenant_with_agent(store, "Acme", owner).await;
    let code = store
        .tenant(t)
        .create_line_code(LineCodeKind::Group, owner, Utc::now())
        .await
        .expect("code")
        .code;
    let r = store
        .operator()
        .redeem_group_code(&code, group, "Team", 500, 20, Utc::now())
        .await
        .expect("redeem");
    assert!(
        matches!(r, agents_store::GroupRedeem::Claimed { .. }),
        "{r:?}"
    );
    store
        .tenant(t)
        .bind_channel(KIND, group, key, owner)
        .await
        .expect("bind");
    (t, key)
}

/// A tenant whose owner linked `line_user`, with a default agent.
async fn linked_owner(store: &Store, owner: &str, line_user: &str) -> (TenantId, AgentKey) {
    let (t, key) = tenant_with_agent(store, "Solo", owner).await;
    store
        .tenant(t)
        .set_default_agent(Some(key))
        .await
        .expect("default agent");
    agents_store::testing::bind_line(store, owner, line_user, "LINE name").await;
    (t, key)
}

/// `@OA <rest>` in `group` from `U1`, at event time `T0 + offset_ms`.
fn mention(id: &str, group: &str, rest: &str, offset_ms: i64) -> Value {
    json::at(
        json::text(
            id,
            json::group_source(group, "U1"),
            &format!("m-{id}"),
            &format!("rt-{id}"),
            &format!("@OA {rest}"),
            Some((0, 3)),
        ),
        T0 + offset_ms,
    )
}

fn dm(id: &str, user: &str, text: &str) -> Value {
    json::text(
        id,
        json::user_source(user),
        &format!("m-{id}"),
        &format!("rt-{id}"),
        text,
        None,
    )
}

fn redelivered(mut v: Value) -> Value {
    v["deliveryContext"]["isRedelivery"] = Value::Bool(true);
    v
}

fn group_conv(group: &str) -> ConversationRef {
    ConversationRef {
        channel_kind: KIND.to_owned(),
        channel_key: group.to_owned(),
        conversation_key: group.to_owned(),
    }
}

fn reply_ctx(agent: AgentKey) -> OutboundContext {
    OutboundContext {
        purpose: OutboundPurpose::Reply,
        agent: Some(agent),
    }
}

// ===========================================================================
// webhook 簽章驗證
// ===========================================================================

/// Scenario: 偽造的 webhook — 401, no run, nothing written.
#[tokio::test]
async fn forged_or_unsigned_webhook_is_401_and_writes_nothing() {
    let db = Db::new();
    let store = db.open().await;
    bound_group(&store, "d-owner", "Cg1").await;
    let p = start(store).await;
    let body = webhook_body(&[mention("ev-forged", "Cg1", "hi", 0)]);

    let wrong = sign(b"some-other-secret-0123456789abcd", &body);
    assert_eq!(
        post_raw(&p.router, &body, Some(&wrong)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_raw(&p.router, &body, Some("not-a-signature")).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_raw(&p.router, &body, None).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(p.consume().await.is_empty());
    assert!(p.log.lock().unwrap().is_empty(), "a run started");
    let saved = rows(&db.sql().await).await;
    assert!(saved.is_empty(), "rejected request saved: {saved:?}");
    // And it was not remembered as seen: the genuine one still runs.
    assert_eq!(
        post(&p.router, &[mention("ev-forged", "Cg1", "hi", 0)]).await,
        StatusCode::OK
    );
    assert_eq!(p.consume().await, [DispatchOutcome::Done]);
    wait_for(&p.log, 1).await;
}

/// Scenario: 正確的 webhook — the event is saved before the 200, with the
/// queue's routing fields, and handled only by the consumer.
#[tokio::test]
async fn correct_webhook_saves_the_event_before_answering_200() {
    let db = Db::new();
    let store = db.open().await;
    bound_group(&store, "d-owner", "Cg1").await;
    let p = start(store).await;
    let raw = mention("ev-ok", "Cg1", "hello", 0);
    assert_eq!(
        post(&p.router, std::slice::from_ref(&raw)).await,
        StatusCode::OK
    );

    // Already durable when the 200 came back.
    let saved = row(&db.sql().await, "line:ev-ok").await.expect("saved");
    assert_eq!(saved.state, "pending");
    assert_eq!(saved.source, "line");
    assert_eq!(saved.kind, "message");
    assert_eq!(saved.connection, "line");
    assert_eq!(saved.chat_key, "line:group:Cg1");
    assert_eq!(saved.event_ts_ms, T0);
    assert_eq!(saved.payload_v, 1);
    let payload: Value =
        serde_json::from_str(saved.payload.as_deref().expect("payload")).expect("payload json");
    assert_eq!(payload["webhookEventId"], "ev-ok");
    assert_eq!(payload["message"]["text"], "@OA hello");
    // Nothing handles it until it is claimed.
    settle().await;
    assert!(p.log.lock().unwrap().is_empty());
    assert_eq!(p.consume().await, [DispatchOutcome::Done]);
    wait_for(&p.log, 1).await;
    assert_eq!(texts(&p.log), vec!["hello".to_owned()]);
}

/// The ingress serves the route with the channel secret and the store
/// only (no access token, no LINE API).
#[tokio::test]
async fn ingress_route_saves_without_the_service() {
    let db = Db::new();
    let store = db.open().await;
    let r = ingress_router(SECRET.as_bytes(), &store, None);
    assert_eq!(
        post(&r, &[json::follow("ev-f", "Unew", "rt-f")]).await,
        StatusCode::OK
    );
    let saved = row(&db.sql().await, "line:ev-f").await.expect("saved");
    assert_eq!(saved.kind, "follow");
    assert_eq!(saved.chat_key, "line:user:Unew");
}

/// Scenario: 重複的事件 — the same event id twice in a short time: one run.
#[tokio::test]
async fn duplicate_event_starts_one_run() {
    let db = Db::new();
    let store = db.open().await;
    bound_group(&store, "d-owner", "Cg1").await;
    let p = start(store).await;
    let raw = mention("ev-dup", "Cg1", "once please", 0);

    let again = [redelivered(raw.clone())];
    let (a, b) = tokio::join!(
        post(&p.router, std::slice::from_ref(&raw)),
        post(&p.router, &again),
    );
    assert_eq!((a, b), (StatusCode::OK, StatusCode::OK));
    assert_eq!(p.consume().await.len(), 1);
    wait_for(&p.log, 1).await;
    // Once more, after it was handled.
    assert_eq!(
        post(&p.router, &[redelivered(raw.clone())]).await,
        StatusCode::OK
    );
    assert!(p.consume().await.is_empty());
    settle().await;
    assert_eq!(texts(&p.log), vec!["once please".to_owned()]);
}

/// Scenario: 重新啟動後重送的事件 — handled before the restart, redelivered
/// after it: not handled again.
#[tokio::test]
async fn event_redelivered_after_restart_is_not_handled_again() {
    let db = Db::new();
    let store = db.open().await;
    bound_group(&store, "d-owner", "Cg1").await;
    let raw = mention("ev-r", "Cg1", "before restart", 0);

    let p1 = start(store).await;
    assert_eq!(
        post(&p1.router, std::slice::from_ref(&raw)).await,
        StatusCode::OK
    );
    p1.consume().await;
    wait_for(&p1.log, 1).await;
    drop(p1);

    let p2 = start(db.open().await).await;
    assert_eq!(
        post(&p2.router, &[redelivered(raw.clone())]).await,
        StatusCode::OK
    );
    assert!(p2.consume().await.is_empty());
    settle().await;
    assert!(
        p2.log.lock().unwrap().is_empty(),
        "handled again: {:?}",
        texts(&p2.log)
    );
    assert!(p2.api.sent_texts().is_empty(), "{:?}", p2.api.sent_texts());
}

/// Scenario: 無法保存事件 — saving fails: 500, never 200, nothing handled.
#[tokio::test]
async fn unsavable_event_is_500() {
    let db = Db::new();
    let store = db.open().await;
    bound_group(&store, "d-owner", "Cg1").await;
    let p = start(store).await;
    let sql = db.sql().await;
    sqlx::query(
        "CREATE TRIGGER refuse_inbound_events BEFORE INSERT ON inbound_events
         BEGIN SELECT RAISE(ABORT, 'disk is broken'); END",
    )
    .execute(&sql)
    .await
    .expect("trigger");

    let status = post(&p.router, &[mention("ev-x", "Cg1", "lost?", 0)]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(p.consume().await.is_empty());
    assert!(rows(&sql).await.is_empty());

    // Once the database accepts writes again, LINE's retry goes through.
    sqlx::query("DROP TRIGGER refuse_inbound_events")
        .execute(&sql)
        .await
        .expect("drop trigger");
    assert_eq!(
        post(
            &p.router,
            &[redelivered(mention("ev-x", "Cg1", "lost?", 0))]
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(p.consume().await, [DispatchOutcome::Done]);
    wait_for(&p.log, 1).await;
}

/// Scenario: 無法保存事件 — one event of a body cannot be saved: no 200;
/// the redelivery saves the rest once.
#[tokio::test]
async fn partly_saved_body_is_500_and_its_redelivery_is_deduplicated() {
    let db = Db::new();
    let store = db.open().await;
    bound_group(&store, "d-owner", "Cg1").await;
    let p = start(store).await;
    let sql = db.sql().await;
    sqlx::query(
        "CREATE TRIGGER refuse_second BEFORE INSERT ON inbound_events
         WHEN NEW.id = 'line:ev-b'
         BEGIN SELECT RAISE(ABORT, 'disk is broken'); END",
    )
    .execute(&sql)
    .await
    .expect("trigger");
    let body = [
        mention("ev-a", "Cg1", "one", 0),
        mention("ev-b", "Cg1", "two", 1_000),
    ];
    assert_eq!(
        post(&p.router, &body).await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    sqlx::query("DROP TRIGGER refuse_second")
        .execute(&sql)
        .await
        .expect("drop trigger");
    let again: Vec<Value> = body.iter().cloned().map(redelivered).collect();
    assert_eq!(post(&p.router, &again).await, StatusCode::OK);
    assert_eq!(p.consume().await.len(), 2);
    wait_for(&p.log, 2).await;
    settle().await;
    assert_eq!(texts(&p.log), vec!["one", "two"]);
}

// ===========================================================================
// 重新啟動期間的 LINE 事件
// ===========================================================================

/// Scenario: drain 期間收到的訊息 — saved while the old worker drains,
/// handled by the new one; LINE refuses the old reply token, so the result
/// is pushed into the group.
#[tokio::test]
async fn message_during_drain_is_handled_after_restart_and_pushed() {
    let db = Db::new();
    let store = db.open().await;
    let (t, key) = bound_group(&store, "d-owner", "Cg1").await;

    let p1 = start(store).await;
    // The web listener is still up during the drain; nobody consumes.
    assert_eq!(
        post(
            &p1.router,
            &[mention("ev-drain", "Cg1", "are you there?", 0)]
        )
        .await,
        StatusCode::OK
    );
    settle().await;
    assert!(p1.log.lock().unwrap().is_empty(), "old process handled it");
    // The drain took a few minutes.
    let sql = db.sql().await;
    set_received_at(
        &sql,
        "line:ev-drain",
        Utc::now() - chrono::Duration::minutes(5),
    )
    .await;
    drop(p1);

    let p2 = start(db.open().await).await;
    assert_eq!(p2.consume().await, [DispatchOutcome::Done]);
    wait_for(&p2.log, 1).await;
    let (tenant, msg) = p2.log.lock().unwrap()[0].clone();
    assert_eq!(tenant, t);
    assert_eq!(msg.text, "are you there?");
    assert_eq!(msg.route, InboundRoute::Bound);
    assert_eq!(msg.conversation, group_conv("Cg1"));
    p2.api.clear_calls();
    // LINE no longer accepts the five-minute-old token; it is still tried
    // first (line-reply-first) and the refusal falls back to push.
    p2.api
        .state
        .lock()
        .unwrap()
        .refused_reply_tokens
        .insert("rt-ev-drain".into());

    p2.svc
        .channel(t)
        .send_with(
            OutboundTarget::Conversation(msg.conversation.clone()),
            OutboundMessage {
                text: "yes, back now".into(),
            },
            reply_ctx(key),
        )
        .await
        .expect("send");
    // The fake records only accepted replies.
    assert!(
        !p2.api
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Reply { .. })),
        "a refused reply was recorded as sent: {:?}",
        p2.api.calls()
    );
    assert_eq!(
        p2.api.sent_texts(),
        vec![(SentVia::Push("Cg1".into()), "yes, back now".into())]
    );
    assert_eq!(row(&sql, "line:ev-drain").await.expect("row").state, "done");
}

/// Scenario: drain 期間收到的訊息 — a short restart (within the reply
/// window) may still reply; either way the group gets exactly one answer.
#[tokio::test]
async fn message_during_short_restart_gets_exactly_one_answer() {
    let db = Db::new();
    let store = db.open().await;
    let (t, key) = bound_group(&store, "d-owner", "Cg1").await;
    let p1 = start(store).await;
    assert_eq!(
        post(&p1.router, &[mention("ev-short", "Cg1", "quick", 0)]).await,
        StatusCode::OK
    );
    drop(p1);

    let p2 = start(db.open().await).await;
    p2.consume().await;
    wait_for(&p2.log, 1).await;
    let msg = p2.log.lock().unwrap()[0].1.clone();
    p2.api.clear_calls();
    p2.svc
        .channel(t)
        .send_with(
            OutboundTarget::Conversation(msg.conversation),
            OutboundMessage {
                text: "answer".into(),
            },
            reply_ctx(key),
        )
        .await
        .expect("send");
    let sent = p2.api.sent_texts();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].1, "answer");
}

/// Scenario: 1:1 訊息 — a linked owner's 1:1 message during the restart is
/// handed to the tenant's default agent after it.
#[tokio::test]
async fn direct_message_during_restart_goes_to_default_agent() {
    let db = Db::new();
    let store = db.open().await;
    let (t, _key) = linked_owner(&store, "d-owner", "Uowner").await;
    let p1 = start(store).await;
    assert_eq!(
        post(&p1.router, &[dm("ev-dm", "Uowner", "remind me later")]).await,
        StatusCode::OK
    );
    settle().await;
    assert!(p1.log.lock().unwrap().is_empty());
    drop(p1);

    let p2 = start(db.open().await).await;
    p2.consume().await;
    wait_for(&p2.log, 1).await;
    let (tenant, msg) = p2.log.lock().unwrap()[0].clone();
    assert_eq!(tenant, t);
    assert_eq!(msg.route, InboundRoute::OwnerDirect);
    assert_eq!(msg.text, "remind me later");
    assert_eq!(
        msg.conversation,
        ConversationRef {
            channel_kind: KIND.to_owned(),
            channel_key: DM_CHANNEL_KEY.to_owned(),
            conversation_key: "d-owner".to_owned(),
        }
    );
    let saved = row(&db.sql().await, "line:ev-dm").await.expect("row");
    assert_eq!(saved.chat_key, "line:user:Uowner");
}

/// Scenario: 依事件時間順序 — @OA messages in one group during the restart
/// are handled in their original order.
#[tokio::test]
async fn messages_saved_during_restart_are_handled_in_order() {
    let db = Db::new();
    let store = db.open().await;
    bound_group(&store, "d-owner", "Cg1").await;
    let p1 = start(store).await;
    assert_eq!(
        post(
            &p1.router,
            &[
                mention("ev-o3", "Cg1", "first", 0),
                mention("ev-o2", "Cg1", "second", 1_000),
                mention("ev-o1", "Cg1", "third", 2_000),
            ]
        )
        .await,
        StatusCode::OK
    );
    drop(p1);

    let p2 = start(db.open().await).await;
    assert_eq!(p2.consume().await.len(), 3);
    wait_for(&p2.log, 3).await;
    settle().await;
    assert_eq!(texts(&p2.log), vec!["first", "second", "third"]);
}

// ===========================================================================
// LINE 事件保存的資料
// ===========================================================================

/// Scenario: 處理後清除內容 — once handled, only the routing fields and
/// times remain.
#[tokio::test]
async fn handled_event_keeps_no_content() {
    let db = Db::new();
    let store = db.open().await;
    bound_group(&store, "d-owner", "Cg1").await;
    let p = start(store).await;
    assert_eq!(
        post(&p.router, &[mention("ev-c", "Cg1", "secret words", 0)]).await,
        StatusCode::OK
    );
    p.consume().await;
    wait_for(&p.log, 1).await;
    let saved = row(&db.sql().await, "line:ev-c").await.expect("row");
    assert_eq!(saved.state, "done");
    assert!(saved.payload.is_none());
    assert!(saved.finished_at.is_some());
}

/// A payload the dispatcher cannot read is skipped, never handled.
#[tokio::test]
async fn unreadable_payload_is_skipped() {
    let db = Db::new();
    let store = db.open().await;
    bound_group(&store, "d-owner", "Cg1").await;
    let p = start(store).await;
    assert_eq!(
        post(&p.router, &[mention("ev-v", "Cg1", "hi", 0)]).await,
        StatusCode::OK
    );
    sqlx::query("UPDATE inbound_events SET payload_v = 99 WHERE id = 'line:ev-v'")
        .execute(&db.sql().await)
        .await
        .expect("update");
    assert_eq!(
        p.consume().await,
        [DispatchOutcome::Skipped("unknown_payload_version")]
    );
    settle().await;
    assert!(p.log.lock().unwrap().is_empty());
    assert_eq!(
        row(&db.sql().await, "line:ev-v").await.expect("row").state,
        "skipped"
    );
}
