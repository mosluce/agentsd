//! Independent acceptance tests for tasks 10.1–10.6 (google-drive-connector
//! spec, agent-management "連接器憑證不跨 Agent", design D7/D8). They focus on
//! cross-agent isolation and on credentials never leaving the platform.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::time::{SystemTime, UNIX_EPOCH};

use agents_connector_gdrive::{DriveError, PICKER_FILES_PATH};
use agents_core::connector::{ToolError, ToolResult};
use agents_store::DriveFileSource;
use agents_web::LinkPayload;
use agents_web::signed_link;
use axum::http::{StatusCode, header};
use common::*;
use serde_json::{Value, json};
use url::Url;

const DOC: &str = "application/vnd.google-apps.document";

async fn call(h: &Harness, a: &str, tool: &str, args: Value) -> Result<ToolResult, ToolError> {
    h.gdrive.connector().call_tool(&spec(a), tool, args).await
}

async fn allow(h: &Harness, a: &str, id: &str, mime: &str) {
    h.store
        .add_drive_file(&agent(a), id, id, mime, DriveFileSource::Picked)
        .await
        .unwrap();
}

async fn file_ids(h: &Harness, a: &str) -> Vec<String> {
    let mut ids: Vec<_> = h
        .store
        .list_drive_files(&agent(a))
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.file_id)
        .collect();
    ids.sort();
    ids
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn signed(agent_id: &str, purpose: &str, expires_at: u64) -> String {
    signed_link::sign(
        &LinkPayload {
            tenant_id: agents_core::testing::TEST_TENANT_ID,
            agent_key: key_of(agent_id),
            discord_user_id: "discord-user-1".into(),
            purpose: purpose.into(),
            expires_at,
            return_to: None,
        },
        LINK_KEY.as_bytes(),
    )
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn callback_url(state: &str, code: &str) -> String {
    format!("/drive/callback?state={}&code={}", enc(state), enc(code))
}

/// The refresh token stored (decrypted) for agent `a`, if any.
async fn stored_refresh(h: &Harness, a: &str) -> Option<String> {
    let key = settings(&h.mock_url).master_key;
    h.store
        .drive_credential(&agent(a), &key)
        .await
        .unwrap()
        .map(|c| c.refresh_token.expose().to_owned())
}

/// Agents A and B both connected with their own grants and files.
async fn two_agents() -> Harness {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.connect("agent-b", "code-b").await;
    h.mock.add_file("a-doc", "A doc", DOC, "alpha secret");
    h.mock
        .add_file("b-txt", "B txt", "text/plain", "bravo secret");
    allow(&h, "agent-a", "a-doc", DOC).await;
    allow(&h, "agent-b", "b-txt", "text/plain").await;
    h.mock.clear_requests();
    h
}

// ---- 10.1 / 10.2: OAuth state is bound to the agent of the signed link ----

#[tokio::test]
async fn interleaved_connect_flows_store_each_credential_for_its_own_agent() {
    let h = Harness::start().await;
    let (auth_a, cookie_a) = h.start_connect("agent-a").await;
    let (auth_b, cookie_b) = h.start_connect("agent-b").await;
    let state_a = query(&auth_a, "state").unwrap();
    let state_b = query(&auth_b, "state").unwrap();
    assert_ne!(state_a, state_b);
    assert_ne!(
        query(&auth_a, "code_challenge"),
        query(&auth_b, "code_challenge"),
        "every flow needs its own PKCE verifier"
    );

    // A callback presenting B's state from A's browser is refused before
    // any code exchange and stores nothing.
    let resp = h
        .get(&callback_url(&state_b, "code-x"), Some(&cookie_a))
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(resp.headers().get(header::LOCATION).is_none());
    assert!(h.mock.token_requests("authorization_code").is_empty());
    assert_eq!(stored_refresh(&h, "agent-a").await, None);
    assert_eq!(stored_refresh(&h, "agent-b").await, None);

    // B finishes first, then A: each grant lands on the agent of its link.
    let resp = h
        .get(&callback_url(&state_b, "code-b"), Some(&cookie_b))
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let picker_b = Url::parse(location(&resp)).unwrap();
    let resp = h
        .get(&callback_url(&state_a, "code-a"), Some(&cookie_a))
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let picker_a = Url::parse(location(&resp)).unwrap();

    assert_eq!(
        stored_refresh(&h, "agent-a").await.as_deref(),
        Some(refresh_for("code-a").as_str())
    );
    assert_eq!(
        stored_refresh(&h, "agent-b").await.as_deref(),
        Some(refresh_for("code-b").as_str())
    );

    // The picker session issued by each callback names the right agent.
    for (picker, who) in [(&picker_a, "agent-a"), (&picker_b, "agent-b")] {
        assert_eq!(picker.path(), "/drive/picker");
        let t = query(picker, "t").unwrap();
        let p = signed_link::verify(&t, LINK_KEY.as_bytes(), SystemTime::now()).unwrap();
        assert_eq!(p.agent_key, key_of(who));
        assert_eq!(p.tenant_id, agents_core::testing::TEST_TENANT_ID);
        assert_eq!(p.purpose, "gdrive-pick");
        assert_eq!(p.discord_user_id, "discord-user-1");
        assert!(p.expires_at <= now_secs() + 600, "D8: at most 10 minutes");
    }

    // Each exchange sent its own verifier; no request carried the other.
    let exchanges = h.mock.token_requests("authorization_code");
    assert_eq!(exchanges.len(), 2);
    assert_ne!(
        exchanges[0].form()["code_verifier"],
        exchanges[1].form()["code_verifier"]
    );
}

#[tokio::test]
async fn connect_link_cannot_open_the_picker_and_no_token_is_minted() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.clear_requests();
    // Only a gdrive-pick session may open the Picker (which embeds a live
    // access token); a connect link of the same agent must not.
    let connect = signed("agent-a", "gdrive-connect", now_secs() + 600);
    for t in [
        connect,
        signed("agent-a", "gdrive-pick", now_secs() - 1),
        signed("not-enabled", "gdrive-pick", now_secs() + 600),
        String::new(),
    ] {
        let resp = h.get(&format!("/drive/picker?t={}", enc(&t)), None).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{t}");
        let html = body_string(resp).await;
        assert!(!html.contains("ya29."), "{html}");
        assert!(!html.contains(API_KEY), "{html}");
    }
    assert!(h.mock.requests().is_empty(), "no Google request");
}

