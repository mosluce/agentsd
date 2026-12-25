//! Blind acceptance tests (round 1) for inbound-ingress-split tasks 3.1-3.3:
//! the LINE webhook saves events to the inbound queue before answering, and
//! the LINE [`Dispatcher`] handles claimed events as an [`InboundDispatch`]
//! (inbound-ingress spec: "先保存再確認", "每個事件最多處理一次"; line-channel
//! spec: "webhook 簽章驗證", "重新啟動期間的 LINE 事件"; design D2/D5).
//!
//! Written from the specs and the crate's public API only.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_line::api::LineApi;
use agents_channel_line::buffer::{AttachmentBuffer, BUFFER_MAX_PER_KEY, BUFFER_TTL};
use agents_channel_line::departures::Departures;
use agents_channel_line::dispatch::{
    DispatchDeps, Dispatcher, NOTICE_INTERVAL, NoticeLimiter, TenantHandlers,
};
use agents_channel_line::replies::PendingReplies;
use agents_channel_line::resolver::StoreLineResolver;
use agents_channel_line::testing::{FakeLineApi, inbound, json, sign, webhook_body};
use agents_channel_line::webhook::{
    CONNECTION, PAYLOAD_V, SIGNATURE_HEADER, inbound_id, ingress_router,
};
use agents_channel_line::{KIND, WEBHOOK_PATH};
use agents_core::channel::{Author, ChannelError, ConversationRef, InboundHandler, InboundMessage};
use agents_core::inbound::{DispatchOutcome, InboundDispatch};
use agents_core::testing::agent_spec;
use agents_core::{AgentKey, TenantId};
use agents_store::testing::register_test_agents;
use agents_store::{ClaimedInboundEvent, InboundSource, LineCodeKind, Store};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Utc;
use serde_json::Value;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::sync::Notify;
use tower::ServiceExt;

const SECRET: &str = "inbound-acceptance-secret-0123456";

// ---------------------------------------------------------------------------
// Webhook helpers
// ---------------------------------------------------------------------------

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

async fn post(router: &axum::Router, events: &[Value]) -> StatusCode {
    let body = webhook_body(events);
    post_raw(router, &body, Some(&sign(SECRET.as_bytes(), &body))).await
}

/// Claims every claimable event (one round per chat each time).
async fn claim_all(store: &Store) -> Vec<ClaimedInboundEvent> {
    let mut out = Vec::new();
    while let Some(e) = store
        .inbound_events()
        .claim_next("tester", chrono::Duration::seconds(60), Utc::now())
        .await
        .expect("claim")
    {
        out.push(e);
    }
    out
}

fn group_mention(id: &str, group: &str, user: &str, rest: &str) -> Value {
    json::text(
        id,
        json::group_source(group, user),
        &format!("m-{id}"),
        &format!("rt-{id}"),
        &format!("@OA {rest}"),
        Some((0, 3)),
    )
}

fn dm_text(id: &str, user: &str, text: &str) -> Value {
    json::text(
        id,
        json::user_source(user),
        &format!("m-{id}"),
        &format!("rt-{id}"),
        text,
        None,
    )
}

// ---------------------------------------------------------------------------
// Webhook -> inbound queue
// ---------------------------------------------------------------------------

