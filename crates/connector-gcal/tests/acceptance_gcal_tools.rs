//! Black-box acceptance tests for the `gcal_*` tools (spec requirements
//! "Calendar 工具", "工具只能操作專用日曆", "尚未授權與授權失效",
//! "Calendar 憑證不暴露給 Agent"; design D6). Only the public API
//! (`Gcal::tools()`, the `Tool` trait) and the shared Google mock are used.

mod common;

use std::sync::Arc;

use agents_connector_gcal::TOOL_NAMES;
use agents_core::RunId;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use chrono::{DateTime, Duration as CDuration, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Asia::Taipei;
use common::{Harness, Recorded, percent_decode};
use serde_json::{Value, json};

const BIG_CAP: usize = 1 << 20;

const LIST: &str = "gcal_list_events";
const CREATE: &str = "gcal_create_event";
const UPDATE: &str = "gcal_update_event";
const DELETE: &str = "gcal_delete_event";

struct Rig {
    h: Harness,
    fake: FakeToolSandbox,
    /// Every tool result content produced so far (for secret checks).
    outputs: std::sync::Mutex<Vec<String>>,
}

impl Rig {
    async fn new() -> Self {
        Self {
            h: Harness::start().await,
            fake: FakeToolSandbox::new(),
            outputs: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// A rig where `agent-a` completed the Calendar authorization and
    /// created its first (default) calendar.
    async fn connected() -> Self {
        let rig = Self::new().await;
        rig.h.connect_ok("agent-a", "code-a").await;
        rig.ok(
            "agent-a",
            "gcal_create_calendar",
            json!({ "name": common::default_name("agent-a") }),
        )
        .await;
        rig.h.mock.clear_requests();
        rig
    }

    fn tool(&self, name: &str) -> Arc<dyn Tool> {
        self.h
            .gcal
            .tools()
            .into_iter()
            .find(|t| t.name() == name)
            .unwrap_or_else(|| panic!("tool {name} missing"))
    }

    async fn call_cap(&self, agent_id: &str, cap: usize, tool: &str, input: Value) -> ToolOutput {
        let spec = common::spec(agent_id);
        let lazy = LazySandbox::new(
            Arc::new(self.fake.clone()),
            spec.clone(),
            RunId::new(),
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent: &spec,
            run_id: RunId::new(),
            conversation_id: None,
            sandbox: &lazy,
            max_result_bytes: cap,
        };
        let out = self
            .tool(tool)
            .call(&ctx, input)
            .await
            .unwrap_or_else(|e| panic!("{tool} returned a fatal error: {e}"));
        assert!(!lazy.started(), "{tool} must not start the sandbox");
        lazy.stop().await.unwrap();
        self.outputs.lock().unwrap().push(out.content.clone());
        out
    }

    async fn call(&self, agent_id: &str, tool: &str, input: Value) -> ToolOutput {
        self.call_cap(agent_id, BIG_CAP, tool, input).await
    }

    async fn ok(&self, agent_id: &str, tool: &str, input: Value) -> String {
        let out = self.call(agent_id, tool, input.clone()).await;
        assert!(
            !out.is_error,
            "{tool}({input}) unexpectedly failed: {}",
            out.content
        );
        out.content
    }

    /// The agent's default calendar; a connected agent without calendars
    /// first creates one through `gcal_create_calendar`.
    async fn calendar_id(&self, agent_id: &str) -> String {
        let store = self.h.agent_store(agent_id).await;
        if let Some(c) = store.default_calendar().await.unwrap() {
            return c.calendar_id;
        }
        self.ok(
            agent_id,
            "gcal_create_calendar",
            json!({ "name": common::default_name(agent_id) }),
        )
        .await;
        store
            .default_calendar()
            .await
            .unwrap()
            .expect("agent has a default calendar")
            .calendar_id
    }

    fn event(&self, cal: &str, eid: &str) -> Option<Value> {
        self.h
            .mock
            .calendar(cal)
            .and_then(|c| c.events.get(eid).cloned())
    }

    /// Create an event through the tool; returns the mock's new event id.
    async fn create(&self, agent_id: &str, input: Value) -> String {
        let before = self.h.mock.state().created_events;
        let content = self.ok(agent_id, CREATE, input).await;
        let after = self.h.mock.state().created_events;
        assert_eq!(after, before + 1, "exactly one event inserted: {content}");
        let eid = format!("evt{after}");
        assert!(content.contains(&eid), "result has the event id: {content}");
        eid
    }

    fn assert_no_secrets(&self) {
        let secrets = self.h.mock.all_secrets();
        assert!(secrets.len() > 1, "mock issued tokens");
        for out in self.outputs.lock().unwrap().iter() {
            for s in &secrets {
                assert!(
                    !out.contains(s.as_str()),
                    "tool result leaks a secret: {out}"
                );
            }
            assert!(!out.contains("ya29."), "access token in result: {out}");
            assert!(!out.contains("1//"), "refresh token in result: {out}");
            assert!(!out.contains("Bearer"), "auth header in result: {out}");
        }
    }

    fn assert_sandbox_untouched(&self) {
        assert!(self.fake.started().is_empty(), "a sandbox session started");
        assert!(self.fake.execs().is_empty(), "something ran in a sandbox");
    }
}

/// Decoded path segments after `calendar/v3/`.
fn segs(r: &Recorded) -> Vec<String> {
    let rest = r
        .path
        .split_once("/calendar/v3/")
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    rest.split('/').map(percent_decode).collect()
}

/// Every Calendar request targets exactly `cal` (`calendars/{cal}/...`).
fn assert_only_calendar(reqs: &[Recorded], cal: &str) {
    for r in reqs.iter().filter(|r| r.is_calendar()) {
        let s = segs(r);
        assert_eq!(s.first().map(String::as_str), Some("calendars"), "{r:?}");
        assert_eq!(
            s.get(1).map(String::as_str),
            Some(cal),
            "foreign calendar: {r:?}"
        );
        if s.len() > 2 {
            assert_eq!(s[2], "events", "{r:?}");
        }
        assert!(s.len() <= 4, "unexpected path depth: {r:?}");
    }
}

fn tomorrow_taipei() -> chrono::NaiveDate {
    (Utc::now().with_timezone(&Taipei) + CDuration::days(1)).date_naive()
}

/// Resolve a Google `{dateTime, timeZone}` object to a UTC instant.
fn instant(obj: &Value) -> DateTime<Utc> {
    let dt = obj["dateTime"].as_str().expect("dateTime");
    if let Ok(t) = DateTime::parse_from_rfc3339(dt) {
        return t.with_timezone(&Utc);
    }
    let zone: chrono_tz::Tz = obj["timeZone"]
        .as_str()
        .expect("timeZone needed for a local dateTime")
        .parse()
        .unwrap();
    let naive = NaiveDateTime::parse_from_str(dt, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(dt, "%Y-%m-%dT%H:%M"))
        .unwrap();
    zone.from_local_datetime(&naive)
        .single()
        .unwrap()
        .with_timezone(&Utc)
}

fn taipei(date: chrono::NaiveDate, h: u32, m: u32) -> DateTime<Utc> {
    Taipei
        .from_local_datetime(&date.and_hms_opt(h, m, 0).unwrap())
        .single()
        .unwrap()
        .with_timezone(&Utc)
}

fn writes(reqs: &[Recorded]) -> Vec<&Recorded> {
    reqs.iter()
        .filter(|r| r.is_calendar() && r.method != "GET")
        .collect()
}

fn mentions_connect(s: &str) -> bool {
    s.contains("Google services") && s.contains("Google Calendar") && !s.contains("/calendar")
}

// ---------------------------------------------------------------- tools list

#[tokio::test]
async fn tools_are_platform_tools_without_calendar_selection() {
    let rig = Rig::new().await;
    let tools = rig.h.gcal.tools();
    let mut names: Vec<String> = tools.iter().map(|t| t.name().to_owned()).collect();
    names.sort();
    let mut expected: Vec<String> = TOOL_NAMES.iter().map(|s| (*s).to_owned()).collect();
    expected.sort();
    assert_eq!(names, expected);
    for n in [LIST, CREATE, UPDATE, DELETE] {
        assert!(TOOL_NAMES.contains(&n), "{n} missing from TOOL_NAMES");
    }
    for t in &tools {
        assert!(!t.uses_sandbox(), "{} must run on the platform", t.name());
        let def = t.definition();
        assert_eq!(def["name"], t.name());
        assert_eq!(def, t.definition(), "definition must be stable");
        let props = def["input_schema"]["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{} has object schema", t.name()));
        for forbidden in [
            "calendarId",
            "attendees",
            "conferenceData",
            "conference_data",
        ] {
            assert!(
                !props.contains_key(forbidden),
                "{} exposes {forbidden}",
                t.name()
            );
        }
        // gcal-multi-calendar: event tools take an optional calendar_id
        // (whitelisted against the agent's records).
        if [LIST, CREATE, UPDATE, DELETE].contains(&t.name()) {
            assert!(props.contains_key("calendar_id"), "{}", t.name());
            let required = def["input_schema"]["required"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(!required.contains(&json!("calendar_id")), "{}", t.name());
        }
        let text = def.to_string();
        for s in rig.h.mock.all_secrets() {
            assert!(!text.contains(&s));
        }
    }
}

// --------------------------------------------------------------- create event

#[tokio::test]
async fn create_with_reminder_in_taipei() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let day = tomorrow_taipei();
    let eid = rig
        .create(
            "agent-a",
            json!({
                "summary": "繳電話費",
                "start": format!("{day}T15:00"),
                "end": format!("{day}T16:00"),
                "time_zone": "Asia/Taipei",
                "reminders": [{ "method": "popup", "minutes": 30 }],
            }),
        )
        .await;

    let reqs = rig.h.mock.calendar_requests();
    assert_only_calendar(&reqs, &cal);
    let w = writes(&reqs);
    assert_eq!(w.len(), 1, "{reqs:?}");
    let post = w[0];
    assert_eq!(post.method, "POST");
    assert_eq!(segs(post), vec!["calendars", cal.as_str(), "events"]);
    assert_eq!(
        post.query_map().get("sendUpdates").map(String::as_str),
        Some("none")
    );
    let body = post.json();
    assert_eq!(body["summary"], "繳電話費");
    assert_eq!(body["start"]["timeZone"], "Asia/Taipei", "{body}");
    assert_eq!(body["end"]["timeZone"], "Asia/Taipei", "{body}");
    assert_eq!(instant(&body["start"]), taipei(day, 15, 0), "{body}");
    assert_eq!(instant(&body["end"]), taipei(day, 16, 0), "{body}");
    // The notification fires at 14:30 local.
    assert_eq!(
        instant(&body["start"]) - CDuration::minutes(30),
        taipei(day, 14, 30)
    );
    assert_eq!(body["reminders"]["useDefault"], false, "{body}");
    assert_eq!(
        body["reminders"]["overrides"],
        json!([{ "method": "popup", "minutes": 30 }]),
        "{body}"
    );
    for k in ["attendees", "conferenceData"] {
        assert!(body.get(k).is_none(), "{k} must never be sent: {body}");
    }

    // It is on the agent's dedicated calendar and the result carries times.
    let stored = rig.event(&cal, &eid).expect("event stored");
    assert_eq!(stored["summary"], "繳電話費");
    let content = rig.outputs.lock().unwrap().last().cloned().unwrap();
    assert!(content.contains("15:00"), "{content}");
    assert!(content.contains("16:00"), "{content}");
    rig.assert_no_secrets();
    rig.assert_sandbox_untouched();
}

#[tokio::test]
async fn create_with_offset_time_description_location_recurrence() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let eid = rig
        .create(
            "agent-a",
            json!({
                "summary": "Standup",
                "start": "2030-01-07T09:00:00+08:00",
                "end": "2030-01-07T09:15:00+08:00",
                "description": "daily sync",
                "location": "Room 1",
                "recurrence": ["RRULE:FREQ=WEEKLY;BYDAY=MO,WE,FR", "EXDATE:20300109T010000Z"],
                "reminders": [
                    { "method": "email", "minutes": 0 },
                    { "method": "popup", "minutes": 40320 }
                ],
            }),
        )
        .await;
    let stored = rig.event(&cal, &eid).unwrap();
    assert_eq!(stored["description"], "daily sync");
    assert_eq!(stored["location"], "Room 1");
    assert_eq!(
        stored["recurrence"],
        json!([
            "RRULE:FREQ=WEEKLY;BYDAY=MO,WE,FR",
            "EXDATE:20300109T010000Z"
        ])
    );
    assert_eq!(
        instant(&stored["start"]),
        Utc.with_ymd_and_hms(2030, 1, 7, 1, 0, 0).unwrap()
    );
    // Recurring events need a time zone: either given or the calendar's.
    assert!(stored["start"]["timeZone"].is_string(), "{stored}");
    assert_eq!(stored["reminders"]["useDefault"], false);
    assert_eq!(
        stored["reminders"]["overrides"],
        json!([
            { "method": "email", "minutes": 0 },
            { "method": "popup", "minutes": 40320 }
        ])
    );
}

#[tokio::test]
async fn create_all_day_event() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let eid = rig
        .create(
            "agent-a",
            json!({
                "summary": "Holiday",
                "start": "2030-02-01",
                "end": "2030-02-02",
                "all_day": true,
            }),
        )
        .await;
    let stored = rig.event(&cal, &eid).unwrap();
    assert_eq!(stored["start"]["date"], "2030-02-01", "{stored}");
    assert_eq!(stored["end"]["date"], "2030-02-02", "{stored}");
    assert!(stored["start"].get("dateTime").is_none(), "{stored}");
}

