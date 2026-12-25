//! Tasks 4.1–4.4: the `gcal_*` platform tools through the core `Tool`
//! interface, against the local Google mock.

mod common;

use std::sync::Arc;

use agents_connector_gcal::TOOL_NAMES;
use agents_core::RunId;
use agents_core::sandbox::SandboxError;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_model::{MessagesRequest, ProviderKind, wire_body};
use common::*;
use serde_json::{Value, json};

struct Rig {
    h: Harness,
    tools: Vec<Arc<dyn Tool>>,
    fake: FakeToolSandbox,
}

impl Rig {
    async fn new() -> Self {
        let h = Harness::start().await;
        let tools = h.gcal.tools();
        Self {
            h,
            tools,
            fake: FakeToolSandbox::new(),
        }
    }

    /// A rig where `agent-a` and `agent-b` completed the OAuth flow and
    /// each created one (default) calendar.
    async fn connected() -> Self {
        let rig = Self::new().await;
        rig.h.connect_ok("agent-a", "code-a").await;
        rig.h.connect_ok("agent-b", "code-b").await;
        rig.with_calendar("agent-a").await;
        rig.with_calendar("agent-b").await;
        rig.h.mock.clear_requests();
        rig
    }

    /// Let `id` create a calendar named after it (its first one becomes
    /// the default); returns the calendar id.
    async fn with_calendar(&self, id: &str) -> String {
        let v = self
            .ok(
                id,
                "gcal_create_calendar",
                json!({"name": default_name(id)}),
            )
            .await;
        v["created"]["calendar_id"].as_str().unwrap().to_owned()
    }

    async fn call_spec(
        &self,
        spec: &agents_core::AgentSpec,
        cap: usize,
        tool: &str,
        input: Value,
    ) -> ToolOutput {
        let lazy = LazySandbox::new(
            Arc::new(self.fake.clone()),
            spec.clone(),
            RunId::new(),
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent: spec,
            run_id: RunId::new(),
            conversation_id: None,
            sandbox: &lazy,
            max_result_bytes: cap,
        };
        let t = self
            .tools
            .iter()
            .find(|t| t.name() == tool)
            .expect("tool exists");
        let out = t.call(&ctx, input).await.unwrap();
        assert!(!lazy.started(), "Calendar tools never start the sandbox");
        out
    }

    async fn call_with(&self, id: &str, cap: usize, tool: &str, input: Value) -> ToolOutput {
        self.call_spec(&spec(id), cap, tool, input).await
    }

    async fn call(&self, id: &str, tool: &str, input: Value) -> ToolOutput {
        self.call_with(id, 1 << 20, tool, input).await
    }

    async fn ok(&self, id: &str, tool: &str, input: Value) -> Value {
        let out = self.call(id, tool, input).await;
        assert!(!out.is_error, "{}", out.content);
        serde_json::from_str(&out.content).expect("JSON result")
    }

    async fn err(&self, id: &str, tool: &str, input: Value) -> String {
        let out = self.call(id, tool, input).await;
        assert!(out.is_error, "expected an error: {}", out.content);
        out.content
    }

    async fn calendar_id(&self, id: &str) -> String {
        self.h
            .agent_store(id)
            .await
            .default_calendar()
            .await
            .unwrap()
            .expect("default calendar")
            .calendar_id
    }

    async fn create(&self, id: &str, summary: &str) -> String {
        let v = self
            .ok(
                id,
                "gcal_create_event",
                json!({"summary": summary, "start": "2026-11-06T15:00", "end": "2026-11-06T16:00"}),
            )
            .await;
        v["created"]["id"].as_str().unwrap().to_owned()
    }
}

fn reminder_30() -> Value {
    json!([{"method": "popup", "minutes": 30}])
}

// ---- 4.1: validation never reaches Google -------------------------------

#[tokio::test]
async fn calendar_tools_report_the_google_calendar_category() {
    let rig = Rig::new().await;
    assert_eq!(rig.tools.len(), TOOL_NAMES.len());
    for tool in &rig.tools {
        assert_eq!(
            tool.category(),
            agents_core::tool::ToolCategory::GoogleCalendar,
            "{}",
            tool.name()
        );
    }
}

