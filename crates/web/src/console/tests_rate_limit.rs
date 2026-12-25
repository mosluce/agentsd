//! security-hardening 3.2 / 3.4: the console behind the edge layers, and
//! the per-session limit of state-changing requests.

use std::net::SocketAddr;
use std::time::Duration as StdDuration;

use agents_core::config::RateLimitsConfig;
use agents_store::{RateLimitScope, SecurityEventFilter, SecurityEventKind};
use axum::body::Bytes;
use axum::extract::ConnectInfo;

use super::*;
use crate::edge::{self, HSTS, WebSettings};

/// Burst of the console write limit in these tests; 1 per minute after it.
const BURST: u32 = 3;

async fn limited_harness(security_log: bool) -> Harness {
    Harness::build_with(
        None,
        true,
        false,
        RateLimitsConfig {
            console_write_per_minute: 1,
            console_write_burst: BURST,
            ..RateLimitsConfig::default()
        },
        security_log,
    )
    .await
}

/// `h`'s router wrapped in the edge layers, every request coming from a
/// loopback peer.
fn edge_browser(h: &Harness) -> Browser {
    let peer: SocketAddr = "127.0.0.1:40000".parse().unwrap();
    let router =
        edge::layers(h.router.clone(), &WebSettings::default()).layer(axum::middleware::from_fn(
            move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                req.extensions_mut().insert(ConnectInfo(peer));
                next.run(req).await
            },
        ));
    Browser {
        router,
        cookies: BTreeMap::new(),
        accept_language: None,
    }
}

fn assert_edge_headers(resp: &Resp, what: &str) {
    assert_eq!(
        resp.headers[header::STRICT_TRANSPORT_SECURITY],
        HSTS,
        "{what}"
    );
    assert_eq!(
        resp.headers[header::X_CONTENT_TYPE_OPTIONS],
        "nosniff",
        "{what}"
    );
    assert!(resp.headers.contains_key(header::REFERRER_POLICY), "{what}");
    let csp = csp_directives(resp);
    assert_eq!(csp["frame-ancestors"], "'none'", "{what}");
}

#[tokio::test]
async fn console_behind_the_edge_keeps_its_strict_csp_and_gets_hsts() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = edge_browser(&h);
    let resp = b.login(&h, OWNER, "Mei").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let overview = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(overview.status, StatusCode::OK);
    let landing = b.get("/").await;
    let missing = b.get("/console/definitely/missing").await;
    let outside = b.get("/no-such-route").await;
    for (what, resp) in [
        ("overview", &overview),
        ("landing", &landing),
        ("console 404", &missing),
        ("router 404", &outside),
    ] {
        assert_edge_headers(resp, what);
    }
    assert_eq!(outside.status, StatusCode::NOT_FOUND);
    // The console's own policy is untouched: same-origin scripts only, no
    // inline script, and its stricter Referrer-Policy and framing rules.
    let csp = csp_directives(&overview);
    assert_eq!(csp["script-src"], "'self'");
    assert_eq!(csp["default-src"], "'none'");
    assert!(!csp["script-src"].contains("unsafe-inline"));
    assert_eq!(overview.headers[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(overview.headers[header::REFERRER_POLICY], "same-origin");
    assert_eq!(
        overview
            .headers
            .get_all(header::CONTENT_SECURITY_POLICY)
            .iter()
            .count(),
        1
    );
    assert!(!csp_directives(&landing).contains_key("script-src"));
}

#[tokio::test]
async fn excess_console_posts_get_429_and_change_nothing() {
    let h = limited_harness(false).await;
    let ws = h.workspace("Acme", OWNER).await;
    let path = format!("/console/w/{ws}/settings");
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&path).await.csrf();
    for i in 0..BURST {
        let resp = b
            .post(&path, &csrf, &[("name", &format!("Name {i}"))])
            .await;
        assert_eq!(
            resp.status,
            StatusCode::SEE_OTHER,
            "post {i}: {}",
            resp.body
        );
    }
    let before = h.store.tenant(ws).info().await.unwrap().unwrap().name;
    let resp = b.post(&path, &csrf, &[("name", "Too many")]).await;
    assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
    let retry: u64 = resp.headers[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&retry), "{retry}");
    let tr = Tr::new(Lang::En);
    assert!(
        has(&resp.body, &tr.t("error-rate-limited")),
        "{}",
        resp.body
    );
    // Styled console page with the console's headers.
    assert!(resp.body.contains("console.css"));
    assert!(resp.headers.contains_key(header::CONTENT_SECURITY_POLICY));
    assert_eq!(
        h.store.tenant(ws).info().await.unwrap().unwrap().name,
        before
    );

    // Reading pages is never limited.
    for _ in 0..10 {
        assert_eq!(b.get(&path).await.status, StatusCode::OK);
    }
    // Another session has its own budget.
    let mut other = h.signed_in(OWNER, "Mei").await;
    let csrf = other.get(&path).await.csrf();
    let resp = other.post(&path, &csrf, &[("name", "Other")]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
}

