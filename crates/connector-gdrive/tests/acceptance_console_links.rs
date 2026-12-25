//! Blind acceptance tests (connectors-to-console), written from the spec:
//! Drive links issued by the console carry a signed return path `r` that the
//! flow goes back to (with `?google=<outcome>`), never anywhere else; the
//! Picker links back to the console and never mentions Discord; tool errors
//! point at the console search and contain no URL or slash command.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agents_core::RunId;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_store::DriveFileSource;
use agents_web::LinkPayload;
use agents_web::signed_link;
use axum::http::{StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::*;
use serde_json::{Value, json};
use url::Url;

fn return_path(id: &str) -> String {
    format!(
        "/console/w/{}/agents/{id}/google",
        agents_core::testing::TEST_TENANT_ID
    )
}

fn in_future() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600
}

fn signed_with_return(id: &str, purpose: &str, r: &str) -> String {
    let payload = LinkPayload {
        tenant_id: agents_core::testing::TEST_TENANT_ID,
        agent_key: key_of(id),
        discord_user_id: "discord-user-1".into(),
        purpose: purpose.into(),
        expires_at: in_future(),
        return_to: Some(r.into()),
    };
    signed_link::sign(&payload, LINK_KEY.as_bytes())
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn loc(resp: &Response) -> Option<String> {
    resp.headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned())
}

/// Opens a console connect link; returns (authorize URL, state cookie).
async fn start_console_connect(h: &Harness, id: &str) -> (Url, String) {
    let link = h
        .gdrive
        .service()
        .console_connect_link(&spec(id), "discord-user-1", &return_path(id))
        .await
        .unwrap();
    let resp = h.get(link.as_str(), None).await;
    assert!(resp.status().is_redirection(), "{}", resp.status());
    let authorize = Url::parse(location(&resp)).unwrap();
    let cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    (authorize, cookie)
}

async fn callback(h: &Harness, cookie: &str, state: &str, extra: &str) -> Response {
    h.get(
        &format!("/drive/callback?state={}&{extra}", enc(state)),
        Some(cookie),
    )
    .await
}

fn assert_returns_to(location: &str, r: &str, outcome: &str) {
    let path = location.strip_prefix(PUBLIC_URL).unwrap_or(location);
    assert!(path.starts_with(r), "{location} should go back to {r}");
    let rest = &path[r.len()..];
    assert!(rest.starts_with('?') || rest.is_empty(), "{location}");
    let q: Vec<(String, String)> =
        url::form_urlencoded::parse(rest.trim_start_matches('?').as_bytes())
            .into_owned()
            .collect();
    assert!(
        q.iter().any(|(k, v)| k == "google" && v == outcome),
        "{location} should carry google={outcome}"
    );
}

// ---- return path security -------------------------------------------------