#[tokio::test]
async fn create_without_time_zone_uses_calendar_zone() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let eid = rig
        .create(
            "agent-a",
            json!({ "summary": "Local", "start": "2030-03-01T10:00", "end": "2030-03-01T11:00" }),
        )
        .await;
    let stored = rig.event(&cal, &eid).unwrap();
    // The harness calendar is created in Asia/Taipei.
    assert_eq!(
        instant(&stored["start"]),
        Utc.with_ymd_and_hms(2030, 3, 1, 2, 0, 0).unwrap(),
        "{stored}"
    );
}

// ---------------------------------------------------------------- list events

#[tokio::test]
async fn list_this_week_returns_ids_titles_times_reminders() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let day = tomorrow_taipei();
    let e1 = rig
        .create(
            "agent-a",
            json!({
                "summary": "繳電話費",
                "start": format!("{day}T15:00"),
                "end": format!("{day}T16:00"),
                "time_zone": "Asia/Taipei",
                "reminders": [{ "method": "popup", "minutes": 30 }],
            }),
        )
        .await;
    let e2 = rig
        .create(
            "agent-a",
            json!({
                "summary": "Dentist",
                "start": format!("{day}T09:30"),
                "end": format!("{day}T10:00"),
                "time_zone": "Asia/Taipei",
                "reminders": [{ "method": "email", "minutes": 1440 }],
            }),
        )
        .await;
    rig.h.mock.clear_requests();

    let now = Utc::now();
    let week_start = (now - CDuration::days(1)).to_rfc3339();
    let week_end = (now + CDuration::days(6)).to_rfc3339();
    let content = rig
        .ok(
            "agent-a",
            LIST,
            json!({ "time_min": week_start, "time_max": week_end }),
        )
        .await;
    for needle in [
        e1.as_str(),
        e2.as_str(),
        "繳電話費",
        "Dentist",
        "15:00",
        "16:00",
        "09:30",
        "popup",
        "email",
        "1440",
    ] {
        assert!(content.contains(needle), "{needle} missing: {content}");
    }
    assert!(content.contains("30"), "{content}");

    let reqs = rig.h.mock.calendar_requests();
    assert_only_calendar(&reqs, &cal);
    let list = reqs
        .iter()
        .find(|r| r.method == "GET" && segs(r).len() == 3)
        .expect("events.list request");
    let q = list.query_map();
    assert_eq!(q.get("singleEvents").map(String::as_str), Some("true"));
    assert_eq!(q.get("orderBy").map(String::as_str), Some("startTime"));
    let tmin = DateTime::parse_from_rfc3339(&q["timeMin"]).unwrap();
    let tmax = DateTime::parse_from_rfc3339(&q["timeMax"]).unwrap();
    assert_eq!(
        tmin.timestamp(),
        DateTime::parse_from_rfc3339(&week_start)
            .unwrap()
            .timestamp()
    );
    assert_eq!(
        tmax.timestamp(),
        DateTime::parse_from_rfc3339(&week_end).unwrap().timestamp()
    );
    assert!(writes(&reqs).is_empty());
    rig.assert_no_secrets();
}

