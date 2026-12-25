//! security-hardening 5.3 / 5.5: a stored Drive connection is recorded as
//! one `google_connected` event (tenant, actor, agent, client IP), without
//! any OAuth code or token; failed callbacks record nothing.

mod common;

use std::net::IpAddr;
use std::time::Duration;

use agents_store::{
    GoogleService, SecurityEvent, SecurityEventFilter, SecurityEventKind, SecurityLog,
};
use agents_web::ClientIp;
use axum::http::StatusCode;
use common::*;

async fn all(h: &Harness) -> Vec<SecurityEvent> {
    h.store
        .security_events()
        .query(&SecurityEventFilter::default())
        .await
        .unwrap()
}

/// Waits for `n` events (written in the background), then a little longer.
async fn events(h: &Harness, n: usize) -> Vec<SecurityEvent> {
    for _ in 0..200 {
        if all(h).await.len() >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    all(h).await
}

/// `h` with a security log, its requests coming from `ip` when given.
fn with_log(mut h: Harness, ip: Option<IpAddr>) -> Harness {
    h.gdrive.set_security_log(SecurityLog::new(&h.store));
    if let Some(ip) = ip {
        h.router = h.router.clone().layer(axum::middleware::from_fn(
            move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                req.extensions_mut().insert(ClientIp(ip));
                next.run(req).await
            },
        ));
    }
    h
}

#[tokio::test]
async fn connection_is_recorded_once_without_secrets() {
    let ip: IpAddr = "2001:db8::7".parse().unwrap();
    let h = with_log(Harness::start().await, Some(ip));
    let code = "code-a";
    h.connect("agent-a", code).await;
    let got = events(&h, 1).await;
    assert_eq!(got.len(), 1, "{got:#?}");
    let e = &got[0];
    assert_eq!(e.kind, SecurityEventKind::GoogleConnected);
    assert_eq!(e.tenant, Some(agents_core::testing::TEST_TENANT_ID));
    assert_eq!(e.actor_user_id.as_deref(), Some("discord-user-1"));
    assert_eq!(e.client_ip, Some(ip));
    assert_eq!(e.subject, None);
    assert_eq!(e.detail.google_service, Some(GoogleService::Drive));
    assert_eq!(e.detail.agent.as_deref(), Some("agent-a"));

    let text = format!("{e:?}");
    let mut secrets = h.mock.all_secrets();
    assert!(!secrets.is_empty());
    secrets.push(refresh_for(code));
    secrets.push(CLIENT_SECRET.to_owned());
    for s in secrets {
        assert!(!text.contains(&s), "{s} in {text}");
    }
}

#[tokio::test]
async fn without_the_edge_layer_the_ip_is_empty() {
    let h = with_log(Harness::start().await, None);
    h.connect("agent-a", "code-a").await;
    let got = events(&h, 1).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].client_ip, None);
}

#[tokio::test]
async fn failed_callbacks_record_nothing() {
    let h = with_log(Harness::start().await, None);
    let (authorize, cookie) = h.start_connect("agent-a").await;
    let state = query(&authorize, "state").unwrap();
    let resp = h
        .get(
            &format!("/drive/callback?state={state}&code=bad-code"),
            Some(&cookie),
        )
        .await;
    assert_ne!(resp.status(), StatusCode::SEE_OTHER);
    let (authorize, cookie) = h.start_connect("agent-a").await;
    let state = query(&authorize, "state").unwrap();
    h.get(
        &format!("/drive/callback?state={state}&error=access_denied"),
        Some(&cookie),
    )
    .await;
    assert!(events(&h, 0).await.is_empty());
}