#[tokio::test]
async fn invalid_arguments_send_no_request() {
    let rig = Rig::connected().await;
    let cases: Vec<(&str, Value, &str)> = vec![
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "2026-11-06T16:00", "end": "2026-11-06T15:00"}),
            "after start",
        ),
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "soon", "end": "2026-11-06T15:00"}),
            "not a valid time",
        ),
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "time_zone": "Taipei"}),
            "IANA",
        ),
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "recurrence": ["FREQ=DAILY"]}),
            "RRULE:",
        ),
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "reminders": [{"method": "sms", "minutes": 5}]}),
            "invalid arguments",
        ),
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "reminders": [{"method": "popup", "minutes": 50000}]}),
            "40320",
        ),
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "calendarId": "primary"}),
            "unknown field",
        ),
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "attendees": [{"email": "a@example.com"}]}),
            "unknown field",
        ),
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "conferenceData": {}}),
            "unknown field",
        ),
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "2026-11-06", "end": "2026-11-06", "all_day": true}),
            "after start",
        ),
        (
            "gcal_update_event",
            json!({"event_id": "e1"}),
            "nothing to update",
        ),
        (
            "gcal_update_event",
            json!({"event_id": "e1", "start": "2026-11-06T15:00"}),
            "both start and end",
        ),
        (
            "gcal_update_event",
            json!({"event_id": "e1", "summary": "x", "calendarId": "primary"}),
            "unknown field",
        ),
        ("gcal_delete_event", json!({"event_id": ""}), "event_id"),
        (
            "gcal_delete_event",
            json!({"event_id": "e1", "calendarId": "primary"}),
            "unknown field",
        ),
        (
            "gcal_list_events",
            json!({"max_results": 500}),
            "max_results",
        ),
        (
            "gcal_list_events",
            json!({"time_min": "2026-11-10", "time_max": "2026-11-01"}),
            "after time_min",
        ),
        (
            "gcal_list_events",
            json!({"calendarId": "primary"}),
            "unknown field",
        ),
    ];
    for (tool, input, needle) in cases {
        let msg = rig.err("agent-a", tool, input.clone()).await;
        assert!(
            msg.starts_with("invalid arguments"),
            "{tool} {input}: {msg}"
        );
        assert!(msg.contains(needle), "{tool} {input}: {msg}");
    }
    assert!(
        rig.h.mock.requests().is_empty(),
        "no Google request: {:?}",
        rig.h.mock.requests()
    );
    assert_eq!(rig.h.mock.state().created_events, 0);
}

// ---- 4.2: requests -----------------------------------------------------------

#[tokio::test]
async fn create_event_with_reminder_on_dedicated_calendar() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let v = rig
        .ok(
            "agent-a",
            "gcal_create_event",
            json!({
                "summary": "繳電話費", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00",
                "time_zone": "Asia/Taipei", "reminders": reminder_30(),
                "description": "d", "location": "home",
                "recurrence": ["RRULE:FREQ=MONTHLY;BYMONTHDAY=6"]
            }),
        )
        .await;
    let ev = &v["created"];
    assert_eq!(ev["summary"], "繳電話費");
    assert_eq!(ev["start"], "2026-11-06T15:00:00+08:00");
    assert_eq!(ev["end"], "2026-11-06T16:00:00+08:00");
    assert_eq!(ev["time_zone"], "Asia/Taipei");
    assert_eq!(ev["all_day"], false);
    assert_eq!(ev["recurrence"][0], "RRULE:FREQ=MONTHLY;BYMONTHDAY=6");
    assert_eq!(
        ev["reminders"],
        json!({"use_default": false, "overrides": [{"method": "popup", "minutes": 30}]})
    );
    assert!(ev["html_link"].as_str().unwrap().starts_with("https://"));
    let eid = ev["id"].as_str().unwrap();

    let reqs = rig.h.mock.calendar_requests();
    let post = reqs.iter().find(|r| r.method == "POST").unwrap();
    assert_eq!(post.path, format!("/g/calendar/v3/calendars/{cal}/events"));
    assert_eq!(
        post.query_map().get("sendUpdates").map(String::as_str),
        Some("none")
    );
    let body = post.json();
    assert_eq!(
        body["reminders"],
        json!({"useDefault": false, "overrides": [{"method": "popup", "minutes": 30}]})
    );
    assert_eq!(body["start"]["timeZone"], "Asia/Taipei");
    assert!(body.get("attendees").is_none() && body.get("conferenceData").is_none());
    assert!(rig.h.mock.calendar(&cal).unwrap().events.contains_key(eid));
}