#[tokio::test]
async fn list_defaults_to_next_seven_days_and_caps_results() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let before = Utc::now();
    rig.ok("agent-a", LIST, json!({})).await;
    let after = Utc::now();
    let reqs = rig.h.mock.calendar_requests();
    assert_only_calendar(&reqs, &cal);
    let list = reqs
        .iter()
        .find(|r| r.method == "GET" && segs(r).len() == 3)
        .expect("events.list request");
    let q = list.query_map();
    let tmin = DateTime::parse_from_rfc3339(&q["timeMin"])
        .unwrap()
        .with_timezone(&Utc);
    let tmax = DateTime::parse_from_rfc3339(&q["timeMax"])
        .unwrap()
        .with_timezone(&Utc);
    assert!(tmin >= before - CDuration::seconds(2) && tmin <= after + CDuration::seconds(2));
    let span = tmax - tmin;
    assert!(
        (span - CDuration::days(7)).num_seconds().abs() <= 2,
        "default window is 7 days: {span}"
    );
    let max: u32 = q
        .get("maxResults")
        .map(|m| m.parse().unwrap())
        .unwrap_or(250);
    assert!(max <= 50, "maxResults {max}");

    // An excessive max_results is clamped or rejected, never sent above 50.
    rig.h.mock.clear_requests();
    let _ = rig
        .call("agent-a", LIST, json!({ "max_results": 5000 }))
        .await;
    for r in rig.h.mock.calendar_requests() {
        if let Some(m) = r.query_map().get("maxResults") {
            assert!(m.parse::<u32>().unwrap() <= 50, "{r:?}");
        }
    }
}

