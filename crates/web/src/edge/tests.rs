//! Edge layers in front of a test router (security-hardening 3.2, 3.3).

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_core::config::RateLimitsConfig;
use agents_store::{RateLimitScope, SecurityEventFilter, SecurityEventKind, SecurityLog, Store};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use tower::ServiceExt;

use super::*;

const LOOPBACK: &str = "127.0.0.1:50000";
const REMOTE: &str = "203.0.113.7:50000";

/// Calls of the Drive-like handler.
#[derive(Clone, Default)]
struct Calls(Arc<AtomicUsize>);

impl Calls {
    fn get(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// A clock the test advances.
#[derive(Clone)]
struct TestClock(Arc<Mutex<Instant>>);

impl TestClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }
    fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
    fn clock(&self) -> InstantClock {
        let c = self.0.clone();
        Arc::new(move || *c.lock().unwrap())
    }
}

fn test_router(calls: Calls) -> Router {
    Router::new()
        .route("/", get(|| async { "landing" }))
        .route(
            "/drive/callback",
            get(move || {
                let calls = calls.clone();
                async move {
                    calls.0.fetch_add(1, Ordering::SeqCst);
                    "connected"
                }
            }),
        )
        .route(
            "/echo",
            post(|body: Bytes| async move { body.len().to_string() }),
        )
        .route(
            "/own-csp",
            get(|| async {
                (
                    [
                        (header::CONTENT_SECURITY_POLICY, "default-src 'self';"),
                        (header::REFERRER_POLICY, "no-referrer"),
                    ],
                    "own",
                )
            }),
        )
        .route(
            "/strict-csp",
            get(|| async {
                (
                    [(
                        header::CONTENT_SECURITY_POLICY,
                        "default-src 'none'; frame-ancestors 'self'",
                    )],
                    "strict",
                )
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "late"
            }),
        )
        .route(
            "/ip",
            get(|axum::Extension(ip): axum::Extension<ClientIp>| async move { ip.0.to_string() }),
        )
}

struct Fixture {
    router: Router,
    calls: Calls,
    clock: TestClock,
}

fn settings(clock: &TestClock) -> WebSettings {
    WebSettings {
        max_body_bytes: 64 * 1024,
        request_timeout: Duration::from_millis(200),
        rate_limits: RateLimitsConfig {
            unauth_per_minute: 6,
            unauth_burst: 2,
            ..RateLimitsConfig::default()
        },
        unauth_prefixes: vec!["/drive/".into(), "/console/login".into()],
        now: clock.clock(),
        ..WebSettings::default()
    }
}

fn fixture_with(f: impl FnOnce(&mut WebSettings)) -> Fixture {
    let calls = Calls::default();
    let clock = TestClock::new();
    let mut s = settings(&clock);
    f(&mut s);
    Fixture {
        router: layers(test_router(calls.clone()), &s),
        calls,
        clock,
    }
}

fn fixture() -> Fixture {
    fixture_with(|_| {})
}

fn req(method: &str, path: &str, peer: &str) -> axum::http::request::Builder {
    let peer: SocketAddr = peer.parse().unwrap();
    let mut b = Request::builder().method(method).uri(path);
    b.extensions_mut().unwrap().insert(ConnectInfo(peer));
    b
}