#[tokio::test]
async fn all_day_and_default_zone() {
    let rig = Rig::connected().await;
    let v = rig
        .ok(
            "agent-a",
            "gcal_create_event",
            json!({"summary": "Holiday", "start": "2026-12-24", "end": "2026-12-26", "all_day": true}),
        )
        .await;
    assert_eq!(v["created"]["all_day"], true);
    assert_eq!(v["created"]["start"], "2026-12-24");
    let body = rig.h.mock.calendar_requests()[0].json();
    assert_eq!(body["start"], json!({"date": "2026-12-24"}));

    // Local time without time_zone: the calendar's default zone.
    rig.create("agent-a", "x").await;
    let body = rig.h.mock.calendar_requests().last().unwrap().json();
    assert_eq!(body["start"]["timeZone"], TIME_ZONE);
    assert_eq!(body["start"]["dateTime"], "2026-11-06T15:00:00+08:00");
}

#[tokio::test]
async fn list_events_defaults_and_fields() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    rig.ok(
        "agent-a",
        "gcal_create_event",
        json!({"summary": "Pay bill", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "reminders": reminder_30()}),
    )
    .await;
    rig.create("agent-a", "Other").await;
    rig.h.mock.clear_requests();

    let v = rig.ok("agent-a", "gcal_list_events", json!({})).await;
    assert_eq!(v["count"], 2);
    let first = &v["events"][0];
    assert_eq!(first["summary"], "Pay bill");
    assert_eq!(first["reminders"]["overrides"][0]["minutes"], 30);
    assert!(first["id"].is_string() && first["start"].is_string() && first["end"].is_string());
    assert!(first["html_link"].is_string());
    assert_eq!(first["time_zone"], "Asia/Taipei");

    let reqs = rig.h.mock.calendar_requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "GET");
    assert_eq!(r.path, format!("/g/calendar/v3/calendars/{cal}/events"));
    let q = r.query_map();
    assert_eq!(q["singleEvents"], "true");
    assert_eq!(q["orderBy"], "startTime");
    assert_eq!(q["maxResults"], "50");
    let min = chrono::DateTime::parse_from_rfc3339(&q["timeMin"]).unwrap();
    let max = chrono::DateTime::parse_from_rfc3339(&q["timeMax"]).unwrap();
    assert_eq!(max - min, chrono::Duration::days(7));
    let now = chrono::Utc::now();
    assert!((now - min.with_timezone(&chrono::Utc)).num_seconds().abs() < 60);
    assert!(!q.contains_key("q"));

    let v = rig
        .ok(
            "agent-a",
            "gcal_list_events",
            json!({"query": "pay", "time_min": "2026-11-02", "time_max": "2026-11-09", "max_results": 5}),
        )
        .await;
    assert_eq!(v["count"], 1);
    let q = rig.h.mock.calendar_requests().last().unwrap().query_map();
    assert_eq!(q["q"], "pay");
    assert_eq!(q["maxResults"], "5");
    assert_eq!(q["timeMin"], "2026-11-02T00:00:00+08:00");
}