// ---- 10.3: Picker ---------------------------------------------------------

#[tokio::test]
async fn picker_page_for_agent_b_embeds_b_token_and_tells_user_to_return_to_discord() {
    let mut h = two_agents().await;
    h.restart();
    let link = h
        .gdrive
        .service()
        .pick_link(&spec("agent-b"), "discord-user-9")
        .await
        .unwrap();
    let resp = h.get(link.as_str(), None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_string(resp).await;

    // The embedded token is a fresh access token from B's own grant.
    let refreshes = h.mock.token_requests("refresh_token");
    assert_eq!(refreshes.len(), 1);
    assert_eq!(refreshes[0].form()["refresh_token"], refresh_for("code-b"));
    let access = h.mock.state().access.clone();
    let embedded: Vec<_> = access.keys().filter(|t| html.contains(*t)).collect();
    assert_eq!(embedded.len(), 1, "{html}");
    assert_eq!(access[embedded[0]], refresh_for("code-b"));

    // Never a refresh token, the client secret or the master key.
    for secret in [
        refresh_for("code-a"),
        refresh_for("code-b"),
        CLIENT_SECRET.to_owned(),
        master_key_b64(),
        LINK_KEY.to_owned(),
    ] {
        assert!(!html.contains(&secret), "page leaks {secret}");
    }
    assert!(html.contains(PROJECT_NUMBER));
    assert!(html.contains("setAppId"));
    assert!(html.contains(API_KEY));
    assert!(html.contains("DocsView"));
    assert!(
        html.contains("Back to the console") && !html.contains("Discord"),
        "completion message: {html}"
    );
}

#[tokio::test]
async fn picker_post_only_writes_to_the_session_agent() {
    let h = two_agents().await;
    let t = query(
        &h.gdrive
            .service()
            .pick_link(&spec("agent-a"), "u")
            .await
            .unwrap(),
        "t",
    )
    .unwrap();
    // Extra fields naming another agent are ignored or rejected, never honoured.
    let resp = h
        .post_json(
            PICKER_FILES_PATH,
            &json!({
                "t": t,
                "agent_id": "agent-b",
                "agent": "agent-b",
                "files": [
                    { "id": "p1", "name": "One", "mimeType": "text/plain" },
                    { "id": "p2", "name": "Two", "mimeType": DOC },
                ],
            }),
        )
        .await;
    assert!(
        resp.status() == StatusCode::OK || resp.status().is_client_error(),
        "{}",
        resp.status()
    );
    let ok = resp.status() == StatusCode::OK;
    assert_eq!(file_ids(&h, "agent-b").await, ["b-txt"]);
    if ok {
        assert_eq!(file_ids(&h, "agent-a").await, ["a-doc", "p1", "p2"]);
    }
    // Picking never contacts Google.
    assert!(h.mock.requests().is_empty());

    // Picking the same file again keeps a single entry.
    let resp = h
        .post_json(
            PICKER_FILES_PATH,
            &json!({ "t": t, "files": [{ "id": "a-doc", "name": "A doc", "mimeType": DOC }] }),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let ids = file_ids(&h, "agent-a").await;
    assert_eq!(ids.iter().filter(|i| *i == "a-doc").count(), 1, "{ids:?}");
}

#[tokio::test]
async fn picker_post_with_a_session_issued_before_disconnect_is_refused() {
    let h = two_agents().await;
    let link = h
        .gdrive
        .service()
        .pick_link(&spec("agent-a"), "u")
        .await
        .unwrap();
    let t = query(&link, "t").unwrap();
    h.gdrive
        .service()
        .disconnect(&spec("agent-a"))
        .await
        .unwrap();
    h.mock.clear_requests();

    // The still-valid link no longer opens a working Picker...
    let resp = h.get(link.as_str(), None).await;
    assert_ne!(resp.status(), StatusCode::OK);
    let html = body_string(resp).await;
    assert!(!html.contains("ya29."), "{html}");
    // ...and cannot repopulate the deleted allow-list.
    let resp = h
        .post_json(
            PICKER_FILES_PATH,
            &json!({ "t": t, "files": [{ "id": "p1", "name": "One", "mimeType": "text/plain" }] }),
        )
        .await;
    assert_ne!(resp.status(), StatusCode::OK);
    assert!(file_ids(&h, "agent-a").await.is_empty());
    assert!(
        h.mock.drive_requests().is_empty() && h.mock.token_requests("refresh_token").is_empty()
    );
}

// ---- 10.4: tools and the allow-list ---------------------------------------

#[tokio::test]
async fn unconnected_agent_cannot_borrow_another_agents_credential() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_file("a-doc", "A doc", DOC, "alpha secret");
    allow(&h, "agent-a", "a-doc", DOC).await;
    // Agent C has an allow-list entry but no credential of its own.
    allow(&h, "agent-c", "a-doc", DOC).await;
    h.mock.clear_requests();

    for (tool, args) in [
        ("read_file", json!({ "file_id": "a-doc" })),
        ("read_file", json!({ "file_id": "unknown" })),
        ("create_file", json!({ "name": "x.txt", "content": "x" })),
        ("update_file", json!({ "file_id": "a-doc", "content": "x" })),
    ] {
        let err = call(&h, "agent-c", tool, args).await.unwrap_err();
        match &err {
            ToolError::NotAuthorized(m) => assert!(m.contains("Google services"), "{tool}: {m}"),
            ToolError::ResourceNotAuthorized(_) => {}
            other => panic!("{tool}: {other:?}"),
        }
    }
    assert!(
        h.mock.requests().is_empty(),
        "C's calls reached Google: {:?}",
        h.mock.requests()
    );
    assert_eq!(file_ids(&h, "agent-c").await, ["a-doc"]);
}

#[tokio::test]
async fn cross_agent_tool_calls_are_refused_without_contacting_google() {
    let h = two_agents().await;
    for (who, tool, args) in [
        ("agent-a", "read_file", json!({ "file_id": "b-txt" })),
        (
            "agent-a",
            "update_file",
            json!({ "file_id": "b-txt", "content": "overwrite" }),
        ),
        ("agent-b", "read_file", json!({ "file_id": "a-doc" })),
        (
            "agent-b",
            "update_file",
            json!({ "file_id": "a-doc", "content": "overwrite" }),
        ),
    ] {
        let err = call(&h, who, tool, args).await.unwrap_err();
        assert!(
            matches!(err, ToolError::ResourceNotAuthorized(_)),
            "{who} {tool}: {err:?}"
        );
    }
    assert!(h.mock.requests().is_empty());
    assert_eq!(h.mock.state().files["b-txt"].content, "bravo secret");
    assert_eq!(h.mock.state().files["a-doc"].content, "alpha secret");

    // A file created by A is A's only.
    let out = call(
        &h,
        "agent-a",
        "create_file",
        json!({ "name": "report.txt", "content": "made by A" }),
    )
    .await
    .unwrap();
    let created: Value = serde_json::from_str(&out.text).unwrap();
    let new_id = created["created"]["id"].as_str().unwrap().to_owned();
    let entry = h
        .store
        .drive_file(&agent("agent-a"), &new_id)
        .await
        .unwrap()
        .expect("created file allow-listed for A");
    assert_eq!(entry.source, DriveFileSource::Created);
    assert_eq!(file_ids(&h, "agent-b").await, ["b-txt"]);
    // The upload used A's grant.
    let access = h.mock.state().access.clone();
    let upload = h
        .mock
        .requests()
        .into_iter()
        .find(|r| r.path.contains("/upload/"))
        .unwrap();
    let bearer = upload.auth.unwrap();
    assert_eq!(
        access[bearer.strip_prefix("Bearer ").unwrap()],
        refresh_for("code-a")
    );
    // Then A can read and update it; B still cannot.
    call(&h, "agent-a", "read_file", json!({ "file_id": new_id }))
        .await
        .unwrap();
    call(
        &h,
        "agent-a",
        "update_file",
        json!({ "file_id": new_id, "content": "v2" }),
    )
    .await
    .unwrap();
    h.mock.clear_requests();
    let err = call(&h, "agent-b", "read_file", json!({ "file_id": new_id }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ToolError::ResourceNotAuthorized(_)),
        "{err:?}"
    );
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn list_files_reports_created_and_picked_entries_of_the_caller_only() {
    let h = two_agents().await;
    call(
        &h,
        "agent-b",
        "create_file",
        json!({ "name": "b-new.txt", "content": "hi" }),
    )
    .await
    .unwrap();
    let out = call(&h, "agent-a", "list_files", json!({})).await.unwrap();
    assert!(out.text.contains("a-doc"), "{}", out.text);
    assert!(!out.text.contains("b-txt") && !out.text.contains("b-new"));
    let out = call(&h, "agent-b", "list_files", json!({})).await.unwrap();
    let v: Value = serde_json::from_str(&out.text).unwrap();
    let mut sources: Vec<_> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["source"].as_str().unwrap().to_owned())
        .collect();
    sources.sort();
    assert_eq!(sources, ["created", "picked"]);
}

// ---- 10.5: refresh, invalid_grant, disconnect -----------------------------

#[tokio::test]
async fn concurrent_calls_after_restart_share_one_refresh() {
    let mut h = two_agents().await;
    h.restart();
    let connector = h.gdrive.connector();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let c = connector.clone();
        set.spawn(async move {
            c.call_tool(&spec("agent-a"), "read_file", json!({ "file_id": "a-doc" }))
                .await
        });
    }
    while let Some(r) = set.join_next().await {
        assert_eq!(
            read_body(&r.unwrap().unwrap().text),
            "EXPORT[text/plain]:alpha secret"
        );
    }
    assert_eq!(h.mock.token_requests("refresh_token").len(), 1);
}

