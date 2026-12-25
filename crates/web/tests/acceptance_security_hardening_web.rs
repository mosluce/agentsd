//! Blind acceptance tests for security-hardening `web-security/spec.md`,
//! driven against a real bound `WebServer` over TCP.
//!
//! Not covered here: "公開 listener 綁定位址" (the non-loopback listen
//! check) is enforced by agentsd startup, not by `WebServer`.

mod acceptance_security_hardening_common;

use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

use acceptance_security_hardening_common::*;
use agents_core::config::{RateLimitsConfig, ServerConfig};
use agents_store::{SecurityEventFilter, SecurityLog, Store};
use agents_web::{ClientIp, PublicRouter, WebSettings};
use axum::Router;
use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{HeaderName, StatusCode};
use axum::routing::{get, post};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// `INSTRUCTIONS_MAX` in `crates/web/src/console/agents.rs` (crate-private).
const INSTRUCTIONS_MAX: usize = 32_000;

fn cf() -> HeaderName {
    HeaderName::from_static("cf-connecting-ip")
}

/// Stand-in Google routes: a Drive OAuth callback (no CSP of its own), a
/// Picker-like page with its own strict CSP, a counting connect endpoint,
/// a counting body sink, a client-IP echo and a slow handler.
fn stand_in(counter: Counter) -> Router {
    let c1 = counter.clone();
    let c2 = counter.clone();
    let c3 = counter;
    Router::new()
        .route("/drive/callback", get(|| async { "drive connected" }))
        .route(
            "/drive/picker",
            get(|| async {
                (
                    [(
                        "content-security-policy",
                        "default-src 'self'; script-src 'self'",
                    )],
                    "picker",
                )
            }),
        )
        .route(
            "/drive/connect",
            get(move || {
                let c = c1.clone();
                async move {
                    c.hit();
                    "connect"
                }
            }),
        )
        .route(
            "/drive/whoami",
            get(move |req: Request| {
                let c = c2.clone();
                async move {
                    c.hit();
                    ClientIp::of(req.extensions())
                        .map(|ip| ip.to_string())
                        .unwrap_or_else(|| "none".into())
                }
            }),
        )
        .route(
            "/sink",
            post(move |body: Bytes| {
                let c = c3.clone();
                async move {
                    c.hit();
                    format!("got {}", body.len())
                }
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(8)).await;
                "late"
            }),
        )
}

fn settings() -> WebSettings {
    WebSettings::default()
}

async fn get_resp(url: &str) -> Resp {
    Resp::of(http().get(url).send().await.unwrap()).await
}

async fn get_with(url: &str, h: &[(HeaderName, &str)]) -> Resp {
    let mut b = http().get(url);
    for (k, v) in h {
        b = b.header(k.as_str(), *v);
    }
    Resp::of(b.send().await.unwrap()).await
}

fn retry_after(r: &Resp) -> u64 {
    r.header("retry-after")
        .unwrap_or_else(|| panic!("429 without Retry-After: {:?}", r.headers))
        .trim()
        .parse()
        .expect("Retry-After in seconds")
}

// ----- security headers ---------------------------------------------------