#[tokio::test]
async fn list_query_is_passed_as_keyword() {
    let rig = Rig::connected().await;
    rig.create(
        "agent-a",
        json!({ "summary": "Pay phone bill", "start": "2030-01-01T10:00", "end": "2030-01-01T11:00" }),
    )
    .await;
    rig.create(
        "agent-a",
        json!({ "summary": "Gym", "start": "2030-01-01T12:00", "end": "2030-01-01T13:00" }),
    )
    .await;
    rig.h.mock.clear_requests();
    let content = rig
        .ok(
            "agent-a",
            LIST,
            json!({ "time_min": "2029-12-31T00:00:00Z", "time_max": "2030-01-03T00:00:00Z", "query": "phone" }),
        )
        .await;
    assert!(content.contains("Pay phone bill"));
    assert!(!content.contains("Gym"));
    let reqs = rig.h.mock.calendar_requests();
    assert!(
        reqs.iter()
            .any(|r| r.query_map().get("q").map(String::as_str) == Some("phone"))
    );
}

// ------------------------------------------------------- update and delete

#[tokio::test]
async fn update_moves_time_sending_only_changed_fields_then_delete_other() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let day = tomorrow_taipei();
    let keep = rig
        .create(
            "agent-a",
            json!({
                "summary": "Meeting",
                "start": format!("{day}T15:00"),
                "end": format!("{day}T16:00"),
                "time_zone": "Asia/Taipei",
                "description": "original",
                "location": "HQ",
                "reminders": [{ "method": "popup", "minutes": 30 }],
            }),
        )
        .await;
    let gone = rig
        .create(
            "agent-a",
            json!({
                "summary": "Obsolete",
                "start": format!("{day}T08:00"),
                "end": format!("{day}T09:00"),
                "time_zone": "Asia/Taipei",
            }),
        )
        .await;
    rig.h.mock.clear_requests();

    let content = rig
        .ok(
            "agent-a",
            UPDATE,
            json!({
                "event_id": keep,
                "start": format!("{day}T16:00"),
                "end": format!("{day}T17:00"),
                "time_zone": "Asia/Taipei",
            }),
        )
        .await;
    assert!(content.contains("17:00"), "{content}");
    let reqs = rig.h.mock.calendar_requests();
    assert_only_calendar(&reqs, &cal);
    let w = writes(&reqs);
    assert_eq!(w.len(), 1, "{reqs:?}");
    assert_eq!(w[0].method, "PATCH", "update must PATCH, not PUT");
    assert_eq!(
        segs(w[0]),
        vec!["calendars", cal.as_str(), "events", keep.as_str()]
    );
    assert_eq!(
        w[0].query_map().get("sendUpdates").map(String::as_str),
        Some("none")
    );
    let body = w[0].json();
    let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    for k in &keys {
        assert!(
            ["start", "end"].contains(&k.as_str()),
            "PATCH sent unchanged field {k}: {body}"
        );
    }
    assert_eq!(instant(&body["start"]), taipei(day, 16, 0));
    assert_eq!(instant(&body["end"]), taipei(day, 17, 0));

    let stored = rig.event(&cal, &keep).unwrap();
    assert_eq!(instant(&stored["start"]), taipei(day, 16, 0));
    assert_eq!(stored["description"], "original");
    assert_eq!(stored["location"], "HQ");
    assert_eq!(stored["summary"], "Meeting");
    assert_eq!(stored["reminders"]["overrides"][0]["minutes"], 30);

    // Summary only → body has only summary.
    rig.h.mock.clear_requests();
    rig.ok(
        "agent-a",
        UPDATE,
        json!({ "event_id": keep, "summary": "Renamed" }),
    )
    .await;
    let reqs = rig.h.mock.calendar_requests();
    let w = writes(&reqs);
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].json(), json!({ "summary": "Renamed" }));

    // Delete the other event.
    rig.h.mock.clear_requests();
    rig.ok("agent-a", DELETE, json!({ "event_id": gone })).await;
    let reqs = rig.h.mock.calendar_requests();
    assert_only_calendar(&reqs, &cal);
    let w = writes(&reqs);
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].method, "DELETE");
    assert_eq!(
        segs(w[0]),
        vec!["calendars", cal.as_str(), "events", gone.as_str()]
    );
    assert_eq!(
        w[0].query_map().get("sendUpdates").map(String::as_str),
        Some("none")
    );
    assert!(rig.event(&cal, &gone).is_none());
    assert!(rig.event(&cal, &keep).is_some());
    rig.assert_no_secrets();
}