async fn send(router: &Router, r: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let resp = router.clone().oneshot(r).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

async fn get_from(router: &Router, path: &str, peer: &str) -> (StatusCode, HeaderMap, String) {
    send(router, req("GET", path, peer).body(Body::empty()).unwrap()).await
}

fn assert_security_headers(h: &HeaderMap, what: &str) {
    assert_eq!(h[header::STRICT_TRANSPORT_SECURITY], HSTS, "{what}");
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{what}");
    assert!(h.contains_key(header::REFERRER_POLICY), "{what}");
    let csp: Vec<&str> = h
        .get_all(header::CONTENT_SECURITY_POLICY)
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert!(
        csp.iter().any(|v| v.contains("frame-ancestors")),
        "{what}: {csp:?}"
    );
}

// ----- security headers -------------------------------------------------------

#[tokio::test]
async fn every_response_carries_the_security_headers() {
    let f = fixture();
    let (s, h, _) = get_from(&f.router, "/", REMOTE).await;
    assert_eq!(s, StatusCode::OK);
    assert_security_headers(&h, "landing");
    assert_eq!(h[header::CONTENT_SECURITY_POLICY], "frame-ancestors 'none'");
    assert_eq!(h[header::REFERRER_POLICY], "same-origin");

    let (s, h, _) = get_from(&f.router, "/drive/callback?code=x&state=y", REMOTE).await;
    assert_eq!(s, StatusCode::OK);
    assert_security_headers(&h, "drive callback");

    let (s, h, _) = get_from(&f.router, "/nothing/here", REMOTE).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_security_headers(&h, "404");
}

#[tokio::test]
async fn route_csp_is_extended_never_loosened() {
    let f = fixture();
    let (_, h, _) = get_from(&f.router, "/own-csp", REMOTE).await;
    assert_eq!(
        h[header::CONTENT_SECURITY_POLICY],
        "default-src 'self'; frame-ancestors 'none'"
    );
    assert_eq!(h[header::REFERRER_POLICY], "no-referrer");

    let (_, h, _) = get_from(&f.router, "/strict-csp", REMOTE).await;
    assert_eq!(
        h[header::CONTENT_SECURITY_POLICY],
        "default-src 'none'; frame-ancestors 'self'"
    );
}

#[test]
fn security_headers_unit() {
    let mut h = HeaderMap::new();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("script-src 'self'"),
    );
    h.append(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("img-src 'self'"),
    );
    apply_security_headers(&mut h);
    let csp: Vec<_> = h.get_all(header::CONTENT_SECURITY_POLICY).iter().collect();
    assert_eq!(
        csp,
        [
            "script-src 'self'; frame-ancestors 'none'",
            "img-src 'self'"
        ]
    );

    // A CSP that is not text stays as it is; the directive comes separately.
    let mut h = HeaderMap::new();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_bytes(b"default-src 'none' \xff").unwrap(),
    );
    apply_security_headers(&mut h);
    let csp: Vec<_> = h.get_all(header::CONTENT_SECURITY_POLICY).iter().collect();
    assert_eq!(csp.len(), 2);
    assert_eq!(csp[0].as_bytes(), b"default-src 'none' \xff");
    assert_eq!(csp[1], "frame-ancestors 'none'");
}

// ----- body limit and timeout -------------------------------------------------

#[tokio::test]
async fn oversized_bodies_get_413() {
    let f = fixture();
    let ok = req("POST", "/echo", REMOTE)
        .body(Body::from(vec![b'a'; 1000]))
        .unwrap();
    assert_eq!(send(&f.router, ok).await.2, "1000");

    // Announced by Content-Length.
    let big = req("POST", "/echo", REMOTE)
        .header(header::CONTENT_LENGTH, 64 * 1024 + 1)
        .body(Body::from(vec![b'a'; 64 * 1024 + 1]))
        .unwrap();
    let (s, h, _) = send(&f.router, big).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_security_headers(&h, "413");

    // Streamed without a length.
    let streamed = req("POST", "/echo", REMOTE)
        .body(Body::new(Chunks(20)))
        .unwrap();
    let (s, h, _) = send(&f.router, streamed).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_security_headers(&h, "streamed 413");
}

/// A body of `n` 8 KiB chunks without a known length.
struct Chunks(usize);

impl hyper::body::Body for Chunks {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        if self.0 == 0 {
            return std::task::Poll::Ready(None);
        }
        self.0 -= 1;
        std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(Bytes::from(vec![
            b'a';
            8 * 1024
        ])))))
    }
}

#[tokio::test]
async fn slow_requests_time_out_with_headers() {
    let f = fixture();
    let (s, h, _) = get_from(&f.router, "/slow", REMOTE).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_security_headers(&h, "timeout");
}