#[tokio::test]
async fn signed_webhook_with_two_events_saves_both_as_pending() {
    let store = Store::open_in_memory().await.unwrap();
    let router = ingress_router(SECRET, &store, None);

    let g = group_mention("evG1", "Cgroup1", "U1", "hello");
    let d = dm_text("evD1", "Uuser1", "hi there");
    assert_eq!(post(&router, &[g, d]).await, StatusCode::OK);

    let mut claimed = claim_all(&store).await;
    claimed.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(claimed.len(), 2, "both events saved and claimable");

    let ids: Vec<&str> = claimed.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, vec!["line:evD1", "line:evG1"]);
    assert_eq!(inbound_id("evG1"), "line:evG1");

    let dm = &claimed[0];
    let grp = &claimed[1];
    assert_eq!(grp.chat_key, "line:group:Cgroup1");
    assert_eq!(dm.chat_key, "line:user:Uuser1");
    for e in &claimed {
        assert_eq!(e.source, InboundSource::Line);
        assert_eq!(e.kind, "message");
        assert_eq!(e.connection, CONNECTION);
        assert_eq!(e.connection, "line");
        assert_eq!(e.payload_v, 1);
        assert_eq!(e.payload_v, PAYLOAD_V);
        assert_eq!(e.event_ts_ms, 1_762_560_000_000);
        let v: Value = serde_json::from_str(&e.payload).expect("payload is the event JSON");
        assert_eq!(
            v["webhookEventId"].as_str().unwrap(),
            e.id.trim_start_matches("line:")
        );
    }
    let gv: Value = serde_json::from_str(&grp.payload).unwrap();
    assert_eq!(gv["message"]["text"], "@OA hello");
}

#[tokio::test]
async fn non_message_event_kind_is_the_raw_type() {
    let store = Store::open_in_memory().await.unwrap();
    let router = ingress_router(SECRET, &store, None);
    assert_eq!(
        post(&router, &[json::join("evJ1", "Cjoin", "rt-j")]).await,
        StatusCode::OK
    );
    let claimed = claim_all(&store).await;
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].kind, "join");
    assert_eq!(claimed[0].chat_key, "line:group:Cjoin");
}