#[tokio::test]
async fn update_replaces_reminders_with_use_default_false() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let eid = rig
        .create(
            "agent-a",
            json!({ "summary": "X", "start": "2030-01-01T10:00", "end": "2030-01-01T11:00" }),
        )
        .await;
    rig.h.mock.clear_requests();
    rig.ok(
        "agent-a",
        UPDATE,
        json!({ "event_id": eid, "reminders": [{ "method": "email", "minutes": 60 }] }),
    )
    .await;
    let reqs = rig.h.mock.calendar_requests();
    let w = writes(&reqs);
    assert_eq!(w.len(), 1);
    let body = w[0].json();
    assert_eq!(
        body,
        json!({ "reminders": { "useDefault": false, "overrides": [{ "method": "email", "minutes": 60 }] } })
    );
    assert_eq!(
        rig.event(&cal, &eid).unwrap()["reminders"]["useDefault"],
        false
    );
}

// ------------------------------------------------ invalid input → no request

async fn assert_rejected(rig: &Rig, tool: &str, input: Value) {
    rig.h.mock.clear_requests();
    let created = rig.h.mock.state().created_events;
    let out = rig.call("agent-a", tool, input.clone()).await;
    assert!(out.is_error, "{tool}({input}) must fail: {}", out.content);
    assert!(!out.content.trim().is_empty(), "error must explain why");
    let reqs = rig.h.mock.requests();
    assert!(
        reqs.is_empty(),
        "{tool}({input}) must not contact Google: {reqs:?}"
    );
    assert_eq!(rig.h.mock.state().created_events, created);
}

fn base_create() -> Value {
    json!({
        "summary": "S",
        "start": "2030-01-01T10:00",
        "end": "2030-01-01T11:00",
        "time_zone": "Asia/Taipei",
    })
}

fn with(mut v: Value, key: &str, val: Value) -> Value {
    v[key] = val;
    v
}

#[tokio::test]
async fn create_rejects_invalid_arguments_without_any_request() {
    let rig = Rig::connected().await;
    let six: Vec<Value> = (0..6)
        .map(|i| json!({ "method": "popup", "minutes": i * 5 }))
        .collect();
    let cases = vec![
        // end before / equal to start
        with(base_create(), "end", json!("2030-01-01T09:00")),
        with(base_create(), "end", json!("2030-01-01T10:00")),
        // unparsable times
        with(base_create(), "start", json!("tomorrow 3pm")),
        with(base_create(), "start", json!("2030-13-01T10:00")),
        with(base_create(), "end", json!("2030-01-01T25:00")),
        // bad time zone
        with(base_create(), "time_zone", json!("Mars/Olympus_Mons")),
        with(base_create(), "time_zone", json!("")),
        // bad recurrence
        with(base_create(), "recurrence", json!(["FREQ=DAILY"])),
        with(
            base_create(),
            "recurrence",
            json!(["RRULE:FREQ=DAILY", "X-EVIL:1"]),
        ),
        with(
            base_create(),
            "recurrence",
            json!(["RRULE:FREQ=DAILY\nATTENDEE:mailto:x@example.com"]),
        ),
        // reminders
        with(base_create(), "reminders", json!(six)),
        with(
            base_create(),
            "reminders",
            json!([{ "method": "popup", "minutes": 40321 }]),
        ),
        with(
            base_create(),
            "reminders",
            json!([{ "method": "popup", "minutes": -1 }]),
        ),
        with(
            base_create(),
            "reminders",
            json!([{ "method": "sms", "minutes": 10 }]),
        ),
        with(
            base_create(),
            "reminders",
            json!([{ "method": "popup", "minutes": 10, "extra": 1 }]),
        ),
        // unknown / forbidden fields
        with(base_create(), "calendar_id", json!("primary")),
        with(base_create(), "calendarId", json!("primary")),
        with(
            base_create(),
            "attendees",
            json!([{ "email": "victim@example.com" }]),
        ),
        with(
            base_create(),
            "conferenceData",
            json!({ "createRequest": {} }),
        ),
        with(base_create(), "conference_data", json!({})),
        with(base_create(), "send_updates", json!("all")),
        // all_day with date-times / missing required
        with(base_create(), "all_day", json!(true)),
        json!({ "summary": "S", "start": "2030-01-01T10:00" }),
        json!({ "start": "2030-01-01T10:00", "end": "2030-01-01T11:00" }),
        json!("not an object"),
    ];
    for input in cases {
        assert_rejected(&rig, CREATE, input).await;
    }
    // all-day end before start
    assert_rejected(
        &rig,
        CREATE,
        json!({ "summary": "S", "start": "2030-01-05", "end": "2030-01-04", "all_day": true }),
    )
    .await;
    let cal = rig.calendar_id("agent-a").await;
    assert!(rig.h.mock.calendar(&cal).unwrap().events.is_empty());
}

