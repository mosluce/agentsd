//! `POST /webhooks/line` (design D1; inbound-ingress-split D1, D2, D5).
//!
//! The handler reads the raw body, checks `X-Line-Signature` (HMAC-SHA256
//! of the body with the channel secret, base64) in constant time, answers
//! 401 on a mismatch, otherwise parses the events and saves each of them to
//! the inbound queue ([`InboundEventStore::insert_new`], id
//! `line:<webhookEventId>`) before answering. Ids already saved are not new:
//! that is the durable de-duplication, valid across restarts and processes.
//! When saving fails the answer is 500 (LINE may redeliver; what was saved
//! is deduplicated then); otherwise 200. Nothing is handled here: the
//! worker's consumer claims the saved events. In embedded mode the webhook
//! wakes it right away through an optional [`Notify`].
//!
//! The route needs only the channel secret and the store
//! ([`ingress_router`]), so the ingress process can serve it without the
//! access token.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_store::{InboundEventStore, InboundSource, NewInboundEvent, Store, StoreError};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine;
use bytes::Bytes;
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::Value;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio::sync::Notify;

use crate::events::{LineEvent, parse_events_with_raw};

/// Header carrying the signature.
pub const SIGNATURE_HEADER: &str = "x-line-signature";

/// `connection` of every LINE event in the inbound queue.
pub const CONNECTION: &str = "line";

/// Format version of the saved payload: the single event's raw LINE JSON.
pub const PAYLOAD_V: u32 = 1;

/// Inbound-queue id of the LINE event `webhook_event_id`.
pub fn inbound_id(webhook_event_id: &str) -> String {
    format!("line:{webhook_event_id}")
}

/// The ordering unit of a LINE event (inbound-ingress-split D4), from its
/// raw JSON: `line:group:<groupId>`, `line:room:<roomId>` or
/// `line:user:<userId>` (the mapping of migration 0031); `line:unknown` when
/// the source is missing or incomplete.
pub fn chat_key(raw: &Value) -> String {
    let source = raw.get("source");
    let field = |key: &str| {
        source
            .and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let key = match source.and_then(|s| s.get("type")).and_then(Value::as_str) {
        Some("group") => field("groupId").map(|id| format!("line:group:{id}")),
        Some("room") => field("roomId").map(|id| format!("line:room:{id}")),
        Some("user") => field("userId").map(|id| format!("line:user:{id}")),
        _ => None,
    };
    key.unwrap_or_else(|| "line:unknown".to_owned())
}

/// The inbound-queue row of a parsed event and its raw JSON (`raw`, as
/// [`parse_events_with_raw`] returns it). `kind` is the raw `type`
/// (`message`, `follow`, `join`, `memberJoined`, ...).
pub fn to_inbound(event: &LineEvent, raw: &str) -> NewInboundEvent {
    let value: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    NewInboundEvent {
        id: inbound_id(&event.webhook_event_id),
        source: InboundSource::Line,
        kind,
        connection: CONNECTION.to_owned(),
        chat_key: chat_key(&value),
        event_ts_ms: event.timestamp_ms,
        payload_v: PAYLOAD_V,
        payload: raw.to_owned(),
    }
}

/// Whether `signature` (the header value, base64) is the HMAC-SHA256 of
/// `body` under `channel_secret`. Constant time in the signature bytes;
/// any malformed input is `false`.
pub fn verify_signature(channel_secret: &[u8], body: &[u8], signature: &str) -> bool {
    let Ok(given) = base64::engine::general_purpose::STANDARD.decode(signature.trim()) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(channel_secret) else {
        return false;
    };
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    // `ct_eq` on slices of different lengths is false (length is public).
    expected.as_slice().ct_eq(given.as_slice()).into()
}

/// How often an invalid signature is logged at most.
const SIGNATURE_WARN_INTERVAL: Duration = Duration::from_secs(60);

struct Shared {
    state: WebhookState,
    last_signature_warn: Mutex<Option<Instant>>,
}

impl Shared {
    fn warn_bad_signature(&self, reason: &'static str) {
        let now = Instant::now();
        let mut last = self
            .last_signature_warn
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if last.is_none_or(|t| now.saturating_duration_since(t) >= SIGNATURE_WARN_INTERVAL) {
            *last = Some(now);
            tracing::warn!(
                reason,
                "rejected LINE webhook request with an invalid signature"
            );
        }
    }
}

/// The kind of a store error, for logs (never the content of an event).
pub(crate) fn store_error_class(e: &StoreError) -> &'static str {
    match e {
        StoreError::Database(_) => "database",
        StoreError::Migrate(_) => "migration",
        StoreError::Corrupt(_) => "corrupt data",
        _ => "other",
    }
}