#[tokio::test]
async fn invalid_grant_for_a_does_not_affect_b_and_reconnect_recovers() {
    let mut h = two_agents().await;
    h.restart();
    h.mock.revoke_grant(&refresh_for("code-a"));

    let err = call(&h, "agent-a", "read_file", json!({ "file_id": "a-doc" }))
        .await
        .unwrap_err();
    match err {
        ToolError::NotAuthorized(m) => assert!(m.contains("Google services"), "{m}"),
        other => panic!("{other:?}"),
    }
    // B keeps working with its own grant.
    let out = call(&h, "agent-b", "read_file", json!({ "file_id": "b-txt" }))
        .await
        .unwrap();
    assert_eq!(read_body(&out.text), "bravo secret");

    // Re-running /drive connect replaces A's credential and restores access;
    // the allow-list survives reconnection.
    h.connect("agent-a", "code-a2").await;
    assert_eq!(
        stored_refresh(&h, "agent-a").await.as_deref(),
        Some(refresh_for("code-a2").as_str())
    );
    h.restart();
    let out = call(&h, "agent-a", "read_file", json!({ "file_id": "a-doc" }))
        .await
        .unwrap();
    assert_eq!(read_body(&out.text), "EXPORT[text/plain]:alpha secret");
    let last = h.mock.token_requests("refresh_token").pop().unwrap();
    assert_eq!(last.form()["refresh_token"], refresh_for("code-a2"));
}