#[tokio::test]
async fn headers_on_drive_callback_404_landing_static_and_picker() {
    let counter = Counter::default();
    let console = Console::new(RateLimitsConfig::default()).await;
    let public = PublicRouter::new()
        .merge(console.router.clone())
        .merge(stand_in(counter));
    let srv = spawn(public, settings()).await;

    let r = get_resp(&srv.url("/drive/callback?code=x&state=y")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_edge_headers(&r, "drive callback");

    let r = get_resp(&srv.url("/definitely-not-a-route")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_edge_headers(&r, "404 outside console");

    let r = get_resp(&srv.url("/console/definitely-not-a-route")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_edge_headers(&r, "404 inside console");

    let r = get_resp(&srv.url("/")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_edge_headers(&r, "landing /");

    let r = get_resp(&srv.url("/console/static/console.css")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_edge_headers(&r, "static css");

    let r = get_resp(&srv.url("/console/login")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_edge_headers(&r, "console login");

    // A route's own stricter CSP is kept (not replaced by a looser one).
    let r = get_resp(&srv.url("/drive/picker")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_edge_headers(&r, "picker");
    let csps = r.all("content-security-policy");
    assert!(
        csps.iter().any(
            |c| directive(c, "script-src").is_some_and(|v| v == ["'self'"])
                && directive(c, "default-src").is_some_and(|v| v == ["'self'"])
        ),
        "route's own CSP lost: {csps:?}"
    );
}

#[tokio::test]
async fn signed_in_console_page_keeps_strict_csp_and_hsts() {
    let console = Console::new(RateLimitsConfig::default()).await;
    let ws = console.ws("Acme", ALICE).await;
    let srv = spawn(
        PublicRouter::new().merge(console.router.clone()),
        settings(),
    )
    .await;
    let mut b = Browser::new(&srv);
    b.sign_in(&console, ALICE, "Alice").await;
    for page in [
        "/console/workspaces".to_owned(),
        format!("/console/w/{ws}"),
        format!("/console/w/{ws}/agents/new"),
    ] {
        let r = b.get(&page).await;
        assert_eq!(r.status, StatusCode::OK, "{page}: {}", r.body);
        assert_edge_headers(&r, &page);
        let csps = r.all("content-security-policy");
        // Some enforced policy restricts scripts to same-origin (or none), no
        // inline.
        let strict = csps.iter().any(|c| {
            let scripts = directive(c, "script-src").or_else(|| directive(c, "default-src"));
            scripts.is_some_and(|v| {
                // `'none'` (no scripts at all) is stricter still.
                v == ["'none'"]
                    || (!v.is_empty()
                        && v.iter().all(|s| s == "'self'" || s.starts_with("'nonce-")))
            })
        });
        assert!(strict, "{page}: console CSP loosened: {csps:?}");
        for c in &csps {
            let scripts = directive(c, "script-src").or_else(|| directive(c, "default-src"));
            if let Some(v) = scripts {
                assert!(
                    !v.iter()
                        .any(|s| s == "'unsafe-inline'" || s.contains("://") || s == "*"),
                    "{page}: script-src allows inline/external: {c}"
                );
            }
        }
    }
}

// ----- timeouts -------------------------------------------------------------

#[tokio::test]
async fn slow_header_sender_is_disconnected_others_served() {
    let counter = Counter::default();
    let s = WebSettings {
        header_read_timeout: Duration::from_secs(1),
        ..settings()
    };
    let srv = spawn(PublicRouter::new().merge(stand_in(counter)), s).await;

    let addr = srv.addr;
    let slow = tokio::spawn(async move {
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let start = Instant::now();
        let head = b"GET /drive/callback HTTP/1.1\r\nHost: x\r\nX-Slow: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut buf = [0u8; 1024];
        for byte in head.iter() {
            if sock.write_all(&[*byte]).await.is_err() {
                return start.elapsed();
            }
            // Check whether the server already closed.
            match tokio::time::timeout(Duration::from_millis(150), sock.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return start.elapsed(),
                Ok(Ok(_)) => {
                    // Server answered (e.g. 408); keep reading until close.
                    loop {
                        match tokio::time::timeout(Duration::from_secs(3), sock.read(&mut buf))
                            .await
                        {
                            Ok(Ok(0)) | Ok(Err(_)) => return start.elapsed(),
                            Ok(Ok(_)) => continue,
                            Err(_) => return Duration::from_secs(999),
                        }
                    }
                }
                Err(_) => {}
            }
            if start.elapsed() > Duration::from_secs(10) {
                break;
            }
        }
        Duration::from_secs(999)
    });

    // A normal client is served meanwhile.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t = Instant::now();
    let r = get_resp(&srv.url("/drive/callback")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(
        t.elapsed() < Duration::from_millis(900),
        "normal client delayed"
    );

    let closed_after = slow.await.unwrap();
    assert!(
        closed_after < Duration::from_secs(4),
        "slow header sender not disconnected (after {closed_after:?})"
    );
}

#[tokio::test]
async fn silent_connection_is_closed() {
    let s = WebSettings {
        header_read_timeout: Duration::from_secs(1),
        ..settings()
    };
    let srv = spawn(PublicRouter::new().merge(stand_in(Counter::default())), s).await;
    let mut sock = TcpStream::connect(srv.addr).await.unwrap();
    let mut buf = [0u8; 256];
    let start = Instant::now();
    let res = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match sock.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => continue,
            }
        }
    })
    .await;
    assert!(res.is_ok(), "idle connection kept open past 5s");
    assert!(start.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn request_over_request_timeout_gets_error_status() {
    let s = WebSettings {
        request_timeout: Duration::from_secs(1),
        ..settings()
    };
    let srv = spawn(PublicRouter::new().merge(stand_in(Counter::default())), s).await;
    let t = Instant::now();
    let r = get_resp(&srv.url("/slow")).await;
    assert!(
        r.status == StatusCode::REQUEST_TIMEOUT || r.status == StatusCode::SERVICE_UNAVAILABLE,
        "status {}",
        r.status
    );
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "took {:?}",
        t.elapsed()
    );
    assert_edge_headers(&r, "timeout response");
}

#[test]
fn timeouts_and_body_limit_are_operator_configurable() {
    let server = ServerConfig {
        header_read_timeout_secs: 3,
        request_timeout_secs: 7,
        max_body_bytes: 12345,
        ..ServerConfig::default()
    };
    let s = WebSettings::from_config(&server, &RateLimitsConfig::default());
    assert_eq!(s.header_read_timeout, Duration::from_secs(3));
    assert_eq!(s.request_timeout, Duration::from_secs(7));
    assert_eq!(s.max_body_bytes, 12345);
}

// ----- body limit -------------------------------------------------------------

#[tokio::test]
async fn oversized_body_gets_413_and_handler_not_run() {
    let counter = Counter::default();
    let s = WebSettings {
        max_body_bytes: 1024,
        ..settings()
    };
    let srv = spawn(PublicRouter::new().merge(stand_in(counter.clone())), s).await;

    // Small body works.
    let r = Resp::of(
        http()
            .post(srv.url("/sink"))
            .body(vec![b'a'; 100])
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(counter.get(), 1);

    // With Content-Length.
    let r = Resp::of(
        http()
            .post(srv.url("/sink"))
            .body(vec![b'a'; 4096])
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_edge_headers(&r, "413");
    assert_eq!(counter.get(), 1, "handler ran for an oversized body");

    // Chunked (no Content-Length), over raw TCP.
    let mut sock = TcpStream::connect(srv.addr).await.unwrap();
    let mut req = b"POST /sink HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
    for _ in 0..8 {
        req.extend_from_slice(b"200\r\n");
        req.extend_from_slice(&[b'b'; 0x200]);
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"0\r\n\r\n");
    let _ = sock.write_all(&req).await;
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), sock.read_to_end(&mut out)).await;
    let text = String::from_utf8_lossy(&out);
    assert!(
        text.starts_with("HTTP/1.1 413"),
        "chunked oversized body: {}",
        text.lines().next().unwrap_or("")
    );
    assert_eq!(
        counter.get(),
        1,
        "handler completed for an oversized chunked body"
    );
}

#[tokio::test]
async fn longest_instructions_body_fits_default_limit() {
    // Worst case: INSTRUCTIONS_MAX three-byte characters, percent-encoded
    // in a console form, reaches a handler under the default limit.
    let counter = Counter::default();
    let srv = spawn(
        PublicRouter::new().merge(stand_in(counter.clone())),
        settings(),
    )
    .await;
    let instructions = "指".repeat(INSTRUCTIONS_MAX);
    let csrf = "x".repeat(64);
    let mut fields = agent_form("Big", "big", &instructions);
    fields.push(("csrf", &csrf));
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    assert!(body.len() > 250_000);
    let r = Resp::of(
        http()
            .post(srv.url("/sink"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body.clone())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body, format!("got {}", body.len()));
    assert_eq!(counter.get(), 1);
}

#[tokio::test]
async fn agent_with_longest_instructions_is_saved_through_server() {
    let console = Console::new(RateLimitsConfig::default()).await;
    let ws = console.ws("Acme", ALICE).await;
    let srv = spawn(
        PublicRouter::new().merge(console.router.clone()),
        settings(),
    )
    .await;
    let mut b = Browser::new(&srv);
    b.sign_in(&console, ALICE, "Alice").await;
    let instructions = "x".repeat(INSTRUCTIONS_MAX);
    let r = b
        .submit(
            &format!("/console/w/{ws}/agents/new"),
            &format!("/console/w/{ws}/agents"),
            &agent_form("Long", "long", &instructions),
        )
        .await;
    assert_ne!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let a = console.agent(ws, "long").expect("agent saved");
    assert_eq!(a.instructions.len(), INSTRUCTIONS_MAX);
}

// ----- per-IP unauthenticated rate limit ----------------------------------------

fn limited(per_minute: u32, burst: u32, header: Option<HeaderName>) -> WebSettings {
    WebSettings {
        rate_limits: RateLimitsConfig {
            unauth_per_minute: per_minute,
            unauth_burst: burst,
            ..RateLimitsConfig::default()
        },
        unauth_prefixes: agentsd_prefixes(),
        client_ip_header: header,
        ..settings()
    }
}

/// Sends until a 429 (at most 50); returns (successes, the 429).
async fn until_429(url: &str, h: &[(HeaderName, &str)]) -> (usize, Resp) {
    for i in 0..50 {
        let r = get_with(url, h).await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            return (i, r);
        }
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    }
    panic!("no 429 after 50 requests to {url}");
}

#[tokio::test]
async fn unauth_limit_429_retry_after_handler_not_run_and_recovers() {
    let counter = Counter::default();
    let clock = ManualClock::new();
    let s = WebSettings {
        now: clock.hook(),
        ..limited(6, 3, None)
    };
    let srv = spawn(PublicRouter::new().merge(stand_in(counter.clone())), s).await;
    let url = srv.url("/drive/connect");
    let (ok, r) = until_429(&url, &[]).await;
    assert!(ok >= 1, "first request already limited");
    assert_edge_headers(&r, "429");
    let wait = retry_after(&r);
    assert!(wait >= 1);
    assert_eq!(counter.get(), ok, "handler ran for a limited request");
    // Still limited a moment later.
    let r = get_resp(&url).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(counter.get(), ok);
    // After Retry-After, allowed again.
    clock.advance(Duration::from_secs(wait));
    let r = get_resp(&url).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "not recovered after Retry-After={wait}"
    );
    assert_eq!(counter.get(), ok + 1);
}

#[tokio::test]
async fn unauth_limit_recovers_after_real_retry_after_wait() {
    let counter = Counter::default();
    let srv = spawn(
        PublicRouter::new().merge(stand_in(counter.clone())),
        limited(60, 1, None),
    )
    .await;
    let url = srv.url("/drive/connect");
    let (ok, r) = until_429(&url, &[]).await;
    let wait = retry_after(&r);
    assert!(
        wait <= 5,
        "Retry-After {wait}s unexpectedly long for 60/min"
    );
    tokio::time::sleep(Duration::from_secs(wait)).await;
    let r = get_resp(&url).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "not recovered after Retry-After={wait}"
    );
    assert_eq!(counter.get(), ok + 1);
}

#[tokio::test]
async fn sign_in_flood_limited_per_ip_other_ip_unaffected() {
    let console = Console::new(RateLimitsConfig::default()).await;
    let store = Store::open_in_memory().await.unwrap();
    let s = WebSettings {
        security_log: Some(SecurityLog::new(&store)),
        ..limited(5, 4, Some(cf()))
    };
    let srv = spawn(PublicRouter::new().merge(console.router.clone()), s).await;

    let mut a = Browser::new(&srv);
    a.extra
        .push(("cf-connecting-ip".into(), "203.0.113.10".into()));
    let page = a.get("/console/login").await;
    assert_eq!(page.status, StatusCode::OK);
    let csrf = page.csrf();
    let mut limited_resp = None;
    for _ in 0..50 {
        let r = a.post("/console/auth/discord", &csrf, &[]).await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            limited_resp = Some(r);
            break;
        }
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        assert!(r.location().starts_with("https://discord.com/"));
    }
    let r = limited_resp.expect("sign-in flood never limited");
    retry_after(&r);
    assert!(
        !r.location().contains("discord.com"),
        "limited request redirected to Discord"
    );
    assert_edge_headers(&r, "sign-in 429");

    // IP B through the same tunnel is not affected.
    let mut b = Browser::new(&srv);
    b.extra
        .push(("cf-connecting-ip".into(), "203.0.113.20".into()));
    let page = b.get("/console/login").await;
    assert_eq!(page.status, StatusCode::OK);
    let r = b.post("/console/auth/discord", &page.csrf(), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(r.location().starts_with("https://discord.com/"));

    // The security record carries the header IP.
    let ip: IpAddr = "203.0.113.10".parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let ev = store
            .security_events()
            .query(&SecurityEventFilter {
                client_ip: Some(ip),
                ..Default::default()
            })
            .await
            .unwrap();
        if !ev.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no security event for header IP {ip}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let loopback = store
        .security_events()
        .query(&SecurityEventFilter {
            client_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(loopback.is_empty(), "event recorded under the tunnel peer");
}

#[test]
fn unauth_limits_are_operator_configurable() {
    let rl = RateLimitsConfig {
        unauth_per_minute: 7,
        unauth_burst: 2,
        ..RateLimitsConfig::default()
    };
    let s = WebSettings::from_config(&ServerConfig::default(), &rl);
    assert_eq!(s.rate_limits.unauth_per_minute, 7);
    assert_eq!(s.rate_limits.unauth_burst, 2);
}

// ----- trusted client IP ---------------------------------------------------------

#[tokio::test]
async fn forged_header_ignored_when_not_configured() {
    let counter = Counter::default();
    let srv = spawn(
        PublicRouter::new().merge(stand_in(counter.clone())),
        limited(1, 1, None),
    )
    .await;
    let url = srv.url("/drive/whoami");
    let r = get_with(&url, &[(cf(), "198.51.100.1")]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, "127.0.0.1", "forged header used as client IP");
    let r = get_with(&url, &[(cf(), "198.51.100.2")]).await;
    assert_eq!(
        r.status,
        StatusCode::TOO_MANY_REQUESTS,
        "forged header separated rate-limit buckets"
    );
    assert_eq!(counter.get(), 1);
}

#[tokio::test]
async fn configured_header_from_loopback_is_honoured() {
    let counter = Counter::default();
    let srv = spawn(
        PublicRouter::new().merge(stand_in(counter.clone())),
        limited(1, 1, Some(cf())),
    )
    .await;
    let url = srv.url("/drive/whoami");
    let r = get_with(&url, &[(cf(), "198.51.100.1")]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, "198.51.100.1");
    let r = get_with(&url, &[(cf(), "198.51.100.2")]).await;
    assert_eq!(r.status, StatusCode::OK, "different header IP was limited");
    assert_eq!(r.body, "198.51.100.2");
    let r = get_with(&url, &[(cf(), "2001:db8::7")]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, "2001:db8::7");
    let r = get_with(&url, &[(cf(), "198.51.100.1")]).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(counter.get(), 3);
}

#[tokio::test]
async fn unparsable_header_falls_back_to_peer() {
    let counter = Counter::default();
    let srv = spawn(
        PublicRouter::new().merge(stand_in(counter.clone())),
        limited(1, 1, Some(cf())),
    )
    .await;
    let url = srv.url("/drive/whoami");
    let r = get_with(&url, &[(cf(), "not-an-ip")]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, "127.0.0.1");
    // Another garbage value, and no header at all: same (peer) bucket.
    let r = get_with(&url, &[(cf(), "999.1.1.1")]).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    let r = get_resp(&url).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(counter.get(), 1);
}

/// A non-loopback local address of this machine, if any.
fn lan_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

#[tokio::test]
async fn configured_header_ignored_from_non_loopback_peer() {
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: no non-loopback local address");
        return;
    };
    let counter = Counter::default();
    let srv = spawn_on(
        &format!("{ip}:0"),
        PublicRouter::new().merge(stand_in(counter.clone())),
        limited(1, 1, Some(cf())),
    )
    .await;
    let url = srv.url("/drive/whoami");
    let r = match http()
        .get(&url)
        .header("cf-connecting-ip", "198.51.100.9")
        .send()
        .await
    {
        Ok(r) => Resp::of(r).await,
        Err(e) => {
            eprintln!("skipped: cannot reach {url}: {e}");
            return;
        }
    };
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        r.body,
        ip.to_string(),
        "header honoured from non-loopback peer"
    );
}

// ----- per-session console write limit ---------------------------------------------

#[tokio::test]
async fn console_writes_limited_per_session_gets_unlimited() {
    let console = Console::new(RateLimitsConfig {
        console_write_per_minute: 1,
        console_write_burst: 5,
        ..RateLimitsConfig::default()
    })
    .await;
    let ws = console.ws("Acme", ALICE).await;
    let srv = spawn(
        PublicRouter::new().merge(console.router.clone()),
        settings(),
    )
    .await;
    let mut b = Browser::new(&srv);
    b.sign_in(&console, ALICE, "Alice").await;

    let mut created = Vec::new();
    let mut limited = None;
    for i in 0..30 {
        let slug = format!("bot-{i}");
        let r = b
            .submit(
                &format!("/console/w/{ws}/agents/new"),
                &format!("/console/w/{ws}/agents"),
                &agent_form(&format!("Bot {i}"), &slug, "Answer briefly."),
            )
            .await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            limited = Some((slug, r));
            break;
        }
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        created.push(slug);
    }
    let (slug, r) = limited.expect("console writes never limited");
    assert!(!created.is_empty(), "first write already limited");
    assert!(
        console.agent(ws, &slug).is_none(),
        "limited request still created the agent"
    );
    for s in &created {
        assert!(console.agent(ws, s).is_some(), "{s} missing");
    }
    assert_edge_headers(&r, "console 429");
    assert!(
        r.header("content-type")
            .is_some_and(|c| c.starts_with("text/html")),
        "429 is not a page: {:?}",
        r.header("content-type")
    );
    assert!(!r.body.trim().is_empty(), "429 page empty");

    // Another write is still refused and changes nothing.
    let r = b
        .submit(
            &format!("/console/w/{ws}/agents/new"),
            &format!("/console/w/{ws}/agents"),
            &agent_form("Late", "late", "x"),
        )
        .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(console.agent(ws, "late").is_none());

    // Browsing is not limited, even for a session out of write budget.
    for i in 0..30 {
        let page = match i % 3 {
            0 => format!("/console/w/{ws}"),
            1 => format!("/console/w/{ws}/agents"),
            _ => "/console/workspaces".to_owned(),
        };
        let r = b.get(&page).await;
        assert_eq!(r.status, StatusCode::OK, "GET {page} #{i}: {}", r.status);
    }
}

#[tokio::test]
async fn normal_browsing_many_pages_all_ok() {
    let console = Console::new(RateLimitsConfig {
        console_write_per_minute: 1,
        console_write_burst: 1,
        ..RateLimitsConfig::default()
    })
    .await;
    let ws = console.ws("Acme", ALICE).await;
    let srv = spawn(
        PublicRouter::new().merge(console.router.clone()),
        settings(),
    )
    .await;
    let mut b = Browser::new(&srv);
    b.sign_in(&console, ALICE, "Alice").await;
    for i in 0..40 {
        let page = match i % 4 {
            0 => format!("/console/w/{ws}"),
            1 => format!("/console/w/{ws}/agents"),
            2 => format!("/console/w/{ws}/agents/new"),
            _ => "/console/workspaces".to_owned(),
        };
        let r = b.get(&page).await;
        assert_eq!(r.status, StatusCode::OK, "GET {page} #{i}");
    }
}