// ----- client IP --------------------------------------------------------------

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn cf_headers(v: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("cf-connecting-ip", HeaderValue::from_str(v).unwrap());
    h
}

#[test]
fn client_ip_resolution() {
    let cf = HeaderName::from_static("cf-connecting-ip");
    let lo = ip("127.0.0.1");
    // Header not configured: a forged header is ignored.
    assert_eq!(resolve_client_ip(lo, &cf_headers("198.51.100.1"), None), lo);
    // Configured but the peer is not loopback: ignored.
    let remote = ip("203.0.113.7");
    assert_eq!(
        resolve_client_ip(remote, &cf_headers("198.51.100.1"), Some(&cf)),
        remote
    );
    // Configured and loopback: honoured (first value, trimmed).
    assert_eq!(
        resolve_client_ip(lo, &cf_headers(" 198.51.100.1 , 10.0.0.1"), Some(&cf)),
        ip("198.51.100.1")
    );
    assert_eq!(
        resolve_client_ip(ip("::1"), &cf_headers("2001:db8::5"), Some(&cf)),
        ip("2001:db8::5")
    );
    assert_eq!(
        resolve_client_ip(
            ip("::ffff:127.0.0.1"),
            &cf_headers("198.51.100.2"),
            Some(&cf)
        ),
        ip("198.51.100.2")
    );
    // Unparsable or missing: the peer.
    assert_eq!(
        resolve_client_ip(lo, &cf_headers("not-an-ip"), Some(&cf)),
        lo
    );
    assert_eq!(resolve_client_ip(lo, &cf_headers(""), Some(&cf)), lo);
    assert_eq!(resolve_client_ip(lo, &HeaderMap::new(), Some(&cf)), lo);
}

#[tokio::test]
async fn client_ip_extension_follows_the_rules() {
    let forged = |peer: &str| {
        req("GET", "/ip", peer)
            .header("cf-connecting-ip", "198.51.100.9")
            .body(Body::empty())
            .unwrap()
    };
    // Unset: forged header ignored.
    let f = fixture();
    assert_eq!(send(&f.router, forged(LOOPBACK)).await.2, "127.0.0.1");
    // Set: honoured from loopback, ignored from elsewhere.
    let f =
        fixture_with(|s| s.client_ip_header = Some(HeaderName::from_static("cf-connecting-ip")));
    assert_eq!(send(&f.router, forged(LOOPBACK)).await.2, "198.51.100.9");
    assert_eq!(send(&f.router, forged(REMOTE)).await.2, "203.0.113.7");
}

#[test]
fn settings_from_config() {
    let server = agents_core::config::ServerConfig {
        client_ip_header: Some("CF-Connecting-IP".into()),
        ..Default::default()
    };
    let s = WebSettings::from_config(&server, &RateLimitsConfig::default());
    assert_eq!(s.client_ip_header.unwrap().as_str(), "cf-connecting-ip");
    assert_eq!(s.max_body_bytes, server.max_body_bytes);
    assert_eq!(s.header_read_timeout, Duration::from_secs(10));
    assert_eq!(s.request_timeout, Duration::from_secs(30));
    assert!(WebSettings::default().client_ip_header.is_none());
}

// ----- unauthenticated rate limit -----------------------------------------------