#[tokio::test]
async fn disconnect_a_revokes_only_a_and_leaves_b_intact() {
    let h = two_agents().await;
    let out = h
        .gdrive
        .service()
        .disconnect(&spec("agent-a"))
        .await
        .unwrap();
    assert!(out.had_credential);
    assert_eq!(out.revocation, Ok(()));

    let revokes: Vec<_> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/revoke"))
        .collect();
    assert_eq!(revokes.len(), 1);
    let revoked = revokes[0].form()["token"].clone();
    // Revocation targets A's grant (refresh token, or an access token of A).
    let access = h.mock.state().access.clone();
    assert!(
        revoked == refresh_for("code-a") || access.get(&revoked) == Some(&refresh_for("code-a")),
        "revoked {revoked}"
    );
    assert_ne!(revoked, refresh_for("code-b"));

    assert_eq!(stored_refresh(&h, "agent-a").await, None);
    assert!(file_ids(&h, "agent-a").await.is_empty());
    assert_eq!(
        stored_refresh(&h, "agent-b").await.as_deref(),
        Some(refresh_for("code-b").as_str())
    );
    assert_eq!(file_ids(&h, "agent-b").await, ["b-txt"]);

    // /drive pick for A now asks to connect; B can still pick.
    let err = h
        .gdrive
        .service()
        .pick_link(&spec("agent-a"), "u")
        .await
        .unwrap_err();
    assert!(matches!(err, DriveError::NotConnected(_)), "{err}");
    h.gdrive
        .service()
        .pick_link(&spec("agent-b"), "u")
        .await
        .unwrap();

    // A's cached access token is not used any more.
    h.mock.clear_requests();
    let err = call(
        &h,
        "agent-a",
        "create_file",
        json!({ "name": "n", "content": "c" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ToolError::NotAuthorized(_)), "{err:?}");
    assert!(h.mock.requests().is_empty());
    call(&h, "agent-b", "read_file", json!({ "file_id": "b-txt" }))
        .await
        .unwrap();
}

#[tokio::test]
async fn disconnect_of_never_connected_agent_does_not_call_google() {
    let h = Harness::start().await;
    let out = h
        .gdrive
        .service()
        .disconnect(&spec("agent-b"))
        .await
        .unwrap();
    assert!(!out.had_credential);
    assert!(out.revocation.is_ok());
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn drive_commands_refuse_agents_without_the_connector() {
    let h = Harness::start().await;
    let svc = h.gdrive.service();
    let x = spec("not-enabled");
    assert!(matches!(
        svc.connect_link(&x, "u").await.unwrap_err(),
        DriveError::NotEnabled(_)
    ));
    assert!(matches!(
        svc.pick_link(&x, "u").await.unwrap_err(),
        DriveError::NotEnabled(_)
    ));
}