async fn handle(State(shared): State<Arc<Shared>>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let Some(signature) = headers.get(SIGNATURE_HEADER).and_then(|v| v.to_str().ok()) else {
        shared.warn_bad_signature("missing signature");
        return StatusCode::UNAUTHORIZED;
    };
    if !verify_signature(&shared.state.channel_secret, &body, signature) {
        shared.warn_bad_signature("signature mismatch");
        return StatusCode::UNAUTHORIZED;
    }
    let events = match parse_events_with_raw(&body) {
        Ok(events) => events,
        Err(e) => {
            tracing::warn!(error = %e, "invalid LINE webhook body");
            return StatusCode::BAD_REQUEST;
        }
    };
    // One receipt time for the whole body: within it, the consumer orders
    // by event time.
    let received_at = Utc::now();
    let mut fresh = 0usize;
    for (event, raw) in &events {
        let row = to_inbound(event, raw);
        match shared.state.events.insert_new(&row, received_at).await {
            Ok(true) => fresh += 1,
            Ok(false) => tracing::debug!(
                webhook_event_id = %event.webhook_event_id,
                "duplicate LINE webhook event ignored"
            ),
            Err(e) => {
                tracing::warn!(
                    error = store_error_class(&e),
                    events = events.len(),
                    "could not save LINE webhook events; answering 500"
                );
                return StatusCode::INTERNAL_SERVER_ERROR;
            }
        }
    }
    if fresh > 0
        && let Some(wake) = &shared.state.wake
    {
        wake.notify_one();
    }
    StatusCode::OK
}

/// State of the webhook route.
pub struct WebhookState {
    /// The channel secret. Never logged.
    pub channel_secret: Vec<u8>,
    /// Where events are saved before the webhook answers.
    pub events: InboundEventStore,
    /// Woken after new events are saved (embedded mode: the consumer in
    /// the same process); `None` in the ingress process.
    pub wake: Option<Arc<Notify>>,
}

impl std::fmt::Debug for WebhookState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookState")
            .field("channel_secret", &"<redacted>")
            .field("wake", &self.wake.is_some())
            .finish_non_exhaustive()
    }
}

/// The route [`crate::WEBHOOK_PATH`] (POST only), to merge into a public
/// router. Invalid signatures are logged at warn level, at most once per
/// minute.
pub fn router(state: WebhookState) -> axum::Router {
    let shared = Arc::new(Shared {
        state,
        last_signature_warn: Mutex::new(None),
    });
    axum::Router::new()
        .route(crate::WEBHOOK_PATH, post(handle))
        .with_state(shared)
}

/// [`router`] from the channel secret and the store only (no access token
/// needed): what the ingress process serves.
pub fn ingress_router(
    channel_secret: impl Into<Vec<u8>>,
    store: &Store,
    wake: Option<Arc<Notify>>,
) -> axum::Router {
    router(WebhookState {
        channel_secret: channel_secret.into(),
        events: store.inbound_events(),
        wake,
    })
}

#[cfg(test)]
mod tests {
    use agents_store::{ClaimedInboundEvent, InboundOutcome, Store};
    use axum::body::Body;
    use axum::http::Request;
    use chrono::{SubsecRound, TimeDelta};
    use tower::ServiceExt;

    use super::*;
    use crate::events::{EventKind, Source, parse_stored_event};
    use crate::testing::{json as j, sign, webhook_body};

    const SECRET: &[u8] = b"channel-secret";

    async fn app() -> (axum::Router, Store, Arc<Notify>) {
        let store = Store::open_in_memory().await.unwrap();
        let wake = Arc::new(Notify::new());
        let router = ingress_router(SECRET, &store, Some(wake.clone()));
        (router, store, wake)
    }

    fn request(body: Vec<u8>, signature: Option<&str>) -> Request<Body> {
        let mut b = Request::post(crate::WEBHOOK_PATH).header("content-type", "application/json");
        if let Some(s) = signature {
            b = b.header("X-Line-Signature", s);
        }
        b.body(Body::from(body)).unwrap()
    }

