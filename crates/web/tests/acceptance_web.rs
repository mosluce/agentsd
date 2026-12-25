//! Acceptance tests for tasks 9.1 (public listener, graceful shutdown) and 9.2 / google-drive-connector "從 Discord 發起授權" (signed,
//! time-limited links bound to one agent).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agents_core::testing::TEST_TENANT_ID;
use agents_core::{AgentId, AgentKey, TenantId};
use agents_web::signed_link::{sign, verify};
use agents_web::{LinkError, LinkPayload, PublicRouter, WebServer};
use axum::Router;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::StatusCode;
use tokio::sync::oneshot;

const KEY: &[u8] = b"acceptance-link-signing-key";

fn agent(id: &str) -> AgentId {
    AgentId::new(id).unwrap()
}

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

// ---------------------------------------------------------------------------
// 9.1 listeners
// ---------------------------------------------------------------------------

struct Running {
    public: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), agents_web::WebError>>,
}

async fn start(public: PublicRouter) -> Running {
    let server = WebServer::bind("127.0.0.1:0", public, agents_web::WebSettings::default())
        .await
        .unwrap();
    let public = server.public_addr().unwrap();
    let (stop, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));
    Running {
        public,
        stop: Some(stop),
        handle,
    }
}

/// Graceful shutdown: a request already in flight when shutdown is triggered
/// still completes, and `run` returns afterwards.
#[tokio::test]
async fn graceful_shutdown_drains_in_flight_requests() {
    let (entered_tx, entered_rx) = oneshot::channel::<()>();
    let entered = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    let slow = Router::new().route(
        "/slow",
        get(move || {
            let entered = entered.clone();
            async move {
                if let Some(tx) = entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                "done"
            }
        }),
    );
    let mut r = start(PublicRouter::new().merge(slow)).await;

    let url = format!("http://{}/slow", r.public);
    let request = tokio::spawn(async move { reqwest::get(url).await?.text().await });
    entered_rx.await.unwrap();
    r.stop.take().unwrap().send(()).unwrap();

    let body = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .expect("in-flight request finishes")
        .unwrap()
        .expect("in-flight request is not cut off");
    assert_eq!(body, "done");
    tokio::time::timeout(Duration::from_secs(5), r.handle)
        .await
        .expect("server stops")
        .unwrap()
        .unwrap();
}

/// Once the cancellation future completes, the server stops and the
/// listener refuses new connections.
#[tokio::test]
async fn shutdown_refuses_new_connections() {
    let mut r =
        start(PublicRouter::new().merge(Router::new().route("/ok", get(|| async { "ok" })))).await;
    assert_eq!(
        reqwest::get(format!("http://{}/ok", r.public))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    drop(r.stop.take());
    tokio::time::timeout(Duration::from_secs(5), r.handle)
        .await
        .expect("server stops")
        .unwrap()
        .unwrap();
    let url = format!("http://{}/ok", r.public);
    assert!(reqwest::get(&url).await.is_err(), "{url}");
}

// ---------------------------------------------------------------------------
// 9.2 signed links
// ---------------------------------------------------------------------------

fn key(agent_id: &str) -> AgentKey {
    AgentKey::derive(TEST_TENANT_ID, &agent(agent_id))
}

fn link(agent_id: &str, user: &str, purpose: &str) -> LinkPayload {
    LinkPayload::new(
        TEST_TENANT_ID,
        key(agent_id),
        user,
        purpose,
        at(10_000),
        Duration::from_secs(600),
    )
}

/// "發起授權": the verified link yields exactly the agent, Discord user and
/// purpose it was issued for, so the resulting authorization belongs to
/// that agent.
#[test]
fn valid_link_round_trips_all_bound_fields() {
    let p = link("agent-a", "987654321012345678", "gdrive-connect");
    let token = sign(&p, KEY);
    let got = verify(&token, KEY, at(10_000)).unwrap();
    assert_eq!(got.tenant_id, TEST_TENANT_ID);
    assert_eq!(got.agent_key, key("agent-a"));
    assert_eq!(got.discord_user_id, "987654321012345678");
    assert_eq!(got.purpose, "gdrive-connect");
    assert_eq!(got.expires_at, 10_600);
}

/// Expiry is enforced against the injected clock, independent of the
/// real wall clock.
#[test]
fn expiry_uses_injected_time() {
    let token = sign(&link("agent-a", "1", "gdrive-connect"), KEY);
    assert!(verify(&token, KEY, at(10_599)).is_ok());
    assert_eq!(verify(&token, KEY, at(10_600)), Err(LinkError::Expired));
    // Real "now" (2026+) is far past the link's expiry.
    assert_eq!(
        verify(&token, KEY, SystemTime::now()),
        Err(LinkError::Expired)
    );
    // A link valid relative to the real clock works with the real clock.
    let live = LinkPayload::new(
        TEST_TENANT_ID,
        key("agent-a"),
        "1",
        "gdrive-connect",
        SystemTime::now(),
        Duration::from_secs(600),
    );
    assert!(verify(&sign(&live, KEY), KEY, SystemTime::now()).is_ok());
}

/// "連結過期或被竄改": modifying any bound field of an otherwise valid link
/// (agent, user, purpose, expiry) is rejected as a bad signature.
#[test]
fn tampering_with_any_field_is_rejected() {
    let original = link("agent-a", "111", "gdrive-connect");
    let token = sign(&original, KEY);
    let (_, tag) = token.split_once('.').unwrap();

    let mut variants = Vec::new();
    let mut v = original.clone();
    v.agent_key = key("agent-b");
    variants.push(("agent", v));
    let mut v = original.clone();
    v.tenant_id = TenantId::random();
    variants.push(("tenant", v));
    let mut v = original.clone();
    v.discord_user_id = "222".into();
    variants.push(("user", v));
    let mut v = original.clone();
    v.purpose = "gdrive-pick".into();
    variants.push(("purpose", v));
    let mut v = original.clone();
    v.expires_at += 1;
    variants.push(("expiry", v));

    for (field, forged) in variants {
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap());
        assert_eq!(
            verify(&format!("{body}.{tag}"), KEY, at(10_000)),
            Err(LinkError::BadSignature),
            "{field}"
        );
    }
}