#[tokio::test]
async fn update_list_delete_reject_invalid_arguments_without_any_request() {
    let rig = Rig::connected().await;
    let eid = rig
        .create(
            "agent-a",
            json!({ "summary": "Orig", "start": "2030-01-01T10:00", "end": "2030-01-01T11:00" }),
        )
        .await;
    let cal = rig.calendar_id("agent-a").await;
    let snapshot = rig.event(&cal, &eid).unwrap();

    let upd = |k: &str, v: Value| {
        let mut o = json!({ "event_id": eid });
        o[k] = v;
        o
    };
    let six: Vec<Value> = (0..6)
        .map(|_| json!({ "method": "popup", "minutes": 1 }))
        .collect();
    let cases = vec![
        json!({ "event_id": eid, "start": "2030-01-01T12:00", "end": "2030-01-01T11:00" }),
        upd("time_zone", json!("Not/AZone")),
        upd("start", json!("garbage")),
        upd("recurrence", json!(["EVERY DAY"])),
        upd("reminders", json!(six)),
        upd(
            "reminders",
            json!([{ "method": "popup", "minutes": 99999 }]),
        ),
        upd("calendar_id", json!("other@group.calendar.google.com")),
        upd("attendees", json!([{ "email": "x@example.com" }])),
        upd("conferenceData", json!({})),
        json!({ "summary": "no id" }),
    ];
    for input in cases {
        assert_rejected(&rig, UPDATE, input).await;
    }
    assert_eq!(rig.event(&cal, &eid).unwrap(), snapshot, "event unchanged");

    for input in [
        json!({ "event_id": eid, "calendar_id": "primary" }),
        json!({}),
        json!({ "event_id": eid, "send_updates": "all" }),
    ] {
        assert_rejected(&rig, DELETE, input).await;
    }
    assert!(rig.event(&cal, &eid).is_some());

    for input in [
        json!({ "calendar_id": "primary" }),
        json!({ "calendarId": "primary" }),
        json!({ "time_min": "not a time" }),
        json!({ "time_min": "2030-01-02T00:00:00Z", "time_max": "2030-01-01T00:00:00Z" }),
        json!({ "show_deleted": true }),
    ] {
        assert_rejected(&rig, LIST, input).await;
    }
}

// ------------------------------------------ only the dedicated calendar

#[tokio::test]
async fn event_id_path_injection_never_escapes_own_calendar() {
    let rig = Rig::new().await;
    rig.h.connect_ok("agent-a", "code-a").await;
    rig.h.connect_ok("agent-b", "code-b").await;
    let cal_a = rig.calendar_id("agent-a").await;
    let cal_b = rig.calendar_id("agent-b").await;
    assert_ne!(cal_a, cal_b);
    let eb = rig
        .create(
            "agent-b",
            json!({ "summary": "B secret", "start": "2030-01-01T10:00", "end": "2030-01-01T11:00" }),
        )
        .await;
    let snapshot = rig.event(&cal_b, &eb).unwrap();
    rig.h.mock.clear_requests();

    let evil = [
        format!("../../{cal_b}/events/{eb}"),
        format!("..%2F..%2F{cal_b}%2Fevents%2F{eb}"),
        format!("{eb}/../../../{cal_b}/events/{eb}"),
        format!("{eb}?calendarId={cal_b}"),
        format!("{eb}#x"),
        "..".to_owned(),
        ".".to_owned(),
        String::new(),
    ];
    for id in &evil {
        for (tool, input) in [
            (UPDATE, json!({ "event_id": id, "summary": "pwned" })),
            (DELETE, json!({ "event_id": id })),
        ] {
            let out = rig.call("agent-a", tool, input).await;
            assert!(
                out.is_error,
                "{tool} with {id:?} must fail: {}",
                out.content
            );
            assert!(!out.content.contains("B secret"));
        }
    }
    assert_only_calendar(&rig.h.mock.calendar_requests(), &cal_a);
    assert_eq!(rig.event(&cal_b, &eb).unwrap(), snapshot);
}

#[tokio::test]
async fn event_from_another_calendar_is_not_found_and_untouched() {
    let rig = Rig::new().await;
    rig.h.connect_ok("agent-a", "code-a").await;
    rig.h.connect_ok("agent-b", "code-b").await;
    let cal_a = rig.calendar_id("agent-a").await;
    let cal_b = rig.calendar_id("agent-b").await;
    // A "user" calendar the platform never created.
    rig.h.mock.state().calendars.insert(
        "primary-user@gmail.com".into(),
        common::MockCalendar {
            summary: "Personal".into(),
            time_zone: "Asia/Taipei".into(),
            events: [(
                "userevt".to_owned(),
                json!({ "id": "userevt", "summary": "Private" }),
            )]
            .into_iter()
            .collect(),
        },
    );
    let eb = rig
        .create(
            "agent-b",
            json!({ "summary": "B event", "start": "2030-01-01T10:00", "end": "2030-01-01T11:00" }),
        )
        .await;
    let snap_b = rig.event(&cal_b, &eb).unwrap();
    rig.h.mock.clear_requests();

    for id in [eb.as_str(), "userevt"] {
        let out = rig
            .call(
                "agent-a",
                UPDATE,
                json!({ "event_id": id, "summary": "hijack" }),
            )
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.to_lowercase().contains("not found"),
            "update must say not found: {}",
            out.content
        );
        assert!(
            !mentions_connect(&out.content),
            "calendar still exists: {}",
            out.content
        );
        let out = rig.call("agent-a", DELETE, json!({ "event_id": id })).await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.to_lowercase().contains("not found"),
            "delete must say not found: {}",
            out.content
        );
    }
    assert_only_calendar(&rig.h.mock.calendar_requests(), &cal_a);
    assert_eq!(rig.event(&cal_b, &eb).unwrap(), snap_b);
    assert_eq!(
        rig.event("primary-user@gmail.com", "userevt").unwrap()["summary"],
        "Private"
    );
    rig.assert_no_secrets();
}