    fn signed(body: Vec<u8>) -> Request<Body> {
        let sig = sign(SECRET, &body);
        request(body, Some(&sig))
    }

    /// Claims and finishes every pending event, in claim order.
    async fn take_all(store: &Store) -> Vec<ClaimedInboundEvent> {
        let q = store.inbound_events();
        let mut out = Vec::new();
        while let Some(e) = q
            .claim_next("test", TimeDelta::seconds(60), Utc::now())
            .await
            .unwrap()
        {
            q.finish(&e.id, "test", InboundOutcome::Done, Utc::now())
                .await
                .unwrap();
            out.push(e);
        }
        out
    }

    fn ids(events: &[ClaimedInboundEvent]) -> Vec<&str> {
        events.iter().map(|e| e.id.as_str()).collect()
    }

    /// Whether `wake` holds a permit (without waiting).
    async fn woken(wake: &Notify) -> bool {
        tokio::time::timeout(Duration::from_millis(20), wake.notified())
            .await
            .is_ok()
    }

    fn sample_body() -> Vec<u8> {
        webhook_body(&[
            j::text(
                "e1",
                j::group_source("C1", "U1"),
                "m1",
                "r1",
                "@OA hi",
                Some((0, 3)),
            ),
            j::join("e2", "C2", "r2"),
            j::follow("e3", "U3", "r3"),
        ])
    }

    #[test]
    fn signature_verification() {
        let body = br#"{"events":[]}"#;
        let sig = sign(SECRET, body);
        assert!(verify_signature(SECRET, body, &sig));
        assert!(!verify_signature(b"other", body, &sig));
        assert!(!verify_signature(SECRET, b"{\"events\":[ ]}", &sig));
        assert!(!verify_signature(SECRET, body, ""));
        assert!(!verify_signature(SECRET, body, "not base64!!"));
        // Right prefix, wrong length.
        let short = base64::engine::general_purpose::STANDARD.encode([0u8; 16]);
        assert!(!verify_signature(SECRET, body, &short));
        // Truncated valid signature.
        let mut raw = base64::engine::general_purpose::STANDARD
            .decode(&sig)
            .unwrap();
        raw.pop();
        let truncated = base64::engine::general_purpose::STANDARD.encode(raw);
        assert!(!verify_signature(SECRET, body, &truncated));
        // Empty secret still works as an HMAC key.
        let empty_sig = sign(b"", body);
        assert!(verify_signature(b"", body, &empty_sig));
    }

    #[test]
    fn chat_keys_follow_the_source() {
        assert_eq!(
            chat_key(&j::text(
                "e",
                j::group_source("C1", "U1"),
                "m",
                "r",
                "x",
                None
            )),
            "line:group:C1"
        );
        assert_eq!(
            chat_key(&j::text("e", j::user_source("U9"), "m", "r", "x", None)),
            "line:user:U9"
        );
        assert_eq!(
            chat_key(
                &serde_json::json!({"source": {"type": "room", "roomId": "R1", "userId": "U1"}})
            ),
            "line:room:R1"
        );
        for raw in [
            serde_json::json!({}),
            serde_json::json!({"source": {"type": "group"}}),
            serde_json::json!({"source": {"type": "user", "userId": ""}}),
            serde_json::json!({"source": {"type": "other", "userId": "U1"}}),
        ] {
            assert_eq!(chat_key(&raw), "line:unknown", "{raw}");
        }
    }