#[tokio::test]
async fn update_patches_only_given_fields() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let eid = rig.create("agent-a", "Meeting").await;
    rig.h.mock.clear_requests();

    let v = rig
        .ok(
            "agent-a",
            "gcal_update_event",
            json!({"event_id": eid, "start": "2026-11-06T16:00", "end": "2026-11-06T17:00"}),
        )
        .await;
    assert_eq!(v["updated"]["start"], "2026-11-06T16:00:00+08:00");
    assert_eq!(v["updated"]["summary"], "Meeting");
    let r = rig.h.mock.calendar_requests()[0].clone();
    assert_eq!(r.method, "PATCH");
    assert_eq!(
        r.path,
        format!("/g/calendar/v3/calendars/{cal}/events/{eid}")
    );
    assert_eq!(r.query_map()["sendUpdates"], "none");
    let body = r.json();
    let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["end", "start"]);

    rig.h.mock.clear_requests();
    rig.ok(
        "agent-a",
        "gcal_update_event",
        json!({"event_id": eid, "reminders": [{"method": "email", "minutes": 60}]}),
    )
    .await;
    let body = rig.h.mock.calendar_requests()[0].json();
    assert_eq!(
        body,
        json!({"reminders": {"useDefault": false, "overrides": [{"method": "email", "minutes": 60}]}})
    );
}

#[tokio::test]
async fn delete_removes_event() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let keep = rig.create("agent-a", "Keep").await;
    let gone = rig.create("agent-a", "Gone").await;
    rig.h.mock.clear_requests();
    let v = rig
        .ok("agent-a", "gcal_delete_event", json!({"event_id": gone}))
        .await;
    assert_eq!(v["deleted"], gone);
    let r = rig.h.mock.calendar_requests()[0].clone();
    assert_eq!(r.method, "DELETE");
    assert_eq!(
        r.path,
        format!("/g/calendar/v3/calendars/{cal}/events/{gone}")
    );
    assert_eq!(r.query_map()["sendUpdates"], "none");
    let events = rig.h.mock.calendar(&cal).unwrap().events;
    assert!(events.contains_key(&keep) && !events.contains_key(&gone));
}

#[tokio::test]
async fn results_are_truncated_to_max_result_bytes() {
    let rig = Rig::connected().await;
    for i in 0..5 {
        rig.create("agent-a", &format!("event number {i} {}", "x".repeat(100)))
            .await;
    }
    let out = rig
        .call_with("agent-a", 300, "gcal_list_events", json!({}))
        .await;
    assert!(!out.is_error);
    assert!(out.content.len() <= 300, "{}", out.content.len());
    assert!(out.content.contains("[truncated"));
    let out = rig
        .call_with("agent-a", 40, "gcal_create_event", json!({"summary": "x"}))
        .await;
    assert!(out.is_error && out.content.len() <= 40);
}

#[tokio::test]
async fn event_id_is_a_single_path_segment() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    rig.h.mock.clear_requests();
    let msg = rig
        .err(
            "agent-a",
            "gcal_delete_event",
            json!({"event_id": "../../calendars/primary/events/x"}),
        )
        .await;
    assert!(msg.contains("event not found"), "{msg}");
    for r in rig.h.mock.calendar_requests() {
        assert!(
            r.path
                .starts_with(&format!("/g/calendar/v3/calendars/{cal}")),
            "{}",
            r.path
        );
        assert!(!r.path.contains("primary/"), "{}", r.path);
    }
}

// ---- isolation ---------------------------------------------------------------

#[tokio::test]
async fn two_agents_on_same_account_are_isolated() {
    let rig = Rig::new().await;
    rig.h.connect_ok("agent-a", "same-account-1").await;
    rig.h.connect_ok("agent-b", "same-account-2").await;
    let cal_a = rig.with_calendar("agent-a").await;
    let cal_b = rig.with_calendar("agent-b").await;
    assert_ne!(cal_a, cal_b);
    let eid = rig.create("agent-a", "A only").await;
    rig.h.mock.clear_requests();

    let v = rig.ok("agent-b", "gcal_list_events", json!({})).await;
    assert_eq!(v["count"], 0, "{v}");
    let msg = rig
        .err(
            "agent-b",
            "gcal_update_event",
            json!({"event_id": eid, "summary": "hijacked"}),
        )
        .await;
    assert!(msg.contains("event not found"), "{msg}");
    let msg = rig
        .err("agent-b", "gcal_delete_event", json!({"event_id": eid}))
        .await;
    assert!(msg.contains("event not found"), "{msg}");

    for r in rig.h.mock.calendar_requests() {
        assert!(
            r.path.contains(&format!("/calendars/{cal_b}")),
            "agent-b only touches its own calendar: {}",
            r.path
        );
    }
    let a = rig.h.mock.calendar(&cal_a).unwrap();
    assert_eq!(a.events[&eid]["summary"], "A only");
}

