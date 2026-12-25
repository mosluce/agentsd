//! connectors-to-console 2.1: a flow started from the console carries a
//! signed return path; the callback and the Picker lead back there with the
//! outcome in `?google=`, never to "return to Discord".

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::time::{SystemTime, UNIX_EPOCH};

use agents_web::LinkPayload;
use agents_web::signed_link;
use axum::http::{StatusCode, header};
use common::*;
use url::Url;

const BACK: &str = "/console/w/t/agents/agent-a/google";

fn link(agent_id: &str, purpose: &str, path: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut payload = LinkPayload {
        tenant_id: agents_core::testing::TEST_TENANT_ID,
        agent_key: key_of(agent_id),
        discord_user_id: "discord-user-1".into(),
        purpose: purpose.into(),
        expires_at: now + 300,
        return_to: None,
    };
    payload = payload.returning_to(BACK);
    let t = signed_link::sign(&payload, LINK_KEY.as_bytes());
    let mut u = Url::parse(PUBLIC_URL).unwrap().join(path).unwrap();
    u.query_pairs_mut().append_pair("t", &t);
    u.to_string()
}

/// Start a console connect flow: (authorize URL, state cookie).
async fn start(h: &Harness) -> (Url, String) {
    let resp = h
        .get(&link("agent-a", "gdrive-connect", "/drive/connect"), None)
        .await;
    assert!(resp.status().is_redirection(), "{}", resp.status());
    let authorize = Url::parse(location(&resp)).unwrap();
    let cookie = resp.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    (authorize, cookie)
}

#[tokio::test]
async fn cancel_returns_to_the_console() {
    let h = Harness::start().await;
    let (authorize, cookie) = start(&h).await;
    let state = query(&authorize, "state").unwrap();
    let resp = h
        .get(
            &format!("/drive/callback?state={state}&error=access_denied"),
            Some(&cookie),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&resp), format!("{BACK}?google=drive-cancelled"));
    assert!(
        !h.store
            .has_drive_credential(&agent("agent-a"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn rejected_code_returns_to_the_console_with_an_error() {
    let h = Harness::start().await;
    let (authorize, cookie) = start(&h).await;
    let state = query(&authorize, "state").unwrap();
    let resp = h
        .get(
            &format!("/drive/callback?state={state}&code=bad-code"),
            Some(&cookie),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&resp), format!("{BACK}?google=drive-error"));
}

#[tokio::test]
async fn success_opens_the_picker_which_links_back_to_the_console() {
    let h = Harness::start().await;
    let (authorize, cookie) = start(&h).await;
    let state = query(&authorize, "state").unwrap();
    let resp = h
        .get(
            &format!("/drive/callback?state={state}&code=code-a"),
            Some(&cookie),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let picker = location(&resp).to_owned();
    assert!(picker.contains("/drive/picker?t="), "{picker}");
    assert!(
        h.store
            .has_drive_credential(&agent("agent-a"))
            .await
            .unwrap()
    );

    let html = body_string(h.get(&picker, None).await).await;
    assert!(
        html.contains(&format!("\"backDone\":\"{BACK}?google=drive-files-added\"")),
        "{html}"
    );
    assert!(
        html.contains(&format!("\"backCancel\":\"{BACK}?google=drive-connected\"")),
        "{html}"
    );
    assert!(html.contains("Back to the console"));
    assert!(!html.contains("Discord"));
}

#[tokio::test]
async fn add_files_link_from_the_console_links_back() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    let html = body_string(
        h.get(&link("agent-a", "gdrive-pick", "/drive/picker"), None)
            .await,
    )
    .await;
    assert!(
        html.contains(&format!("\"backDone\":\"{BACK}?google=drive-files-added\"")),
        "{html}"
    );
}

#[tokio::test]
async fn links_without_a_console_page_keep_a_neutral_page() {
    let h = Harness::start().await;
    let (authorize, cookie) = h.start_connect("agent-a").await;
    let state = query(&authorize, "state").unwrap();
    let resp = h
        .get(
            &format!("/drive/callback?state={state}&error=access_denied"),
            Some(&cookie),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let page = body_string(resp).await;
    assert!(page.contains("not connected"), "{page}");
    assert!(!page.contains("Discord"), "{page}");
}

#[tokio::test]
async fn a_forged_return_path_is_refused() {
    let h = Harness::start().await;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // Correctly signed, but pointing off the console (a buggy issuer).
    let payload = LinkPayload {
        tenant_id: agents_core::testing::TEST_TENANT_ID,
        agent_key: key_of("agent-a"),
        discord_user_id: "u".into(),
        purpose: "gdrive-connect".into(),
        expires_at: now + 300,
        return_to: Some("https://evil.example/".into()),
    };
    let t = signed_link::sign(&payload, LINK_KEY.as_bytes());
    let resp = h
        .get(&format!("/drive/connect?t={}", urlencode(&t)), None)
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(resp.headers().get(header::LOCATION).is_none());
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}