#[tokio::test]
async fn wrong_signature_is_401_and_nothing_saved() {
    let store = Store::open_in_memory().await.unwrap();
    let wake = Arc::new(Notify::new());
    let router = ingress_router(SECRET, &store, Some(wake.clone()));
    let body = webhook_body(&[group_mention("evX1", "Cg", "U1", "hello")]);

    let forged = sign(b"some-other-secret", &body);
    assert_eq!(
        post_raw(&router, &body, Some(&forged)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_raw(&router, &body, Some("not base64 !!")).await,
        StatusCode::UNAUTHORIZED
    );
    // Signature of a different body.
    let other = webhook_body(&[group_mention("evX2", "Cg", "U1", "other")]);
    assert_eq!(
        post_raw(&router, &body, Some(&sign(SECRET.as_bytes(), &other))).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(claim_all(&store).await.is_empty(), "nothing saved");
}

#[tokio::test]
async fn missing_signature_is_401_and_nothing_saved() {
    let store = Store::open_in_memory().await.unwrap();
    let router = ingress_router(SECRET, &store, None);
    let body = webhook_body(&[group_mention("evY1", "Cg", "U1", "hello")]);
    assert_eq!(
        post_raw(&router, &body, None).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(claim_all(&store).await.is_empty());
}

#[tokio::test]
async fn same_webhook_event_posted_twice_is_one_row() {
    let store = Store::open_in_memory().await.unwrap();
    let router = ingress_router(SECRET, &store, None);
    let ev = group_mention("evDup", "Cg", "U1", "hello");
    assert_eq!(
        post(&router, std::slice::from_ref(&ev)).await,
        StatusCode::OK
    );
    // LINE redelivery of the same webhookEventId.
    let mut again = ev.clone();
    again["deliveryContext"]["isRedelivery"] = Value::Bool(true);
    assert_eq!(post(&router, &[again]).await, StatusCode::OK);

    let claimed = claim_all(&store).await;
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, "line:evDup");
}

#[tokio::test]
async fn redelivery_after_the_event_was_handled_is_not_saved_again() {
    let store = Store::open_in_memory().await.unwrap();
    let router = ingress_router(SECRET, &store, None);
    let ev = group_mention("evOnce", "Cg", "U1", "hello");
    assert_eq!(
        post(&router, std::slice::from_ref(&ev)).await,
        StatusCode::OK
    );
    let claimed = claim_all(&store).await;
    assert_eq!(claimed.len(), 1);
    assert!(
        store
            .inbound_events()
            .finish(
                &claimed[0].id,
                "tester",
                agents_store::InboundOutcome::Done,
                Utc::now()
            )
            .await
            .unwrap()
    );
    assert_eq!(post(&router, &[ev]).await, StatusCode::OK);
    assert!(claim_all(&store).await.is_empty(), "handled at most once");
}

#[tokio::test]
async fn wake_is_notified_after_a_save() {
    let store = Store::open_in_memory().await.unwrap();
    let wake = Arc::new(Notify::new());
    let router = ingress_router(SECRET, &store, Some(wake.clone()));

    let notified = wake.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    assert_eq!(
        post(&router, &[group_mention("evW1", "Cg", "U1", "hello")]).await,
        StatusCode::OK
    );
    tokio::time::timeout(Duration::from_secs(2), notified)
        .await
        .expect("wake notified after the event was saved");
    assert_eq!(claim_all(&store).await.len(), 1);
}

#[tokio::test]
async fn wake_permit_is_left_for_a_consumer_not_yet_waiting() {
    // A consumer that is busy (not awaiting) when the event arrives must
    // still see it on its next wait.
    let store = Store::open_in_memory().await.unwrap();
    let wake = Arc::new(Notify::new());
    let router = ingress_router(SECRET, &store, Some(wake.clone()));
    assert_eq!(
        post(&router, &[group_mention("evW2", "Cg", "U1", "hello")]).await,
        StatusCode::OK
    );
    tokio::time::timeout(Duration::from_millis(500), wake.notified())
        .await
        .expect("a permit is stored for the next wait");
}

struct FileDb {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl FileDb {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.db");
        Self { _dir: dir, path }
    }
}

#[tokio::test]
async fn store_failure_is_500() {
    let db = FileDb::new();
    let store = Store::open(&db.path).await.expect("store");
    let router = ingress_router(SECRET, &store, None);

    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&db.path)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await
        .unwrap();
    sqlx::query("DROP TABLE inbound_events")
        .execute(&pool)
        .await
        .expect("drop table");
    pool.close().await;

    assert_eq!(
        post(&router, &[group_mention("evF1", "Cg", "U1", "hello")]).await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

// ---------------------------------------------------------------------------
// Dispatcher as InboundDispatch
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
        _owner: &Author,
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

struct Fx {
    store: Store,
    disp: Arc<dyn InboundDispatch>,
    log: Log,
    api: Arc<FakeLineApi>,
}

async fn fixture() -> Fx {
    let api = Arc::new(FakeLineApi::new());
    let dyn_api: Arc<dyn LineApi> = api.clone();
    let store = Store::open_in_memory().await.unwrap();
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let disp = Dispatcher::new(DispatchDeps {
        api: dyn_api.clone(),
        store: store.clone(),
        resolver: Arc::new(StoreLineResolver::new(store.clone())),
        handlers: Arc::new(Handlers { log: log.clone() }),
        buffer: Arc::new(AttachmentBuffer::new(BUFFER_TTL, BUFFER_MAX_PER_KEY)),
        replies: Arc::new(PendingReplies::new(Duration::from_secs(50))),
        notices: Arc::new(NoticeLimiter::new(NOTICE_INTERVAL)),
        departures: Arc::new(Departures::new(store.clone(), dyn_api)),
        max_groups: 500,
        max_groups_per_tenant: 20,
        console_url: "https://agents.example.com".to_owned(),
        now: Arc::new(Utc::now),
    });
    Fx {
        store,
        disp: Arc::new(disp),
        log,
        api,
    }
}

/// A claimed group `group` bound to a new tenant's agent.
async fn bound_group(store: &Store, owner: &str, group: &str) -> (TenantId, AgentKey) {
    let t = store
        .operator()
        .create_tenant("Acme", owner)
        .await
        .unwrap()
        .id;
    let mut spec = agent_spec("assistant");
    spec.tenant_id = t;
    spec.key = AgentKey::derive(t, &spec.id);
    let key = spec.key;
    register_test_agents(store, &[spec]).await.unwrap();
    let code = store
        .tenant(t)
        .create_line_code(LineCodeKind::Group, owner, Utc::now())
        .await
        .unwrap()
        .code;
    let r = store
        .operator()
        .redeem_group_code(&code, group, "Team", 500, 20, Utc::now())
        .await
        .unwrap();
    assert!(
        matches!(r, agents_store::GroupRedeem::Claimed { .. }),
        "{r:?}"
    );
    store
        .tenant(t)
        .bind_channel(KIND, group, key, owner)
        .await
        .unwrap();
    (t, key)
}

async fn wait_for(log: &Log, n: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while log.lock().unwrap().len() < n {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {n} handler calls"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn claimed_group_mention_is_handled_once_with_its_text() {
    let fx = fixture().await;
    let (t, _key) = bound_group(&fx.store, "owner-1", "Cbound").await;

    // Through the real webhook -> queue -> claim path.
    let router = ingress_router(SECRET, &fx.store, None);
    assert_eq!(
        post(&router, &[group_mention("evM1", "Cbound", "U1", "hello")]).await,
        StatusCode::OK
    );
    let mut claimed = claim_all(&fx.store).await;
    assert_eq!(claimed.len(), 1);
    let c = claimed.remove(0);
    let ev = agents_core::inbound::InboundEvent {
        id: c.id,
        kind: c.kind,
        connection: c.connection,
        chat_key: c.chat_key,
        event_ts_ms: c.event_ts_ms,
        received_at: c.received_at,
        payload_v: c.payload_v,
        payload: c.payload,
    };

    let outcome = fx.disp.dispatch(ev).await;
    assert_eq!(outcome, DispatchOutcome::Done);
    wait_for(&fx.log, 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let log = fx.log.lock().unwrap().clone();
    assert_eq!(log.len(), 1, "exactly one handler call");
    assert_eq!(log[0].0, t);
    assert_eq!(log[0].1.text, "hello");
    assert_eq!(log[0].1.conversation.channel_kind, KIND);
    assert_eq!(log[0].1.conversation.channel_key, "Cbound");
}

#[tokio::test]
async fn testing_inbound_helper_dispatches_like_a_claimed_event() {
    let fx = fixture().await;
    let (t, _) = bound_group(&fx.store, "owner-2", "Cbound2").await;
    let ev = inbound(&group_mention("evM2", "Cbound2", "U1", "ping"), Utc::now());
    assert_eq!(ev.payload_v, 1);
    assert_eq!(ev.chat_key, "line:group:Cbound2");
    assert_eq!(fx.disp.dispatch(ev).await, DispatchOutcome::Done);
    wait_for(&fx.log, 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let log = fx.log.lock().unwrap().clone();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].0, t);
    assert_eq!(log[0].1.text, "ping");
}

#[tokio::test]
async fn unknown_payload_version_is_skipped_without_handling() {
    let fx = fixture().await;
    bound_group(&fx.store, "owner-3", "Cbound3").await;
    let mut ev = inbound(&group_mention("evV2", "Cbound3", "U1", "hello"), Utc::now());
    ev.payload_v = 2;
    let outcome = fx.disp.dispatch(ev).await;
    assert!(
        matches!(outcome, DispatchOutcome::Skipped(_)),
        "{outcome:?}"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fx.log.lock().unwrap().is_empty());
    assert!(
        fx.api.sent_texts().is_empty(),
        "nothing sent for a skipped event"
    );
}

#[tokio::test]
async fn garbage_payload_is_skipped_without_handling() {
    let fx = fixture().await;
    bound_group(&fx.store, "owner-4", "Cbound4").await;
    for garbage in ["not json at all", "{}", "{\"type\":\"message\"}", "[]", ""] {
        let mut ev = inbound(
            &group_mention("evBad", "Cbound4", "U1", "hello"),
            Utc::now(),
        );
        ev.payload = garbage.to_owned();
        let outcome = fx.disp.dispatch(ev).await;
        assert!(
            matches!(outcome, DispatchOutcome::Skipped(_)),
            "{garbage:?} -> {outcome:?}"
        );
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fx.log.lock().unwrap().is_empty());
    assert!(fx.api.sent_texts().is_empty());
}
