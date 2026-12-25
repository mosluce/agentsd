//! Blind acceptance tests (connectors-to-console), written from the spec:
//! Calendar links issued by the console return to a signed `/console/` path
//! with `?google=<outcome>`, never create or name a calendar
//! (gcal-multi-calendar D2), rename recorded calendars, and authorization
//! tool errors point at the console search.

mod common;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agents_connector_gcal::{CalendarError, MAX_CALENDAR_NAME_CHARS};
use agents_core::RunId;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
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

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn loc(resp: &Response) -> Option<String> {
    resp.headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned())
}

fn in_future() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600
}

fn signed_with_return(id: &str, r: &str, expires_at: u64) -> String {
    let payload = LinkPayload {
        tenant_id: agents_core::testing::TEST_TENANT_ID,
        agent_key: key_of(id),
        discord_user_id: "discord-user-1".into(),
        purpose: "gcal-connect".into(),
        expires_at,
        return_to: Some(r.into()),
    };
    signed_link::sign(&payload, LINK_KEY.as_bytes())
}

async fn console_link(h: &Harness, id: &str) -> Url {
    h.gcal
        .service()
        .console_connect_link(&spec(id), "discord-user-1", &return_path(id))
        .await
        .unwrap()
}

/// Runs the console flow; `extra` is the callback query after `state=`.
async fn console_flow(h: &Harness, id: &str, extra: &str) -> Response {
    let link = console_link(h, id).await;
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
    let state = query(&authorize, "state").unwrap();
    h.get(
        &format!("/calendar/callback?state={}&{extra}", enc(&state)),
        Some(&cookie),
    )
    .await
}

fn assert_returns_to(location: &str, r: &str, outcome: &str) {
    let path = location.strip_prefix(PUBLIC_URL).unwrap_or(location);
    assert!(path.starts_with(r), "{location} should go back to {r}");
    let rest = &path[r.len()..];
    assert!(rest.starts_with('?'), "{location}");
    let q: Vec<(String, String)> = url::form_urlencoded::parse(&rest.as_bytes()[1..])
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
        "/consolex/a",
        "/console//evil.example",
        "/console/\\evil.example",
    ] {
        assert!(
            h.gcal
                .service()
                .console_connect_link(&spec("agent-a"), "discord-user-1", r)
                .await
                .is_err(),
            "{r}"
        );
        let t = signed_with_return("agent-a", r, in_future());
        let resp = h
            .get(&format!("/calendar/connect?t={}", enc(&t)), None)
            .await;
        assert!(
            !resp.status().is_redirection(),
            "{r}: {} -> {:?}",
            resp.status(),
            loc(&resp)
        );
        assert!(resp.headers().get(header::SET_COOKIE).is_none(), "{r}");
    }
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn tampered_return_path_is_rejected_and_no_name_is_signed() {
    let h = Harness::start().await;
    let link = console_link(&h, "agent-a").await;
    let t = query(&link, "t").unwrap();
    let (body, tag) = t.split_once('.').unwrap();
    let orig: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
    assert_eq!(orig["r"], return_path("agent-a"));
    // Connecting never names a calendar (gcal-multi-calendar D2).
    assert!(orig.get("n").is_none(), "{orig}");
    for (field, val) in [
        ("r", "/console/w/other/agents/x/google"),
        ("r", "https://evil.example/"),
        ("n", "Hijacked"),
    ] {
        let mut v = orig.clone();
        v[field] = json!(val);
        let forged = format!(
            "{}.{tag}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&v).unwrap())
        );
        let resp = h
            .get(&format!("/calendar/connect?t={}", enc(&forged)), None)
            .await;
        assert!(!resp.status().is_redirection(), "{field}={val}");
        assert!(resp.headers().get(header::SET_COOKIE).is_none());
    }
    // Expired console link.
    let t = signed_with_return("agent-a", &return_path("agent-a"), 1);
    let resp = h
        .get(&format!("/calendar/connect?t={}", enc(&t)), None)
        .await;
    assert!(!resp.status().is_redirection());
    assert!(h.mock.requests().is_empty());
}

// ---- outcomes go back to the console ---------------------------------------

#[tokio::test]
async fn cancel_error_and_success_return_to_the_console_tab() {
    let h = Harness::start().await;
    let resp = console_flow(&h, "agent-b", "error=access_denied").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_returns_to(
        &loc(&resp).unwrap(),
        &return_path("agent-b"),
        "calendar-cancelled",
    );

    let resp = console_flow(&h, "agent-b", "code=bad-code").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_returns_to(
        &loc(&resp).unwrap(),
        &return_path("agent-b"),
        "calendar-error",
    );

    let resp = console_flow(&h, "agent-b", "code=code-b").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_returns_to(
        &loc(&resp).unwrap(),
        &return_path("agent-b"),
        "calendar-connected",
    );
    // Connected, and no calendar was created (gcal-multi-calendar D2).
    assert!(h.mock.calendar_inserts().is_empty());
    let status = h.gcal.service().status(&spec("agent-b")).await.unwrap();
    assert!(status.connected);
    assert!(status.calendars.is_empty());
}