/// A valid signature from one link cannot be transplanted onto another
/// agent's link (agent A vs agent B isolation).
#[test]
fn signature_cannot_be_transplanted_between_agents() {
    let ta = sign(&link("agent-a", "1", "gdrive-connect"), KEY);
    let tb = sign(&link("agent-b", "1", "gdrive-connect"), KEY);
    let (body_a, tag_a) = ta.split_once('.').unwrap();
    let (body_b, tag_b) = tb.split_once('.').unwrap();
    assert_ne!(tag_a, tag_b);
    assert_eq!(
        verify(&format!("{body_b}.{tag_a}"), KEY, at(10_000)),
        Err(LinkError::BadSignature)
    );
    assert_eq!(
        verify(&format!("{body_a}.{tag_b}"), KEY, at(10_000)),
        Err(LinkError::BadSignature)
    );
}

/// An expired link that has also been tampered with (e.g. expiry pushed
/// forward) is still rejected; extending a link's lifetime is impossible.
#[test]
fn extending_an_expired_link_is_rejected() {
    let p = link("agent-a", "1", "gdrive-connect");
    let token = sign(&p, KEY);
    let (_, tag) = token.split_once('.').unwrap();
    let mut extended = p;
    extended.expires_at = 99_999_999;
    let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&extended).unwrap());
    let result = verify(&format!("{body}.{tag}"), KEY, at(20_000));
    assert_eq!(result, Err(LinkError::BadSignature));
}

/// A link signed with a different key (e.g. another deployment, or a key
/// that has since been rotated) is rejected, including an empty key.
#[test]
fn links_from_other_keys_are_rejected() {
    let p = link("agent-a", "1", "gdrive-connect");
    for other in [&b"another-key"[..], b"", b"acceptance-link-signing-ke"] {
        let token = sign(&p, other);
        assert_eq!(
            verify(&token, KEY, at(10_000)),
            Err(LinkError::BadSignature),
            "{other:?}"
        );
    }
}

/// Garbage, truncated or re-encoded tokens never verify and never panic.
#[test]
fn malformed_or_mangled_tokens_are_rejected() {
    let token = sign(&link("agent-a", "1", "gdrive-connect"), KEY);
    let (body, tag) = token.split_once('.').unwrap();
    let padded = format!("{body}=.{tag}=");
    let cases = [
        String::new(),
        ".".into(),
        format!("{body}."),
        format!(".{tag}"),
        format!("{body}.{tag}.extra"),
        body.to_owned(),
        padded,
        format!("{body} .{tag}"),
        "😀.😀".into(),
        token[..token.len() / 2].to_owned(),
    ];
    for case in cases {
        let result = verify(&case, KEY, at(10_000));
        assert!(
            matches!(result, Err(LinkError::Malformed | LinkError::BadSignature)),
            "{case:?} -> {result:?}"
        );
    }
}

/// Links are URL-safe and do not embed the signing key.
#[test]
fn token_is_url_safe_and_does_not_leak_key() {
    let token = sign(&link("agent-a", "1", "gdrive-connect"), KEY);
    assert!(
        token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "{token}"
    );
    assert!(!token.contains(std::str::from_utf8(KEY).unwrap()));
    let decoded: Vec<u8> = token
        .split('.')
        .flat_map(|part| URL_SAFE_NO_PAD.decode(part).unwrap())
        .collect();
    assert!(!decoded.windows(KEY.len()).any(|w| w == KEY));
}
