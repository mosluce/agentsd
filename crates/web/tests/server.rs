//! Public listener: merged routes, graceful shutdown, bind errors, header
//! read timeout, peer address and edge headers (security-hardening 3.1).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agents_web::{ClientIp, PublicRouter, WebServer, WebSettings};
use axum::Router;
use axum::extract::ConnectInfo;
use axum::routing::get;
use reqwest::StatusCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;

const LOOPBACK_ANY_PORT: &str = "127.0.0.1:0";

async fn status(url: String) -> StatusCode {
    reqwest::get(url).await.unwrap().status()
}

struct Running {
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<Result<(), agents_web::WebError>>,
}

async fn start(public: PublicRouter, settings: WebSettings) -> Running {
    let server = WebServer::bind(LOOPBACK_ANY_PORT, public, settings)
        .await
        .unwrap();
    let addr = server.public_addr().unwrap();
    let (stop, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));
    Running {
        addr,
        stop: Some(stop),
        handle,
    }
}

#[tokio::test]
async fn public_router_serves_merged_routes() {
    let public = PublicRouter::new().merge(Router::new().route("/hello", get(|| async { "hi" })));
    let r = start(public, WebSettings::default()).await;
    let public_addr = r.addr;

    assert_eq!(
        status(format!("http://{public_addr}/hello")).await,
        StatusCode::OK
    );
    assert_eq!(
        status(format!("http://{public_addr}/mcp/gdrive")).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn shutdown_stops_the_listener() {
    let mut r = start(PublicRouter::new(), WebSettings::default()).await;
    let public_addr = r.addr;

    r.stop.take().unwrap().send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), r.handle)
        .await
        .expect("server stops after shutdown")
        .unwrap()
        .unwrap();
    assert!(
        reqwest::get(format!("http://{public_addr}/"))
            .await
            .is_err(),
        "{public_addr}"
    );
}

#[tokio::test]
async fn bind_error_names_the_listener() {
    let taken = tokio::net::TcpListener::bind(LOOPBACK_ANY_PORT)
        .await
        .unwrap();
    let addr = taken.local_addr().unwrap();
    let Err(err) = WebServer::bind(addr, PublicRouter::new(), WebSettings::default()).await else {
        panic!("binding an address in use must fail");
    };
    assert!(err.to_string().contains("public"), "{err}");
}

#[tokio::test]
async fn responses_carry_the_edge_headers_and_requests_the_peer() {
    let routes = Router::new().route(
        "/who",
        get(
            |ConnectInfo(peer): ConnectInfo<SocketAddr>,
             axum::Extension(ip): axum::Extension<ClientIp>| async move {
                format!("{} {}", peer.ip(), ip.0)
            },
        ),
    );
    let r = start(PublicRouter::new().merge(routes), WebSettings::default()).await;
    let resp = reqwest::Client::new()
        .get(format!("http://{}/who", r.addr))
        // Not configured as the client IP header: ignored.
        .header("CF-Connecting-IP", "198.51.100.1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()["strict-transport-security"],
        "max-age=31536000; includeSubDomains"
    );
    assert_eq!(resp.text().await.unwrap(), "127.0.0.1 127.0.0.1");

    let resp = reqwest::get(format!("http://{}/missing", r.addr))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        resp.headers()["content-security-policy"],
        "frame-ancestors 'none'"
    );
}

fn short_header_timeout() -> WebSettings {
    WebSettings {
        header_read_timeout: Duration::from_millis(500),
        ..WebSettings::default()
    }
}

/// Read until the server closes the connection (EOF or reset), or give up
/// after `limit`. Returns how long it took.
async fn wait_closed(stream: &mut TcpStream, limit: Duration) -> Option<Duration> {
    let started = Instant::now();
    let mut buf = [0u8; 1024];
    loop {
        match tokio::time::timeout(
            limit.saturating_sub(started.elapsed()),
            stream.read(&mut buf),
        )
        .await
        {
            Err(_) => return None,
            Ok(Ok(0) | Err(_)) => return Some(started.elapsed()),
            Ok(Ok(_)) => {}
        }
    }
}

#[tokio::test]
async fn slow_header_sender_is_disconnected_while_others_are_served() {
    let routes = Router::new().route("/hello", get(|| async { "hi" }));
    let r = start(PublicRouter::new().merge(routes), short_header_timeout()).await;

    let started = Instant::now();
    let mut slow = TcpStream::connect(r.addr).await.unwrap();
    slow.write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\n")
        .await
        .unwrap();
    // Keep trickling header lines, never finishing them.
    let trickle = tokio::spawn(async move {
        for i in 0..40 {
            if slow
                .write_all(format!("X-Slow-{i}: a\r\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        slow
    });
    // A normal client is served meanwhile.
    assert_eq!(
        status(format!("http://{}/hello", r.addr)).await,
        StatusCode::OK
    );
    let mut slow = trickle.await.unwrap();
    let closed = wait_closed(&mut slow, Duration::from_secs(2)).await;
    assert!(closed.is_some(), "slow connection must be closed");
    // Closed long before the client would have finished trickling (4 s).
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        status(format!("http://{}/hello", r.addr)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn silent_connection_is_closed_after_the_header_timeout() {
    let r = start(PublicRouter::new(), short_header_timeout()).await;
    // Nothing at all, and a partial HTTP/2 preface (protocol detection).
    for first in [&b""[..], &b"PRI * HT"[..]] {
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        s.write_all(first).await.unwrap();
        let closed = wait_closed(&mut s, Duration::from_secs(3))
            .await
            .expect("idle connection must be closed");
        assert!(closed >= Duration::from_millis(400), "{closed:?}");
    }
}

#[tokio::test]
async fn in_flight_request_completes_during_shutdown() {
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
                tokio::time::sleep(Duration::from_millis(500)).await;
                "done"
            }
        }),
    );
    let mut r = start(PublicRouter::new().merge(slow), WebSettings::default()).await;
    let url = format!("http://{}/slow", r.addr);
    let request = tokio::spawn(async move { reqwest::get(url).await?.text().await });
    entered_rx.await.unwrap();
    r.stop.take().unwrap().send(()).unwrap();

    let body = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .expect("request finishes")
        .unwrap()
        .expect("in-flight request is not cut off");
    assert_eq!(body, "done");
    tokio::time::timeout(Duration::from_secs(5), r.handle)
        .await
        .expect("run returns after draining")
        .unwrap()
        .unwrap();
    // No new connections after shutdown.
    assert!(TcpStream::connect(r.addr).await.is_err());
}