#[tokio::test]
async fn reconnect_keeps_the_recorded_calendars() {
    let h = Harness::start().await;
    console_flow(&h, "agent-a", "code=code-a").await;
    let a = h.record_calendar("agent-a", "行程").await;
    let b = h.record_calendar("agent-a", "專案 X").await;
    h.gcal.service().disconnect(&spec("agent-a")).await.unwrap();
    let status = h.gcal.service().status(&spec("agent-a")).await.unwrap();
    assert!(!status.connected);
    assert_eq!(status.calendars.len(), 2, "records stay after disconnect");
    h.mock.clear_requests();

    let resp = console_flow(&h, "agent-a", "code=code-a").await;
    assert_returns_to(
        &loc(&resp).unwrap(),
        &return_path("agent-a"),
        "calendar-connected",
    );
    assert!(h.mock.calendar_requests().is_empty());
    let ids: Vec<String> = h
        .calendars_of("agent-a")
        .await
        .into_iter()
        .map(|c| c.calendar_id)
        .collect();
    assert_eq!(ids, [a, b]);
}

// ---- rename -----------------------------------------------------------------

#[tokio::test]
async fn rename_updates_google_and_the_record() {
    let h = Harness::start().await;
    let svc = h.gcal.service();
    let cal = h.record_calendar("agent-a", "行銷助理").await;
    // Not connected: no rename.
    assert!(matches!(
        svc.rename(&spec("agent-a"), &cal, "X").await,
        Err(CalendarError::NotConnected(_))
    ));
    console_flow(&h, "agent-a", "code=code-a").await;

    let name = svc
        .rename(&spec("agent-a"), &cal, " 行銷行事曆 ")
        .await
        .unwrap();
    assert_eq!(name, "行銷行事曆");
    assert_eq!(h.mock.calendar(&cal).unwrap().summary, "行銷行事曆");
    assert_eq!(
        svc.status(&spec("agent-a")).await.unwrap().calendars[0].name,
        "行銷行事曆"
    );

    // Invalid names change nothing and send nothing.
    h.mock.clear_requests();
    let long = "z".repeat(MAX_CALENDAR_NAME_CHARS + 1);
    for bad in ["", "   ", long.as_str()] {
        assert_eq!(
            svc.rename(&spec("agent-a"), &cal, bad).await.unwrap_err(),
            CalendarError::InvalidName,
            "{bad:?}"
        );
    }
    // A name of exactly the limit is fine.
    let ok = "y".repeat(MAX_CALENDAR_NAME_CHARS);
    assert_eq!(svc.rename(&spec("agent-a"), &cal, &ok).await.unwrap(), ok);
    h.mock.clear_requests();

    // Calendar deleted at Google → gone, and forgotten.
    h.mock.delete_calendar(&cal);
    assert!(matches!(
        svc.rename(&spec("agent-a"), &cal, "New").await,
        Err(CalendarError::CalendarGone(_))
    ));
    assert!(h.calendars_of("agent-a").await.is_empty());
}

// ---- tool errors ------------------------------------------------------------

async fn call(h: &Harness, id: &str, tool: &str, input: Value) -> ToolOutput {
    let tools: Vec<Arc<dyn Tool>> = h.gcal.tools();
    let spec = common::spec(id);
    let lazy = LazySandbox::new(
        Arc::new(FakeToolSandbox::new()),
        spec.clone(),
        RunId::new(),
        DEFAULT_TOOL_EXEC_TIMEOUT,
    );
    let ctx = ToolContext {
        agent: &spec,
        run_id: RunId::new(),
        conversation_id: None,
        sandbox: &lazy,
        max_result_bytes: 1 << 20,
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
    let mut h = Harness::start().await;
    let out = call(&h, "agent-b", "gcal_list_events", json!({})).await;
    assert!(out.is_error);
    assert_points_to_console(&out.content);

    // A calendar deleted at Google is not an authorization problem: it is
    // removed and reported, with no console hint (gcal-multi-calendar D6).
    console_flow(&h, "agent-b", "code=code-b").await;
    let cal = h.record_calendar("agent-b", "行程").await;
    h.mock.delete_calendar(&cal);
    let out = call(&h, "agent-b", "gcal_list_events", json!({})).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("removed_calendars"), "{}", out.content);
    assert!(!out.content.contains("Google services"), "{}", out.content);
    let out = call(
        &h,
        "agent-b",
        "gcal_list_events",
        json!({"calendar_id": cal}),
    )
    .await;
    assert!(out.is_error && out.content.starts_with("calendar not found"));

    console_flow(&h, "agent-c", "code=code-c").await;
    h.mock.revoke_grant(&refresh_for("code-c"));
    h.restart();
    // (An agent without calendars lists nothing without asking Google, so
    // the revoked grant shows when Google is needed.)
    let out = call(
        &h,
        "agent-c",
        "gcal_create_event",
        json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00"}),
    )
    .await;
    assert!(out.is_error);
    assert_points_to_console(&out.content);
    assert!(h.calendars_of("agent-c").await.is_empty());
}