    #[tokio::test]
    async fn valid_signature_saves_every_event_before_200_and_wakes() {
        let (app, store, wake) = app().await;
        let before = Utc::now() - TimeDelta::seconds(1);
        let res = app.oneshot(signed(sample_body())).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(woken(&wake).await);
        // Saved before the answer.
        let saved = take_all(&store).await;
        assert_eq!(ids(&saved), ["line:e1", "line:e2", "line:e3"]);
        let summary: Vec<(&str, &str, &str, u32)> = saved
            .iter()
            .map(|e| {
                (
                    e.kind.as_str(),
                    e.connection.as_str(),
                    e.chat_key.as_str(),
                    e.payload_v,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("message", "line", "line:group:C1", 1),
                ("join", "line", "line:group:C2", 1),
                ("follow", "line", "line:user:U3", 1),
            ]
        );
        for e in &saved {
            assert_eq!(e.source, InboundSource::Line);
            assert_eq!(e.event_ts_ms, 1_762_560_000_000);
            assert!(e.received_at >= before.trunc_subsecs(0));
        }
        // The saved payload is the event's own JSON.
        let event = parse_stored_event(&saved[0].payload).unwrap();
        assert_eq!(event.webhook_event_id, "e1");
        assert_eq!(
            event.source,
            Source::Group {
                group_id: "C1".into(),
                user_id: Some("U1".into())
            }
        );
        assert!(matches!(
            parse_stored_event(&saved[1].payload).unwrap().kind,
            EventKind::Join { .. }
        ));
    }

    #[tokio::test]
    async fn unhandled_event_types_are_saved_with_their_type() {
        let (app, store, _wake) = app().await;
        let member_joined = serde_json::json!({
            "type": "memberJoined",
            "webhookEventId": "mj",
            "timestamp": 5,
            "source": {"type": "group", "groupId": "C7"},
            "deliveryContext": {"isRedelivery": false},
            "replyToken": "rt",
            "joined": {"members": []},
        });
        let res = app
            .oneshot(signed(webhook_body(&[member_joined])))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let saved = take_all(&store).await;
        assert_eq!(ids(&saved), ["line:mj"]);
        assert_eq!(saved[0].kind, "memberJoined");
        assert_eq!(saved[0].chat_key, "line:group:C7");
        assert_eq!(saved[0].event_ts_ms, 5);
    }

    #[tokio::test]
    async fn bad_or_missing_signature_is_401_and_saves_nothing() {
        let (app, store, wake) = app().await;
        let res = app
            .clone()
            .oneshot(request(sample_body(), None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let wrong = sign(b"wrong-secret", &sample_body());
        let res = app
            .clone()
            .oneshot(request(sample_body(), Some(&wrong)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let res = app
            .oneshot(request(sample_body(), Some("garbage")))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(take_all(&store).await.is_empty());
        assert!(!woken(&wake).await);
    }

    #[tokio::test]
    async fn duplicates_are_saved_once_and_do_not_wake() {
        let (app, store, wake) = app().await;
        let first = webhook_body(&[j::leave("dup", "C1"), j::leave("x1", "C1")]);
        let second = webhook_body(&[
            j::leave("dup", "C1"),
            j::leave("x2", "C1"),
            j::leave("x2", "C1"),
        ]);
        for body in [first.clone(), second] {
            let res = app.clone().oneshot(signed(body)).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
        }
        assert!(woken(&wake).await);
        assert_eq!(
            ids(&take_all(&store).await),
            ["line:dup", "line:x1", "line:x2"]
        );

        // A redelivery of handled events (a later process, same database):
        // 200, nothing new, no wake-up.
        let res = app.oneshot(signed(first)).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(!woken(&wake).await);
        assert!(take_all(&store).await.is_empty());
    }

    #[tokio::test]
    async fn without_a_wake_up_events_are_still_saved() {
        let store = Store::open_in_memory().await.unwrap();
        let app = ingress_router(SECRET, &store, None);
        let res = app.oneshot(signed(sample_body())).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(take_all(&store).await.len(), 3);
    }

    #[tokio::test]
    async fn invalid_json_with_valid_signature_is_400() {
        let (app, store, _wake) = app().await;
        let res = app
            .clone()
            .oneshot(signed(b"not json".to_vec()))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = app.oneshot(signed(b"{}".to_vec())).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(take_all(&store).await.is_empty());
    }

    #[tokio::test]
    async fn unsavable_events_are_500() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.db");
        let store = Store::open(&path).await.unwrap();
        let wake = Arc::new(Notify::new());
        let app = ingress_router(SECRET, &store, Some(wake.clone()));
        // Break the table behind the store's back.
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        sqlx::query("DROP TABLE inbound_events")
            .execute(&pool)
            .await
            .unwrap();
        let res = app.oneshot(signed(sample_body())).await.unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!woken(&wake).await);
    }

    #[tokio::test]
    async fn get_is_not_allowed() {
        let (app, _store, _wake) = app().await;
        let res = app
            .oneshot(
                Request::get(crate::WEBHOOK_PATH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn debug_hides_the_secret() {
        let state = WebhookState {
            channel_secret: b"super-secret-value".to_vec(),
            events: Store::open_in_memory().await.unwrap().inbound_events(),
            wake: None,
        };
        assert!(!format!("{state:?}").contains("super-secret-value"));
    }
}