#[tokio::test]
async fn per_ip_limit_refuses_excess_without_calling_the_handler() {
    let f = fixture();
    for _ in 0..2 {
        let (s, _, _) = get_from(&f.router, "/drive/callback", REMOTE).await;
        assert_eq!(s, StatusCode::OK);
    }
    let (s, h, body) = get_from(&f.router, "/drive/callback?code=c", REMOTE).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    let retry: u64 = h[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert_eq!(retry, 10, "6 per minute: one every 10 s");
    assert!(body.contains("Too many requests"));
    assert_security_headers(&h, "429");
    assert_eq!(
        f.calls.get(),
        2,
        "the refused request never reached the handler"
    );

    // Other IPs and unlimited paths are unaffected.
    assert_eq!(
        get_from(&f.router, "/drive/callback", "198.51.100.20:1")
            .await
            .0,
        StatusCode::OK
    );
    for _ in 0..5 {
        assert_eq!(get_from(&f.router, "/", REMOTE).await.0, StatusCode::OK);
    }
    assert_eq!(f.calls.get(), 3);

    // After Retry-After the IP is served again.
    f.clock.advance(Duration::from_secs(retry));
    assert_eq!(
        get_from(&f.router, "/drive/callback", REMOTE).await.0,
        StatusCode::OK
    );
    assert_eq!(f.calls.get(), 4);
}

#[tokio::test]
async fn per_ip_limit_uses_the_trusted_client_ip() {
    let f =
        fixture_with(|s| s.client_ip_header = Some(HeaderName::from_static("cf-connecting-ip")));
    let via_tunnel = |client: &str| {
        req("GET", "/console/login", LOOPBACK)
            .header("cf-connecting-ip", client)
            .body(Body::empty())
            .unwrap()
    };
    for _ in 0..2 {
        assert_eq!(
            send(&f.router, via_tunnel("198.51.100.1")).await.0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        send(&f.router, via_tunnel("198.51.100.1")).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    // A different client behind the same tunnel has its own bucket.
    assert_eq!(
        send(&f.router, via_tunnel("198.51.100.2")).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn ipv6_clients_share_a_bucket_per_64() {
    let f = fixture();
    for peer in ["[2001:db8:1:2::1]:1", "[2001:db8:1:2::2]:1"] {
        assert_eq!(
            get_from(&f.router, "/drive/callback", peer).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(
        get_from(&f.router, "/drive/callback", "[2001:db8:1:2::3]:1")
            .await
            .0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn first_refusal_per_window_is_recorded() {
    let store = Store::open_in_memory().await.unwrap();
    let log = SecurityLog::new(&store);
    let f = fixture_with(|s| s.security_log = Some(log));
    for _ in 0..6 {
        get_from(
            &f.router,
            "/drive/callback?code=secret-code&state=s",
            REMOTE,
        )
        .await;
    }
    let filter = SecurityEventFilter {
        kind: Some(SecurityEventKind::RateLimited),
        ..SecurityEventFilter::default()
    };
    let mut events = Vec::new();
    for _ in 0..100 {
        events = store.security_events().query(&filter).await.unwrap();
        if !events.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let events_after = store.security_events().query(&filter).await.unwrap();
    assert_eq!(events_after.len(), 1, "{events_after:?}");
    let e = &events[0];
    assert_eq!(e.client_ip, Some(ip("203.0.113.7")));
    assert_eq!(e.tenant, None);
    assert_eq!(e.detail.rate_limit_scope, Some(RateLimitScope::Unauth));
    assert_eq!(e.detail.path.as_deref(), Some("/drive/callback"));
}

#[tokio::test]
async fn too_many_requests_response() {
    let resp = too_many_requests(Duration::from_millis(1500)).into_response();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(resp.headers()[header::RETRY_AFTER], "2");
}

/// console-webchat D6: the request timeout bounds producing the response,
/// not streaming its body, so a server-sent event stream outlives it.
#[tokio::test]
async fn request_timeout_does_not_cut_a_streamed_body() {
    use axum::response::sse::{Event, Sse};
    let clock = TestClock::new();
    let s = settings(&clock); // request_timeout: 200 ms
    let router = Router::new().route(
        "/events",
        get(|| async {
            let stream = futures::stream::unfold(0u32, |n| async move {
                if n == 3 {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                Some((
                    Ok::<_, std::convert::Infallible>(Event::default().data(format!("e{n}"))),
                    n + 1,
                ))
            });
            Sse::new(stream)
        }),
    );
    let router = layers(router, &s);
    let started = Instant::now();
    let (status, _, body) = get_from(&router, "/events", LOOPBACK).await;
    assert_eq!(status, StatusCode::OK);
    assert!(started.elapsed() >= Duration::from_millis(400));
    for n in 0..3 {
        assert!(body.contains(&format!("data: e{n}")), "{body}");
    }
}