// ---- 4.3: errors -------------------------------------------------------------

#[tokio::test]
async fn connector_not_enabled() {
    let rig = Rig::new().await;
    let msg = rig.err("agent-x", "gcal_list_events", json!({})).await;
    assert!(msg.contains("not enabled"), "{msg}");
    assert!(rig.h.mock.requests().is_empty());
}

#[tokio::test]
async fn not_connected_needs_authorization() {
    let rig = Rig::new().await;
    for (tool, input) in [
        ("gcal_list_events", json!({})),
        (
            "gcal_create_event",
            json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00"}),
        ),
        ("gcal_delete_event", json!({"event_id": "e1"})),
    ] {
        let msg = rig.err("agent-c", tool, input).await;
        assert!(msg.contains("authorization"), "{msg}");
        assert!(msg.contains("Google services"), "{msg}");
    }
    assert!(rig.h.mock.requests().is_empty());
}

#[tokio::test]
async fn disconnected_agent_needs_authorization() {
    let rig = Rig::connected().await;
    rig.h
        .gcal
        .service()
        .disconnect(&spec("agent-a"))
        .await
        .unwrap();
    let msg = rig.err("agent-a", "gcal_list_events", json!({})).await;
    assert!(msg.contains("Google services"), "{msg}");
    assert!(rig.h.mock.calendar_requests().is_empty());
}

#[tokio::test]
async fn revoked_refresh_token_needs_reauthorization() {
    let mut rig = Rig::connected().await;
    rig.h.mock.revoke_grant(&refresh_for("code-a"));
    // Fresh process: no cached access token, so a refresh is needed.
    rig.h.restart();
    rig.tools = rig.h.gcal.tools();
    let msg = rig.err("agent-a", "gcal_list_events", json!({})).await;
    assert!(msg.contains("reauthorized"), "{msg}");
    assert!(msg.contains("Google services"), "{msg}");
    assert!(rig.h.mock.calendar_requests().is_empty());
}

#[tokio::test]
async fn revoked_while_cached_retries_once_then_reauthorize() {
    let rig = Rig::connected().await;
    // The cached access token stops working and the refresh token too.
    rig.h.mock.revoke_grant(&refresh_for("code-a"));
    let msg = rig.err("agent-a", "gcal_list_events", json!({})).await;
    assert!(msg.contains("Google services"), "{msg}");
    assert_eq!(rig.h.mock.calendar_requests().len(), 1);
    assert_eq!(rig.h.mock.token_requests("refresh_token").len(), 1);
}

#[tokio::test]
async fn unauthorized_access_token_is_refreshed_and_retried_once() {
    let rig = Rig::connected().await;
    // Google forgets every live access token (e.g. expired early).
    rig.h.mock.state().access.clear();
    let v = rig.ok("agent-a", "gcal_list_events", json!({})).await;
    assert_eq!(v["count"], 0);
    let reqs = rig.h.mock.calendar_requests();
    assert_eq!(reqs.len(), 2, "one 401, one retry");
    assert_ne!(reqs[0].auth, reqs[1].auth);
    assert_eq!(rig.h.mock.token_requests("refresh_token").len(), 1);
    // The fresh token is cached afterwards.
    rig.h.mock.clear_requests();
    rig.ok("agent-a", "gcal_list_events", json!({})).await;
    assert!(rig.h.mock.token_requests("refresh_token").is_empty());
}