#[tokio::test]
async fn two_agents_same_google_account_are_isolated() {
    let rig = Rig::new().await;
    // Same authorization code → same Google account / refresh token.
    rig.h.connect_ok("agent-a", "same-account").await;
    rig.h.connect_ok("agent-b", "same-account").await;
    let cal_a = rig.calendar_id("agent-a").await;
    let cal_b = rig.calendar_id("agent-b").await;
    assert_ne!(cal_a, cal_b, "each agent has its own dedicated calendar");

    let ea = rig
        .create(
            "agent-a",
            json!({ "summary": "Alpha only", "start": "2030-01-01T10:00", "end": "2030-01-01T11:00" }),
        )
        .await;
    let eb = rig
        .create(
            "agent-b",
            json!({ "summary": "Bravo only", "start": "2030-01-01T10:00", "end": "2030-01-01T11:00" }),
        )
        .await;
    assert!(rig.event(&cal_a, &ea).is_some());
    assert!(rig.event(&cal_b, &eb).is_some());
    assert!(rig.event(&cal_a, &eb).is_none());

    rig.h.mock.clear_requests();
    let range = json!({ "time_min": "2029-12-31T00:00:00Z", "time_max": "2030-01-03T00:00:00Z" });
    let la = rig.ok("agent-a", LIST, range.clone()).await;
    assert!(
        la.contains("Alpha only") && !la.contains("Bravo only"),
        "{la}"
    );
    let a_reqs = rig.h.mock.calendar_requests();
    assert_only_calendar(&a_reqs, &cal_a);

    rig.h.mock.clear_requests();
    let lb = rig.ok("agent-b", LIST, range).await;
    assert!(
        lb.contains("Bravo only") && !lb.contains("Alpha only"),
        "{lb}"
    );
    assert_only_calendar(&rig.h.mock.calendar_requests(), &cal_b);

    rig.h.mock.clear_requests();
    let out = rig
        .call("agent-a", UPDATE, json!({ "event_id": eb, "summary": "x" }))
        .await;
    assert!(out.is_error);
    let out = rig.call("agent-a", DELETE, json!({ "event_id": eb })).await;
    assert!(out.is_error);
    assert_only_calendar(&rig.h.mock.calendar_requests(), &cal_a);
    assert_eq!(rig.event(&cal_b, &eb).unwrap()["summary"], "Bravo only");
}

// ------------------------------------------ not authorized / invalid grant

#[tokio::test]
async fn not_authorized_points_to_calendar_connect() {
    let rig = Rig::new().await;
    for (tool, input) in [
        (LIST, json!({})),
        (CREATE, base_create()),
        (UPDATE, json!({ "event_id": "evt1", "summary": "x" })),
        (DELETE, json!({ "event_id": "evt1" })),
    ] {
        let out = rig.call("agent-c", tool, input).await;
        assert!(out.is_error, "{tool}: {}", out.content);
        assert!(mentions_connect(&out.content), "{tool}: {}", out.content);
    }
    assert!(rig.h.mock.calendar_requests().is_empty());
    rig.assert_sandbox_untouched();
}