#[tokio::test]
async fn return_path_outside_the_console_never_redirects() {
    let h = Harness::start().await;
    for r in [
        "https://evil.example/console/",
        "//evil.example/console/",
        "/console/../x",
        "/console/./x",
        "/consolex/a",
        "/drive/connect",
        "/console//evil.example",
        "/console/\\evil.example",
        "javascript:alert(1)",
    ] {
        // The console's service refuses to build such a link.
        assert!(
            h.gdrive
                .service()
                .console_connect_link(&spec("agent-a"), "discord-user-1", r)
                .await
                .is_err(),
            "{r}"
        );
        // A correctly signed link carrying it does not start anything.
        let t = signed_with_return("agent-a", "gdrive-connect", r);
        let resp = h.get(&format!("/drive/connect?t={}", enc(&t)), None).await;
        assert!(
            !resp.status().is_redirection(),
            "{r}: {} -> {:?}",
            resp.status(),
            loc(&resp)
        );
        assert!(resp.headers().get(header::SET_COOKIE).is_none(), "{r}");
        let t = signed_with_return("agent-a", "gdrive-pick", r);
        let resp = h.get(&format!("/drive/picker?t={}", enc(&t)), None).await;
        assert!(!resp.status().is_redirection(), "{r}");
        let body = body_string(resp).await;
        assert!(!body.contains("evil.example"), "{r}: {body}");
    }
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn tampered_return_path_is_rejected() {
    let h = Harness::start().await;
    let link = h
        .gdrive
        .service()
        .console_connect_link(&spec("agent-a"), "discord-user-1", &return_path("agent-a"))
        .await
        .unwrap();
    let t = query(&link, "t").unwrap();
    let (body, tag) = t.split_once('.').unwrap();
    let mut v: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
    assert_eq!(v["r"], return_path("agent-a"), "link carries r");
    for new_r in ["/console/w/other/agents/x/google", "https://evil.example/"] {
        v["r"] = json!(new_r);
        let forged = format!(
            "{}.{tag}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&v).unwrap())
        );
        let resp = h
            .get(&format!("/drive/connect?t={}", enc(&forged)), None)
            .await;
        assert!(!resp.status().is_redirection(), "{new_r}");
        assert!(resp.headers().get(header::SET_COOKIE).is_none());
    }
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn expired_console_link_is_rejected() {
    let h = Harness::start().await;
    let payload = LinkPayload {
        tenant_id: agents_core::testing::TEST_TENANT_ID,
        agent_key: key_of("agent-a"),
        discord_user_id: "discord-user-1".into(),
        purpose: "gdrive-connect".into(),
        expires_at: 1,
        return_to: Some(return_path("agent-a")),
    };
    let t = signed_link::sign(&payload, LINK_KEY.as_bytes());
    let resp = h.get(&format!("/drive/connect?t={}", enc(&t)), None).await;
    assert!(!resp.status().is_redirection());
    assert!(resp.status().is_client_error(), "{}", resp.status());
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn console_link_is_short_lived_and_carries_the_return_path() {
    let h = Harness::start().await;
    let link = h
        .gdrive
        .service()
        .console_connect_link(&spec("agent-a"), "discord-user-1", &return_path("agent-a"))
        .await
        .unwrap();
    assert!(link.as_str().starts_with(PUBLIC_URL));
    let t = query(&link, "t").unwrap();
    let p = signed_link::verify(&t, LINK_KEY.as_bytes(), SystemTime::now()).unwrap();
    assert_eq!(
        p.return_to.as_deref(),
        Some(return_path("agent-a").as_str())
    );
    assert_eq!(p.agent_key, key_of("agent-a"));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(p.expires_at <= now + 300 + 5, "TTL is 5 minutes");
}

// ---- outcomes go back to the console ---------------------------------------

#[tokio::test]
async fn cancelled_consent_returns_to_the_console_tab() {
    let h = Harness::start().await;
    let (authorize, cookie) = start_console_connect(&h, "agent-a").await;
    let state = query(&authorize, "state").unwrap();
    let resp = callback(&h, &cookie, &state, "error=access_denied").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_returns_to(
        &loc(&resp).unwrap(),
        &return_path("agent-a"),
        "drive-cancelled",
    );
    assert!(
        !h.store
            .has_drive_credential(&agent("agent-a"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn failed_exchange_returns_to_the_console_tab_with_error() {
    let h = Harness::start().await;
    let (authorize, cookie) = start_console_connect(&h, "agent-a").await;
    let state = query(&authorize, "state").unwrap();
    let resp = callback(&h, &cookie, &state, "code=bad-code").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_returns_to(&loc(&resp).unwrap(), &return_path("agent-a"), "drive-error");
    assert!(
        !h.store
            .has_drive_credential(&agent("agent-a"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn success_opens_the_picker_which_links_back_to_the_console() {
    let h = Harness::start().await;
    let (authorize, cookie) = start_console_connect(&h, "agent-a").await;
    let state = query(&authorize, "state").unwrap();
    let resp = callback(&h, &cookie, &state, "code=code-a").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let picker = loc(&resp).unwrap();
    assert!(
        picker.starts_with(&format!("{PUBLIC_URL}/drive/picker")),
        "authorization goes on to the Picker: {picker}"
    );
    assert!(
        h.store
            .has_drive_credential(&agent("agent-a"))
            .await
            .unwrap(),
        "authorization belongs to agent-a"
    );
    assert!(
        !h.store
            .has_drive_credential(&agent("agent-b"))
            .await
            .unwrap()
    );
    let resp = h.get(&picker, None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_string(resp).await;
    assert!(
        html.contains(&return_path("agent-a")),
        "Picker links back to the console tab"
    );
    assert!(!html.to_lowercase().contains("discord"), "{html}");
}

#[tokio::test]
async fn console_pick_link_opens_picker_linking_back() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.store
        .add_drive_file(
            &agent("agent-a"),
            "old-1",
            "Old",
            "text/plain",
            DriveFileSource::Picked,
        )
        .await
        .unwrap();
    let link = h
        .gdrive
        .service()
        .console_pick_link(&spec("agent-a"), "discord-user-1", &return_path("agent-a"))
        .await
        .unwrap();
    let resp = h.get(link.as_str(), None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_string(resp).await;
    assert!(html.contains(&return_path("agent-a")), "{html}");
    assert!(!html.to_lowercase().contains("discord"), "{html}");
    // Not connected: no pick link.
    assert!(
        h.gdrive
            .service()
            .console_pick_link(&spec("agent-b"), "discord-user-1", &return_path("agent-b"))
            .await
            .is_err()
    );
}

// ---- file removal through the service --------------------------------------

#[tokio::test]
async fn remove_files_only_touches_this_agents_list() {
    let h = Harness::start().await;
    let (a, b) = (agent("agent-a"), agent("agent-b"));
    for id in ["f1", "f2"] {
        h.store
            .add_drive_file(&a, id, id, "text/plain", DriveFileSource::Picked)
            .await
            .unwrap();
    }
    h.store
        .add_drive_file(&b, "fb", "fb", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();
    let removed = h
        .gdrive
        .service()
        .remove_files(&spec("agent-a"), &["f1".into(), "fb".into(), "zz".into()])
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let left: Vec<_> = h
        .store
        .list_drive_files(&a)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.file_id)
        .collect();
    assert_eq!(left, ["f2"]);
    assert_eq!(h.store.list_drive_files(&b).await.unwrap().len(), 1);
    // Nothing was sent to Google (files stay in Drive).
    assert!(h.mock.drive_requests().is_empty());
}

// ---- tool errors ------------------------------------------------------------

async fn call(h: &Harness, id: &str, tool: &str, input: Value) -> ToolOutput {
    let tools: Vec<Arc<dyn Tool>> = h.gdrive.tools();
    let spec = common::spec(id);
    let fake = FakeToolSandbox::new();
    let lazy = LazySandbox::new(
        Arc::new(fake),
        spec.clone(),
        RunId::new(),
        DEFAULT_TOOL_EXEC_TIMEOUT,
    );
    let ctx = ToolContext {
        agent: &spec,
        run_id: RunId::new(),
        conversation_id: None,
        sandbox: &lazy,
        max_result_bytes: 100_000,
    };
    let t = tools.iter().find(|t| t.name() == tool).unwrap();
    t.call(&ctx, input).await.unwrap()
}

fn assert_points_to_console(msg: &str) {
    assert!(msg.contains("Google services"), "{msg}");
    for bad in ["/drive", "/calendar", "http://", "https://", "www."] {
        assert!(!msg.contains(bad), "{bad} in {msg}");
    }
}

#[tokio::test]
async fn tool_errors_point_at_the_console_search() {
    let h = Harness::start().await;
    // Not authorized yet.
    let out = call(&h, "agent-a", "gdrive_list_files", json!({})).await;
    assert!(out.is_error);
    assert_points_to_console(&out.content);

    // File not in the allow-list.
    h.connect("agent-a", "code-a").await;
    h.mock.add_file("secret-1", "Secret", "text/plain", "x");
    let out = call(
        &h,
        "agent-a",
        "gdrive_read_file",
        json!({"file_id": "secret-1"}),
    )
    .await;
    assert!(out.is_error);
    assert!(out.content.contains("not authorized"), "{}", out.content);
    assert_points_to_console(&out.content);

    // Removed from the list → not authorized again.
    h.mock.add_file("doc-1", "Plan", "text/plain", "plan");
    h.store
        .add_drive_file(
            &agent("agent-a"),
            "doc-1",
            "Plan",
            "text/plain",
            DriveFileSource::Picked,
        )
        .await
        .unwrap();
    let ok = call(
        &h,
        "agent-a",
        "gdrive_read_file",
        json!({"file_id": "doc-1"}),
    )
    .await;
    assert!(!ok.is_error, "{}", ok.content);
    h.gdrive
        .service()
        .remove_files(&spec("agent-a"), &["doc-1".into()])
        .await
        .unwrap();
    let out = call(
        &h,
        "agent-a",
        "gdrive_read_file",
        json!({"file_id": "doc-1"}),
    )
    .await;
    assert!(out.is_error);
    assert!(out.content.contains("not authorized"), "{}", out.content);
    assert_points_to_console(&out.content);
    assert!(
        h.mock.state().files.contains_key("doc-1"),
        "file stays in Drive"
    );

    // Revoked refresh token.
    h.mock.revoke_grant(&refresh_for("code-a"));
    let mut h = h;
    h.restart();
    let out = call(&h, "agent-a", "gdrive_list_files", json!({})).await;
    // Listing may be served locally; reading needs Google.
    let out = if out.is_error {
        out
    } else {
        h.mock.add_file("doc-2", "D2", "text/plain", "x");
        h.store
            .add_drive_file(
                &agent("agent-a"),
                "doc-2",
                "D2",
                "text/plain",
                DriveFileSource::Picked,
            )
            .await
            .unwrap();
        call(
            &h,
            "agent-a",
            "gdrive_read_file",
            json!({"file_id": "doc-2"}),
        )
        .await
    };
    assert!(out.is_error, "{}", out.content);
    assert_points_to_console(&out.content);
}