#[tokio::test]
async fn missing_event_vs_deleted_calendar() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let msg = rig
        .err(
            "agent-a",
            "gcal_update_event",
            json!({"event_id": "nope", "summary": "x"}),
        )
        .await;
    assert!(msg.starts_with("event not found"), "{msg}");
    assert!(!msg.contains("Google services"), "{msg}");
    let msg = rig
        .err("agent-a", "gcal_delete_event", json!({"event_id": "nope"}))
        .await;
    assert!(msg.starts_with("event not found"), "{msg}");

    // The calendar is deleted in Google Calendar: naming it confirms with
    // calendars.get, forgets it and never asks to reconnect.
    rig.h.mock.delete_calendar(&cal);
    rig.h.mock.clear_requests();
    let msg = rig
        .err(
            "agent-a",
            "gcal_delete_event",
            json!({"event_id": "nope", "calendar_id": cal}),
        )
        .await;
    assert!(msg.contains("no longer exists"), "{msg}");
    assert!(msg.contains("removed"), "{msg}");
    assert!(!msg.contains("Google services"), "{msg}");
    let reqs = rig.h.mock.calendar_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].method, "GET");
    assert_eq!(reqs[1].path, format!("/g/calendar/v3/calendars/{cal}"));
    let store = rig.h.agent_store("agent-a").await;
    assert!(store.agent_calendars().await.unwrap().is_empty());
    rig.h.mock.clear_requests();
    let msg = rig
        .err("agent-a", "gcal_list_events", json!({"calendar_id": cal}))
        .await;
    assert!(msg.starts_with("calendar not found"), "{msg}");
    assert!(rig.h.mock.requests().is_empty());

    // The default calendar is deleted: creating without calendar_id says
    // so (no event), and the next creation makes a new default calendar.
    let cal_b = rig.calendar_id("agent-b").await;
    rig.h.mock.delete_calendar(&cal_b);
    let create = json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00"});
    let msg = rig
        .err("agent-b", "gcal_create_event", create.clone())
        .await;
    assert!(msg.contains("no longer exists"), "{msg}");
    assert!(msg.contains("default calendar"), "{msg}");
    assert!(!msg.contains("Google services"), "{msg}");
    assert!(
        rig.h
            .mock
            .state()
            .calendars
            .values()
            .all(|c| c.events.is_empty()),
        "no event was created"
    );
    assert!(rig.h.calendars_of("agent-b").await.is_empty());
    let v = rig.ok("agent-b", "gcal_create_event", create).await;
    let new_default = rig.calendar_id("agent-b").await;
    assert_ne!(new_default, cal_b);
    assert_eq!(v["created"]["calendar_id"], new_default);
    assert_eq!(v["created"]["calendar_name"], default_name("agent-b"));
}

#[tokio::test]
async fn inaccessible_calendar_is_removed_from_the_list() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-b").await;
    rig.h.mock.forbid_calendar(&cal);
    let v = rig.ok("agent-b", "gcal_list_events", json!({})).await;
    assert_eq!(v["count"], 0, "{v}");
    assert_eq!(v["removed_calendars"][0]["calendar_id"], cal, "{v}");
    assert!(!v.to_string().contains("Google services"), "{v}");
    let store = rig.h.agent_store("agent-b").await;
    assert!(store.agent_calendars().await.unwrap().is_empty());
}

#[tokio::test]
async fn google_errors_are_reported() {
    let rig = Rig::connected().await;
    rig.h.mock.state().calendar_api_fails = true;
    let msg = rig.err("agent-a", "gcal_list_events", json!({})).await;
    assert!(msg.contains("503"), "{msg}");
}

#[tokio::test]
async fn agent_without_calendars_lists_nothing() {
    let rig = Rig::new().await;
    // Credential stored, but no calendar recorded.
    rig.h
        .agent_store("agent-c")
        .await
        .save_calendar_credential(
            &master_key(),
            &agents_store::SecretString::new("1//REFRESH-x"),
        )
        .await
        .unwrap();
    let v = rig.ok("agent-c", "gcal_list_events", json!({})).await;
    assert_eq!(v["count"], 0, "{v}");
    assert!(v["note"].as_str().unwrap().contains("no calendars"), "{v}");
    let v = rig.ok("agent-c", "gcal_list_calendars", json!({})).await;
    assert_eq!(v["count"], 0, "{v}");
    // Nothing is sent to Google, and no calendar is created.
    assert!(rig.h.mock.requests().is_empty());
}

// ---- 4.4: credentials never reach the model or the sandbox --------------