#[tokio::test]
async fn the_limit_is_checked_before_csrf() {
    let h = limited_harness(false).await;
    let ws = h.workspace("Acme", OWNER).await;
    let path = format!("/console/w/{ws}/settings");
    let mut b = h.signed_in(OWNER, "Mei").await;
    // Requests with a wrong token still use up the session's budget.
    for _ in 0..BURST {
        let resp = b.post(&path, "wrong", &[("name", "x")]).await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    }
    let resp = b.post(&path, "wrong", &[("name", "x")]).await;
    assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn oversized_console_forms_get_413_and_change_nothing() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let path = format!("/console/w/{ws}/settings");
    let mut b = edge_browser(&h);
    b.login(&h, OWNER, "Mei").await;
    let csrf = b.get(&path).await.csrf();
    let form = format!("csrf={csrf}&name={}", "a".repeat(2 * 1024 * 1024));
    let builder = |b: &Browser| {
        b.builder("POST", &path)
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
    };
    // With Content-Length: refused by the edge layer.
    let req = builder(&b)
        .header(header::CONTENT_LENGTH, form.len())
        .body(Body::from(form.clone()))
        .unwrap();
    let resp = b.send(req).await;
    assert_eq!(resp.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_edge_headers(&resp, "edge 413");
    // Streamed without a length past the console's form limit.
    let chunks: Vec<Bytes> = form
        .as_bytes()
        .chunks(64 * 1024)
        .map(Bytes::copy_from_slice)
        .collect();
    let req = builder(&b)
        .body(Body::new(ChunkBody(chunks.into_iter())))
        .unwrap();
    let resp = b.send(req).await;
    assert_eq!(resp.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        h.store.tenant(ws).info().await.unwrap().unwrap().name,
        "Acme"
    );
}

/// A body of the given chunks, with no known length.
struct ChunkBody<I>(I);

impl<I: Iterator<Item = Bytes> + Unpin> hyper::body::Body for ChunkBody<I> {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        std::task::Poll::Ready(self.0.next().map(|c| Ok(hyper::body::Frame::data(c))))
    }
}

#[test]
fn translated_rate_limit_page() {
    for (lang, text) in [
        (Lang::ZhHant, "請求過於頻繁，請稍候再試。"),
        (Lang::Ja, "リクエストが多すぎます。"),
    ] {
        assert!(
            Tr::new(lang).t("error-rate-limited").contains(text),
            "{lang:?}"
        );
    }
}

#[tokio::test]
async fn first_refusal_per_window_is_recorded() {
    let h = limited_harness(true).await;
    let ws = h.workspace("Acme", OWNER).await;
    let path = format!("/console/w/{ws}/settings");
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&path).await.csrf();
    for _ in 0..BURST + 3 {
        b.post(&path, &csrf, &[("name", "Acme")]).await;
    }
    let events = wait_for_events(&h.store, 1).await;
    assert_eq!(events.len(), 1, "{events:?}");
    let e = &events[0];
    assert_eq!(e.kind, SecurityEventKind::RateLimited);
    assert_eq!(e.tenant, Some(ws));
    assert_eq!(e.actor_user_id.as_deref(), Some(OWNER));
    assert_eq!(
        e.detail.rate_limit_scope,
        Some(RateLimitScope::ConsoleWrite)
    );
    assert_eq!(e.detail.path.as_deref(), Some(path.as_str()));
    // No session material anywhere in the event.
    let cookie = b.session_cookie().unwrap();
    assert!(!format!("{e:?}").contains(&cookie));
}

/// Rate-limit events in `store`, waiting up to a few seconds for at least
/// `n` (they are written in the background), then a little longer to catch
/// extra ones.
pub(crate) async fn wait_for_events(store: &Store, n: usize) -> Vec<agents_store::SecurityEvent> {
    let filter = SecurityEventFilter {
        kind: Some(SecurityEventKind::RateLimited),
        ..SecurityEventFilter::default()
    };
    for _ in 0..100 {
        let events = store.security_events().query(&filter).await.unwrap();
        if events.len() >= n {
            tokio::time::sleep(StdDuration::from_millis(100)).await;
            return store.security_events().query(&filter).await.unwrap();
        }
        tokio::time::sleep(StdDuration::from_millis(30)).await;
    }
    store.security_events().query(&filter).await.unwrap()
}