#[tokio::test]
async fn disconnected_agent_points_to_calendar_connect() {
    let mut rig = Rig::connected().await;
    rig.h
        .agent_store("agent-a")
        .await
        .delete_calendar_credential()
        .await
        .unwrap();
    rig.h.restart();
    let out = rig.call("agent-a", LIST, json!({})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(mentions_connect(&out.content), "{}", out.content);
    assert!(rig.h.mock.calendar_requests().is_empty());
}

#[tokio::test]
async fn invalid_grant_asks_to_reauthorize() {
    let mut rig = Rig::connected().await;
    rig.h.mock.revoke_grant(&common::refresh_for("code-a"));
    // Fresh process: must refresh, which fails with invalid_grant.
    rig.h.restart();
    for (tool, input) in [
        (LIST, json!({})),
        (CREATE, base_create()),
        (DELETE, json!({ "event_id": "evt1" })),
    ] {
        let out = rig.call("agent-a", tool, input).await;
        assert!(out.is_error, "{tool}: {}", out.content);
        assert!(mentions_connect(&out.content), "{tool}: {}", out.content);
        let lower = out.content.to_lowercase();
        assert!(
            lower.contains("reauthori")
                || lower.contains("re-authori")
                || lower.contains("authoriz"),
            "{tool} must ask to (re)authorize: {}",
            out.content
        );
    }
    rig.assert_no_secrets();
}

#[tokio::test]
async fn invalid_grant_with_cached_token_asks_to_reauthorize() {
    let rig = Rig::connected().await;
    // Warm the cache, then revoke: the cached access token dies too.
    rig.ok("agent-a", LIST, json!({})).await;
    rig.h.mock.revoke_grant(&common::refresh_for("code-a"));
    let out = rig.call("agent-a", LIST, json!({})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(mentions_connect(&out.content), "{}", out.content);
    rig.assert_no_secrets();
}

#[tokio::test]
async fn unauthorized_then_success_is_retried_once() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    // Warm the token cache.
    rig.ok("agent-a", LIST, json!({})).await;
    // Google forgets the cached access token (e.g. revoked server side) but
    // the refresh token is still good.
    rig.h.mock.state().access.clear();
    rig.h.mock.clear_requests();
    let refreshes_before = rig.h.mock.token_requests("refresh_token").len();
    assert_eq!(refreshes_before, 0);

    let eid = rig.create("agent-a", base_create()).await;
    assert!(rig.event(&cal, &eid).is_some());
    let reqs = rig.h.mock.calendar_requests();
    let posts: Vec<_> = reqs.iter().filter(|r| r.method == "POST").collect();
    assert_eq!(posts.len(), 2, "one 401 + one retry: {reqs:?}");
    assert_ne!(posts[0].auth, posts[1].auth, "retry uses a fresh token");
    assert_eq!(rig.h.mock.token_requests("refresh_token").len(), 1);
    assert_eq!(rig.h.mock.state().created_events, 1);
}

#[tokio::test]
async fn persistent_unauthorized_is_retried_only_once() {
    let rig = Rig::connected().await;
    rig.ok("agent-a", LIST, json!({})).await;
    rig.h.mock.clear_requests();
    // The cached token is rejected and the refresh fails: the tool gives
    // up after a single retry attempt instead of looping.
    rig.h.mock.state().access.clear();
    rig.h.mock.revoke_grant(&common::refresh_for("code-a"));
    let out = rig.call("agent-a", LIST, json!({})).await;
    assert!(out.is_error);
    let api = rig.h.mock.calendar_requests();
    assert!(api.len() <= 2, "no retry loop: {api:?}");
    assert!(rig.h.mock.token_requests("refresh_token").len() <= 2);
}

#[tokio::test]
async fn deleted_calendar_says_it_no_longer_exists() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    let eid = rig.create("agent-a", base_create()).await;
    rig.h.mock.delete_calendar(&cal);
    let created_cals = rig.h.mock.state().created_calendars;
    // gcal-multi-calendar D6: naming the deleted calendar says it no longer
    // exists and was removed, without asking to reconnect.
    let out = rig
        .call(
            "agent-a",
            UPDATE,
            json!({ "event_id": eid, "summary": "x", "calendar_id": cal }),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(!mentions_connect(&out.content), "{}", out.content);
    let lower = out.content.to_lowercase();
    assert!(
        lower.contains("no longer exist") && lower.contains("removed"),
        "must say the calendar no longer exists: {}",
        out.content
    );
    assert!(!lower.contains("event not found"), "{}", out.content);
    assert!(rig.h.calendars_of("agent-a").await.is_empty());
    // Afterwards the id is unknown, without any request to Google.
    rig.h.mock.clear_requests();
    for (tool, input) in [
        (LIST, json!({ "calendar_id": cal })),
        (CREATE, with(base_create(), "calendar_id", json!(cal))),
        (DELETE, json!({ "event_id": eid, "calendar_id": cal })),
    ] {
        let out = rig.call("agent-a", tool, input).await;
        assert!(out.is_error, "{tool}: {}", out.content);
        assert!(
            out.content.starts_with("calendar not found"),
            "{tool}: {}",
            out.content
        );
    }
    assert!(rig.h.mock.calendar_requests().is_empty());
    // Listing without calendars creates nothing.
    let v: Value = serde_json::from_str(&rig.ok("agent-a", LIST, json!({})).await).unwrap();
    assert_eq!(v["count"], 0);
    assert_eq!(rig.h.mock.state().created_calendars, created_cals);
}

#[tokio::test]
async fn inaccessible_calendar_is_removed_without_reconnect() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    rig.h.mock.forbid_calendar(&cal);
    let out = rig
        .call("agent-a", LIST, json!({ "calendar_id": cal }))
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(!mentions_connect(&out.content), "{}", out.content);
    assert!(out.content.contains("no longer"), "{}", out.content);
    assert!(rig.h.calendars_of("agent-a").await.is_empty());
}

// ------------------------------------------ secrets / truncation / errors

#[tokio::test]
async fn results_never_contain_credentials() {
    let rig = Rig::connected().await;
    let eid = rig.create("agent-a", base_create()).await;
    rig.ok("agent-a", LIST, json!({})).await;
    rig.ok(
        "agent-a",
        UPDATE,
        json!({ "event_id": eid, "summary": "y" }),
    )
    .await;
    // Error paths too: 503, 401 retry, invalid grant.
    rig.h.mock.state().calendar_api_fails = true;
    let out = rig.call("agent-a", LIST, json!({})).await;
    assert!(out.is_error);
    rig.h.mock.state().calendar_api_fails = false;
    rig.h.mock.state().access.clear();
    rig.ok("agent-a", LIST, json!({})).await;
    rig.h.mock.revoke_grant(&common::refresh_for("code-a"));
    let _ = rig.call("agent-a", LIST, json!({})).await;
    let out = rig.call("agent-c", LIST, json!({})).await;
    assert!(out.is_error);
    rig.assert_no_secrets();
    rig.assert_sandbox_untouched();
}

#[tokio::test]
async fn results_are_truncated_to_max_result_bytes() {
    let rig = Rig::connected().await;
    let cal = rig.calendar_id("agent-a").await;
    {
        let mut s = rig.h.mock.state();
        let c = s.calendars.get_mut(&cal).unwrap();
        for i in 0..40 {
            let id = format!("bulk{i:02}");
            c.events.insert(
                id.clone(),
                json!({
                    "id": id,
                    "summary": format!("Event {i} {}", "x".repeat(200)),
                    "description": "d".repeat(500),
                    "start": { "dateTime": "2030-01-01T10:00:00+08:00", "timeZone": "Asia/Taipei" },
                    "end": { "dateTime": "2030-01-01T11:00:00+08:00", "timeZone": "Asia/Taipei" },
                }),
            );
        }
    }
    let full = rig.ok("agent-a", LIST, json!({})).await;
    assert!(full.len() > 2000, "fixture should be large: {}", full.len());
    for cap in [300usize, 1000, 1999] {
        let out = rig.call_cap("agent-a", cap, LIST, json!({})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.len() <= cap,
            "cap {cap} exceeded: {} bytes",
            out.content.len()
        );
        assert!(!out.content.is_empty());
    }
}