#[tokio::test]
async fn tool_results_and_model_input_contain_no_google_credentials() {
    let mut rig = Rig::connected().await;
    let defs: Vec<Value> = rig.tools.iter().map(|t| t.definition()).collect();
    assert_eq!(
        defs.iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        TOOL_NAMES
    );
    let eid = rig.create("agent-a", "Echo").await;
    rig.h.mock.state().access.clear(); // force a 401 + refresh
    let mut calls: Vec<(&str, &str, Value)> = vec![
        ("agent-a", "gcal_list_events", json!({})),
        (
            "agent-a",
            "gcal_create_event",
            json!({"summary": "Bill", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "reminders": reminder_30()}),
        ),
        (
            "agent-a",
            "gcal_update_event",
            json!({"event_id": eid, "summary": "Echo 2"}),
        ),
        (
            "agent-a",
            "gcal_update_event",
            json!({"event_id": "missing", "summary": "x"}),
        ),
        ("agent-a", "gcal_delete_event", json!({"event_id": eid})),
        (
            "agent-a",
            "gcal_create_event",
            json!({"summary": "x", "start": "bad", "end": "bad"}),
        ),
        ("agent-c", "gcal_list_events", json!({})),
    ];
    let mut messages = vec![json!({"role": "user", "content": "use the calendar"})];
    let mut contents = vec![];
    let mut i = 0;
    for (agent, tool, input) in calls.drain(..) {
        let out = rig.call(agent, tool, input.clone()).await;
        push_turn(&mut messages, i, tool, input, &out);
        contents.push(out.content);
        i += 1;
    }
    // Revoked grant and deleted calendar error paths too.
    rig.h.mock.revoke_grant(&refresh_for("code-b"));
    rig.h.restart();
    rig.tools = rig.h.gcal.tools();
    let cal_a = rig.calendar_id("agent-a").await;
    rig.h.mock.delete_calendar(&cal_a);
    for (agent, tool, input) in [
        ("agent-b", "gcal_list_events", json!({})),
        ("agent-a", "gcal_delete_event", json!({"event_id": "e"})),
    ] {
        let out = rig.call(agent, tool, input.clone()).await;
        push_turn(&mut messages, i, tool, input, &out);
        contents.push(out.content);
        i += 1;
    }

    let secrets = rig.h.mock.all_secrets();
    assert!(secrets.iter().filter(|s| s.starts_with("ya29.")).count() >= 3);
    for c in &contents {
        for s in &secrets {
            assert!(!c.contains(s.as_str()), "secret in tool result: {c}");
        }
    }
    let req = MessagesRequest::new(agents_core::agent::DEFAULT_MODEL)
        .tools(defs)
        .messages(messages);
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let body = wire_body(kind, &req).expect("valid request").to_string();
        for s in &secrets {
            assert!(!body.contains(s.as_str()), "secret in model request");
        }
        assert!(body.contains("Echo"), "event data reaches the model");
    }
    assert!(rig.fake.started().is_empty(), "sandbox never started");
}

fn push_turn(messages: &mut Vec<Value>, i: usize, tool: &str, input: Value, out: &ToolOutput) {
    let id = format!("toolu_{i}");
    messages.push(json!({"role": "assistant", "content": [
        {"type": "tool_use", "id": id, "name": tool, "input": input}
    ]}));
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": id, "content": out.content, "is_error": out.is_error}
    ]}));
}

#[tokio::test]
async fn tools_never_start_the_sandbox() {
    let rig = Rig::connected().await;
    rig.fake
        .fail_next_start(SandboxError::Unavailable("must not be started".into()));
    for tool in TOOL_NAMES {
        let input = match tool {
            "gcal_list_events" | "gcal_list_calendars" => json!({}),
            "gcal_create_event" => {
                json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00"})
            }
            "gcal_delete_event" => json!({"event_id": "e"}),
            "gcal_create_calendar" => json!({"name": "Project"}),
            "gcal_rename_calendar" => {
                json!({"calendar_id": rig.calendar_id("agent-a").await, "name": "Renamed"})
            }
            _ => json!({"event_id": "e", "summary": "x"}),
        };
        rig.call("agent-a", tool, input).await;
    }
    for t in &rig.tools {
        assert!(!t.uses_sandbox());
    }
    assert!(rig.fake.started().is_empty());
}
