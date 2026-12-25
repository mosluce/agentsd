//! Blind acceptance tests for gcal-multi-calendar (connector side), written
//! from `openspec/changes/gcal-multi-calendar/specs/google-calendar-connector/spec.md`
//! (plus design D6 for rate-limit 403s) and driven through the public API of
//! `agents-connector-gcal` against the local Google mock.

mod common;

use std::sync::{Arc, Mutex};

use agents_connector_gcal::TOOL_NAMES;
use agents_core::RunId;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use common::*;
use serde_json::{Value, json};

const NAME_LIMIT: usize = 200;
const CAL_LIMIT: usize = 20;
const PRIMARY: &str = "owner@example.com";

struct T {
    h: Harness,
    tools: Vec<Arc<dyn Tool>>,
    outputs: Mutex<Vec<String>>,
}

impl T {
    /// `agent-a` and `agent-b` connected (same Google account), no calendars.
    async fn new() -> Self {
        let h = Harness::start().await;
        h.connect_ok("agent-a", "code-a").await;
        h.connect_ok("agent-b", "code-b").await;
        h.mock.clear_requests();
        let tools = h.gcal.tools();
        Self {
            h,
            tools,
            outputs: Mutex::new(Vec::new()),
        }
    }

    async fn call_as(&self, spec: &agents_core::AgentSpec, tool: &str, input: Value) -> ToolOutput {
        let lazy = LazySandbox::new(
            Arc::new(FakeToolSandbox::new()),
            spec.clone(),
            RunId::new(),
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent: spec,
            run_id: RunId::new(),
            conversation_id: None,
            sandbox: &lazy,
            max_result_bytes: 1 << 20,
        };
        let t = self
            .tools
            .iter()
            .find(|t| t.name() == tool)
            .unwrap_or_else(|| panic!("no tool {tool}"));
        let out = t.call(&ctx, input).await.expect("tool call not fatal");
        assert!(!lazy.started(), "{tool} must not run in the sandbox");
        self.outputs.lock().unwrap().push(out.content.clone());
        out
    }

    async fn call(&self, id: &str, tool: &str, input: Value) -> ToolOutput {
        self.call_as(&spec(id), tool, input).await
    }

    async fn ok(&self, id: &str, tool: &str, input: Value) -> Value {
        let out = self.call(id, tool, input.clone()).await;
        assert!(!out.is_error, "{tool}({input}) failed: {}", out.content);
        serde_json::from_str(&out.content).expect("JSON result")
    }

    async fn err(&self, id: &str, tool: &str, input: Value) -> String {
        let out = self.call(id, tool, input.clone()).await;
        assert!(out.is_error, "{tool}({input}) should fail: {}", out.content);
        out.content
    }

    async fn create_calendar(&self, id: &str, name: &str) -> String {
        let v = self
            .ok(id, "gcal_create_calendar", json!({ "name": name }))
            .await;
        let ids = string_values(&v, "calendar_id");
        assert_eq!(ids.len(), 1, "one calendar_id in {v}");
        ids[0].clone()
    }

    /// `(calendar_id, name, is_default)` from `gcal_list_calendars`.
    async fn listed(&self, id: &str) -> Vec<(String, String, bool)> {
        let v = self.ok(id, "gcal_list_calendars", json!({})).await;
        let arr = v["calendars"].as_array().expect("calendars array");
        arr.iter()
            .map(|c| {
                (
                    c["calendar_id"].as_str().unwrap().to_owned(),
                    c["name"].as_str().unwrap().to_owned(),
                    c["is_default"].as_bool().unwrap(),
                )
            })
            .collect()
    }

    /// No tool result (except Google's own event `html_link`) contains a
    /// URL, slash command or any credential.
    fn assert_clean(&self) {
        let secrets = self.h.mock.all_secrets();
        for out in self.outputs.lock().unwrap().iter() {
            for s in &secrets {
                assert!(!out.contains(s.as_str()), "secret leaked in {out}");
            }
            let text = match serde_json::from_str::<Value>(out) {
                Ok(mut v) => {
                    strip_links(&mut v);
                    v.to_string()
                }
                Err(_) => out.clone(),
            };
            for bad in [
                "http://",
                "https://",
                "www.",
                "/calendar",
                "/gcal",
                "/google",
                "ya29.",
                "1//",
            ] {
                assert!(!text.contains(bad), "{bad:?} in tool result {out}");
            }
        }
    }
}

fn strip_links(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.remove("html_link");
            m.values_mut().for_each(strip_links);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_links),
        _ => {}
    }
}

/// Every string value stored under `key` anywhere in `v`.
fn string_values(v: &Value, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &Value, key: &str, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    if k == key
                        && let Some(s) = x.as_str()
                    {
                        out.push(s.to_owned());
                    }
                    walk(x, key, out);
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, key, out)),
            _ => {}
        }
    }
    walk(v, key, &mut out);
    out
}

fn day(offset: i64) -> chrono::NaiveDate {
    chrono::Utc::now().date_naive() + chrono::Duration::days(offset)
}

fn event_input(summary: &str) -> Value {
    let d = day(1);
    json!({
        "summary": summary,
        "start": format!("{d}T15:00"),
        "end": format!("{d}T16:00"),
        "time_zone": "Asia/Taipei",
        "reminders": [{"method": "popup", "minutes": 30}]
    })
}

fn with(mut v: Value, k: &str, x: Value) -> Value {
    v[k] = x;
    v
}

/// A Google event resource in the coming days.
fn mock_event(summary: &str, offset: i64) -> Value {
    let d = day(offset);
    json!({
        "summary": summary,
        "start": {"dateTime": format!("{d}T10:00:00+08:00"), "timeZone": "Asia/Taipei"},
        "end": {"dateTime": format!("{d}T11:00:00+08:00"), "timeZone": "Asia/Taipei"},
    })
}

fn named(id: &str, name: &str) -> agents_core::AgentSpec {
    let mut s = spec(id);
    s.name = name.to_owned();
    s
}

/// Give the registered agent `id` the display name `name` (stored and in
/// the spec handed to the tools).
async fn renamed(h: &Harness, id: &str, name: &str) -> agents_core::AgentSpec {
    let s = named(id, name);
    agents_store::testing::register_test_agents(&h.store, std::slice::from_ref(&s))
        .await
        .unwrap();
    s
}

fn says_not_found(msg: &str) -> bool {
    msg.to_lowercase().contains("not found")
}

fn asks_reconnect(msg: &str) -> bool {
    let l = msg.to_lowercase();
    l.contains("authoriz") || l.contains("reconnect") || l.contains("connect google calendar")
}

fn says_gone_removed(msg: &str) -> bool {
    let l = msg.to_lowercase();
    l.contains("removed")
        && (l.contains("no longer") || l.contains("not exist") || l.contains("gone"))
}

/// Events (summary set) on mock calendar `id`.
fn summaries_on(h: &Harness, id: &str) -> Vec<String> {
    h.mock
        .calendar(id)
        .map(|c| {
            c.events
                .values()
                .map(|e| e["summary"].as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------- 授權不建立日曆

#[tokio::test]
async fn first_authorization_creates_no_calendar() {
    let h = Harness::start().await;
    h.connect_ok("agent-a", "code-a").await;
    assert!(
        h.mock.calendar_inserts().is_empty(),
        "no calendars.insert on connect"
    );
    assert!(h.mock.calendars().is_empty(), "Google account unchanged");
    assert!(h.calendars_of("agent-a").await.is_empty());
    let status = h.gcal.service().status(&spec("agent-a")).await.unwrap();
    assert!(status.connected);
    assert!(status.calendars.is_empty());
}

#[tokio::test]
async fn reauthorization_keeps_existing_calendars() {
    let t = T::new().await;
    let c1 = t.create_calendar("agent-a", "行程").await;
    let c2 = t.create_calendar("agent-a", "專案 X").await;
    t.ok(
        "agent-a",
        "gcal_create_event",
        with(event_input("E1"), "calendar_id", json!(c2)),
    )
    .await;
    t.h.gcal
        .service()
        .disconnect(&spec("agent-a"))
        .await
        .unwrap();
    let inserts_before = t.h.mock.calendar_inserts().len();
    t.h.connect_ok("agent-a", "code-a").await;
    assert_eq!(
        t.h.mock.calendar_inserts().len(),
        inserts_before,
        "no new calendar"
    );
    let ids: Vec<_> = t.listed("agent-a").await.into_iter().map(|c| c.0).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&c1) && ids.contains(&c2));
    assert_eq!(summaries_on(&t.h, &c2), vec!["E1".to_owned()]);
    t.assert_clean();
}

// ---------------------------------------------------------- Agent 依需求建立日曆

#[tokio::test]
async fn agent_creates_a_calendar() {
    let t = T::new().await;
    let v = t
        .ok(
            "agent-a",
            "gcal_create_calendar",
            json!({ "name": "專案 X" }),
        )
        .await;
    let ids = string_values(&v, "calendar_id");
    assert_eq!(ids.len(), 1, "{v}");
    assert!(v.to_string().contains("專案 X"), "returns the name: {v}");
    let g = t.h.mock.calendar(&ids[0]).expect("created at Google");
    assert_eq!(g.summary, "專案 X");
    assert_eq!(g.time_zone, TIME_ZONE, "platform default time zone");
    assert_eq!(t.h.mock.calendar_inserts().len(), 1);
    let l = t.listed("agent-a").await;
    assert_eq!(l, vec![(ids[0].clone(), "專案 X".to_owned(), true)]);
    t.assert_clean();
}

#[tokio::test]
async fn calendar_limit_reached() {
    let t = T::new().await;
    for i in 0..CAL_LIMIT {
        t.h.record_calendar("agent-a", &format!("C{i}")).await;
    }
    t.h.mock.clear_requests();
    let before = t.h.mock.calendars().len();
    let e = t
        .err(
            "agent-a",
            "gcal_create_calendar",
            json!({ "name": "One more" }),
        )
        .await;
    assert!(e.to_lowercase().contains("limit"), "{e}");
    assert!(t.h.mock.calendar_inserts().is_empty());
    assert_eq!(t.h.mock.calendars().len(), before);
    assert_eq!(t.h.calendars_of("agent-a").await.len(), CAL_LIMIT);
    t.assert_clean();
}

#[tokio::test]
async fn duplicate_name_is_refused_with_existing_id() {
    let t = T::new().await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.h.mock.clear_requests();
    let e = t
        .err(
            "agent-a",
            "gcal_create_calendar",
            json!({ "name": "  專案 X \t" }),
        )
        .await;
    assert!(e.contains(&x), "error carries existing id: {e}");
    assert!(t.h.mock.calendar_inserts().is_empty());
    assert_eq!(t.h.calendars_of("agent-a").await.len(), 1);
    t.assert_clean();
}

// ------------------------------------------------------------------- 預設日曆

#[tokio::test]
async fn first_calendar_is_default_others_not() {
    let t = T::new().await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    let y = t.create_calendar("agent-a", "專案 Y").await;
    let l = t.listed("agent-a").await;
    assert!(l.contains(&(x, "專案 X".into(), true)), "{l:?}");
    assert!(l.contains(&(y, "專案 Y".into(), false)), "{l:?}");
}

#[tokio::test]
async fn removing_default_promotes_oldest_remaining() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    let y = t.create_calendar("agent-a", "專案 Y").await;
    t.h.gcal
        .service()
        .remove(&spec("agent-a"), &a)
        .await
        .unwrap();
    let l = t.listed("agent-a").await;
    assert_eq!(l.len(), 2);
    assert!(l.contains(&(x, "專案 X".into(), true)), "{l:?}");
    assert!(l.contains(&(y, "專案 Y".into(), false)), "{l:?}");
    // Removal never touches Google.
    assert!(t.h.mock.calendar(&a).is_some());
}

// --------------------------------------------------------- 自動建立預設日曆

#[tokio::test]
async fn first_event_auto_creates_default_calendar() {
    let t = T::new().await;
    let s = renamed(&t.h, "agent-b", "行銷助理").await;
    let out = t
        .call_as(&s, "gcal_create_event", event_input("繳電話費"))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let inserts = t.h.mock.calendar_inserts();
    assert_eq!(inserts.len(), 1);
    assert_eq!(inserts[0].json()["summary"], "oh my agent · 行銷助理");
    let cals = t.h.calendars_of("agent-b").await;
    assert_eq!(cals.len(), 1);
    assert!(cals[0].is_default);
    assert_eq!(cals[0].summary, "oh my agent · 行銷助理");
    assert_eq!(
        summaries_on(&t.h, &cals[0].calendar_id),
        vec!["繳電話費".to_owned()]
    );
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert!(
        string_values(&v, "calendar_id").contains(&cals[0].calendar_id),
        "{v}"
    );
    t.assert_clean();
}

#[tokio::test]
async fn auto_calendar_name_falls_back_to_slug() {
    let t = T::new().await;
    let s = renamed(&t.h, "agent-b", "   ").await;
    let out = t.call_as(&s, "gcal_create_event", event_input("E")).await;
    assert!(!out.is_error, "{}", out.content);
    let inserts = t.h.mock.calendar_inserts();
    assert_eq!(inserts.len(), 1);
    assert_eq!(inserts[0].json()["summary"], "oh my agent · agent-b");
}

#[tokio::test]
async fn auto_calendar_name_cuts_only_the_agent_part() {
    let t = T::new().await;
    let s = renamed(&t.h, "agent-b", &"長".repeat(NAME_LIMIT * 2)).await;
    let out = t.call_as(&s, "gcal_create_event", event_input("E")).await;
    assert!(!out.is_error, "{}", out.content);
    let inserts = t.h.mock.calendar_inserts();
    assert_eq!(inserts.len(), 1);
    let name = inserts[0].json()["summary"].as_str().unwrap().to_owned();
    assert!(name.starts_with("oh my agent · "), "{name}");
    assert_eq!(name.chars().count(), NAME_LIMIT, "{name}");
    assert!(
        name.trim_start_matches("oh my agent · ")
            .chars()
            .all(|c| c == '長')
    );
}

#[tokio::test]
async fn concurrent_first_events_create_one_calendar() {
    let t = T::new().await;
    let (a, b) = tokio::join!(
        t.call("agent-a", "gcal_create_event", event_input("A")),
        t.call("agent-a", "gcal_create_event", event_input("B")),
    );
    assert!(!a.is_error, "{}", a.content);
    assert!(!b.is_error, "{}", b.content);
    assert_eq!(
        t.h.mock.calendar_inserts().len(),
        1,
        "exactly one calendars.insert"
    );
    let cals = t.h.calendars_of("agent-a").await;
    assert_eq!(cals.len(), 1);
    let mut on = summaries_on(&t.h, &cals[0].calendar_id);
    on.sort();
    assert_eq!(on, vec!["A".to_owned(), "B".to_owned()]);
}

#[tokio::test]
async fn listing_events_without_calendars_creates_none() {
    let t = T::new().await;
    let v = t.ok("agent-a", "gcal_list_events", json!({})).await;
    assert!(string_values(&v, "summary").is_empty(), "no events: {v}");
    assert!(t.h.mock.calendar_inserts().is_empty());
    assert!(t.h.calendars_of("agent-a").await.is_empty());
    t.assert_clean();
}

// -------------------------------------------------------------- 列出與改名日曆

#[tokio::test]
async fn list_calendars_never_calls_google() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.h.mock.clear_requests();
    let l = t.listed("agent-a").await;
    assert!(t.h.mock.requests().is_empty(), "{:?}", t.h.mock.requests());
    assert_eq!(l.len(), 2);
    assert!(l.contains(&(a, "行程".into(), true)));
    assert!(l.contains(&(x, "專案 X".into(), false)));
}

#[tokio::test]
async fn agent_renames_a_calendar() {
    let t = T::new().await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.ok(
        "agent-a",
        "gcal_rename_calendar",
        json!({ "calendar_id": x, "name": "專案 X（結案）" }),
    )
    .await;
    assert_eq!(t.h.mock.calendar(&x).unwrap().summary, "專案 X（結案）");
    let l = t.listed("agent-a").await;
    assert_eq!(l, vec![(x, "專案 X（結案）".into(), true)]);
    t.assert_clean();
}

#[tokio::test]
async fn rename_follows_name_rules() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.h.mock.clear_requests();
    for bad in [
        "   ".to_owned(),
        " 行程 ".to_owned(),
        "a".repeat(NAME_LIMIT + 1),
        "bad\u{0007}name".to_owned(),
    ] {
        t.err(
            "agent-a",
            "gcal_rename_calendar",
            json!({ "calendar_id": x, "name": bad }),
        )
        .await;
    }
    assert!(t.h.mock.requests().is_empty(), "{:?}", t.h.mock.requests());
    assert_eq!(t.h.mock.calendar(&x).unwrap().summary, "專案 X");
    assert_eq!(t.h.mock.calendar(&a).unwrap().summary, "行程");
    // Trimmed on rename.
    t.ok(
        "agent-a",
        "gcal_rename_calendar",
        json!({ "calendar_id": x, "name": "  新名  " }),
    )
    .await;
    assert_eq!(t.h.mock.calendar(&x).unwrap().summary, "新名");
    t.assert_clean();
}

#[tokio::test]
async fn no_tool_deletes_or_removes_calendars() {
    let t = T::new().await;
    let names: Vec<String> = t.tools.iter().map(|t| t.name().to_owned()).collect();
    assert_eq!(names.len(), TOOL_NAMES.len());
    for n in &names {
        assert!(n.starts_with("gcal_"));
        let calendarish = n.contains("calendar");
        let destructive = n.contains("delete") || n.contains("remove");
        assert!(!(calendarish && destructive), "calendar-removing tool {n}");
    }
    for want in [
        "gcal_list_calendars",
        "gcal_create_calendar",
        "gcal_rename_calendar",
        "gcal_list_events",
        "gcal_create_event",
        "gcal_update_event",
        "gcal_delete_event",
    ] {
        assert!(names.iter().any(|n| n == want), "missing {want}");
    }
    // Calendar removal through the event-delete tool is not possible either.
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.h.mock.clear_requests();
    let _ = t
        .call(
            "agent-a",
            "gcal_delete_event",
            json!({ "event_id": x, "calendar_id": x }),
        )
        .await;
    assert!(t.h.mock.calendar(&x).is_some());
    assert_eq!(t.h.calendars_of("agent-a").await.len(), 1);
    assert!(
        t.h.mock
            .calendar_requests()
            .iter()
            .all(|r| !(r.method == "DELETE" && !r.path.contains("/events"))),
        "{:?}",
        t.h.mock.requests()
    );
}

// ------------------------------------------------ 工具只能操作 Agent 記錄的日曆

#[tokio::test]
async fn unrecorded_calendar_ids_never_reach_google() {
    let t = T::new().await;
    let _a = t.create_calendar("agent-a", "行程").await;
    let b = t.create_calendar("agent-b", "行程").await;
    let b_ev = t.h.mock.add_event(&b, mock_event("B's", 1));
    let unknown = t.h.mock.add_calendar("Someone else's");
    let u_ev = t.h.mock.add_event(&unknown, mock_event("other", 1));
    t.h.mock.clear_requests();

    for foreign in [PRIMARY.to_owned(), b.clone(), unknown.clone()] {
        let calls = [
            ("gcal_list_events", json!({ "calendar_id": foreign })),
            (
                "gcal_create_event",
                with(event_input("X"), "calendar_id", json!(foreign)),
            ),
            (
                "gcal_update_event",
                json!({ "calendar_id": foreign, "event_id": b_ev, "summary": "hacked" }),
            ),
            (
                "gcal_delete_event",
                json!({ "calendar_id": foreign, "event_id": u_ev }),
            ),
            (
                "gcal_rename_calendar",
                json!({ "calendar_id": foreign, "name": "hacked" }),
            ),
        ];
        for (tool, input) in calls {
            let e = t.err("agent-a", tool, input).await;
            assert!(says_not_found(&e), "{tool} on {foreign}: {e}");
            assert!(!asks_reconnect(&e), "{tool}: {e}");
        }
    }
    assert!(
        t.h.mock.requests().is_empty(),
        "requests reached Google: {:?}",
        t.h.mock.requests()
    );
    assert_eq!(summaries_on(&t.h, &b), vec!["B's".to_owned()]);
    assert_eq!(t.h.mock.calendar(&b).unwrap().summary, "行程");
    assert_eq!(summaries_on(&t.h, &unknown), vec!["other".to_owned()]);
    assert_eq!(t.h.calendars_of("agent-b").await.len(), 1);
    t.assert_clean();
}

#[tokio::test]
async fn foreign_event_ids_are_not_found() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let b = t.create_calendar("agent-b", "行程").await;
    let b_ev = t.h.mock.add_event(&b, mock_event("B's", 1));
    let unknown = t.h.mock.add_calendar("Someone else's");
    let u_ev = t.h.mock.add_event(&unknown, mock_event("other", 1));
    t.h.mock.clear_requests();
    for ev in [&b_ev, &u_ev] {
        let e = t
            .err(
                "agent-a",
                "gcal_update_event",
                json!({ "event_id": ev, "summary": "hacked" }),
            )
            .await;
        assert!(says_not_found(&e), "{e}");
        let e = t
            .err("agent-a", "gcal_delete_event", json!({ "event_id": ev }))
            .await;
        assert!(says_not_found(&e), "{e}");
    }
    // Only agent-a's own calendar was asked.
    for r in t.h.mock.calendar_requests() {
        assert!(
            t.h.mock.requests_on(&a).iter().any(|x| x.path == r.path),
            "request outside agent-a's calendars: {r:?}"
        );
    }
    assert!(t.h.mock.requests_on(&b).is_empty());
    assert!(t.h.mock.requests_on(&unknown).is_empty());
    assert_eq!(summaries_on(&t.h, &b), vec!["B's".to_owned()]);
    assert_eq!(summaries_on(&t.h, &unknown), vec!["other".to_owned()]);
    t.assert_clean();
}

#[tokio::test]
async fn events_are_created_without_attendees_or_conference() {
    let t = T::new().await;
    t.ok("agent-a", "gcal_create_event", event_input("E")).await;
    for r in t.h.mock.calendar_requests() {
        if r.method == "POST" && r.path.ends_with("/events") {
            let b = r.json();
            assert!(b.get("attendees").is_none(), "{b}");
            assert!(b.get("conferenceData").is_none(), "{b}");
            assert!(
                r.query_map()
                    .get("conferenceDataVersion")
                    .is_none_or(|v| v == "0")
            );
        }
    }
}

// ----------------------------------------------------------- 日曆在 Google 端失效

#[tokio::test]
async fn creating_on_deleted_calendar_removes_it() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.h.mock.delete_calendar(&x);
    let e = t
        .err(
            "agent-a",
            "gcal_create_event",
            with(event_input("期中報告"), "calendar_id", json!(x)),
        )
        .await;
    assert!(e.contains("專案 X"), "{e}");
    assert!(says_gone_removed(&e), "{e}");
    assert!(!asks_reconnect(&e), "must not ask to reconnect: {e}");
    assert!(
        t.h.mock
            .calendars()
            .iter()
            .all(|(id, _)| summaries_on(&t.h, id).is_empty()),
        "no event created anywhere"
    );
    let l = t.listed("agent-a").await;
    assert_eq!(l, vec![(a, "行程".into(), true)]);
    t.assert_clean();
}

#[tokio::test]
async fn deleted_default_is_removed_then_recreated() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    t.h.mock.delete_calendar(&a);
    let e = t
        .err("agent-a", "gcal_create_event", event_input("E1"))
        .await;
    assert!(says_gone_removed(&e), "{e}");
    assert!(!asks_reconnect(&e), "{e}");
    assert!(t.h.calendars_of("agent-a").await.is_empty());
    let inserts = t.h.mock.calendar_inserts().len();
    t.ok("agent-a", "gcal_create_event", event_input("E2"))
        .await;
    assert_eq!(t.h.mock.calendar_inserts().len(), inserts + 1);
    let cals = t.h.calendars_of("agent-a").await;
    assert_eq!(cals.len(), 1);
    assert!(cals[0].is_default);
    assert_ne!(cals[0].calendar_id, a);
    assert_eq!(
        summaries_on(&t.h, &cals[0].calendar_id),
        vec!["E2".to_owned()]
    );
    t.assert_clean();
}

#[tokio::test]
async fn listing_with_one_deleted_calendar() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    let y = t.create_calendar("agent-a", "專案 Y").await;
    t.h.mock.add_event(&a, mock_event("EA", 1));
    t.h.mock.add_event(&x, mock_event("EX", 2));
    t.h.mock.add_event(&y, mock_event("EY", 3));
    t.h.mock.delete_calendar(&y);
    let v = t.ok("agent-a", "gcal_list_events", json!({})).await;
    let s = string_values(&v, "summary");
    assert!(
        s.contains(&"EA".to_owned()) && s.contains(&"EX".to_owned()),
        "{v}"
    );
    assert!(!s.contains(&"EY".to_owned()));
    let text = v.to_string();
    assert!(
        text.contains("專案 Y") && text.contains(&y),
        "explains removal: {v}"
    );
    assert!(text.to_lowercase().contains("removed"), "{v}");
    let l = t.listed("agent-a").await;
    assert_eq!(l.len(), 2);
    assert!(l.iter().all(|c| c.0 != y));
    t.assert_clean();
}

#[tokio::test]
async fn inaccessible_calendar_is_removed() {
    let t = T::new().await;
    let _a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.h.mock.forbid_calendar(&x);
    let e = t
        .err("agent-a", "gcal_list_events", json!({ "calendar_id": x }))
        .await;
    assert!(says_gone_removed(&e), "{e}");
    assert!(!asks_reconnect(&e), "{e}");
    assert!(
        t.h.calendars_of("agent-a")
            .await
            .iter()
            .all(|c| c.calendar_id != x)
    );
}

#[tokio::test]
async fn rate_limited_403_does_not_remove_calendar() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.h.mock.rate_limit_calendar(&x);
    let tries = [
        (
            "gcal_create_event",
            with(event_input("E"), "calendar_id", json!(x)),
        ),
        ("gcal_list_events", json!({ "calendar_id": x })),
        (
            "gcal_rename_calendar",
            json!({ "calendar_id": x, "name": "新" }),
        ),
        (
            "gcal_update_event",
            json!({ "calendar_id": x, "event_id": "evt999", "summary": "s" }),
        ),
        (
            "gcal_delete_event",
            json!({ "calendar_id": x, "event_id": "evt999" }),
        ),
    ];
    for (tool, input) in tries {
        let e = t.err("agent-a", tool, input).await;
        assert!(!says_gone_removed(&e), "{tool}: {e}");
        assert!(!asks_reconnect(&e), "{tool}: {e}");
    }
    // Default (no calendar_id) listing too.
    let out = t.call("agent-a", "gcal_list_events", json!({})).await;
    assert!(
        !out.content.contains("removed_calendars") || !out.content.contains(&x),
        "{}",
        out.content
    );
    let l = t.listed("agent-a").await;
    assert_eq!(l.len(), 2, "{l:?}");
    assert!(l.contains(&(a, "行程".into(), true)));
    assert!(l.contains(&(x, "專案 X".into(), false)));
    t.assert_clean();
}

// -------------------------------------------------------------- 日曆名稱規則

#[tokio::test]
async fn create_trims_names() {
    let t = T::new().await;
    let x = t.create_calendar("agent-a", "  專案 X  ").await;
    assert_eq!(t.h.mock.calendar(&x).unwrap().summary, "專案 X");
    assert_eq!(t.listed("agent-a").await[0].1, "專案 X");
}

#[tokio::test]
async fn create_rejects_bad_names_without_touching_google() {
    let t = T::new().await;
    for bad in [
        "".to_owned(),
        " \t ".to_owned(),
        "x".repeat(NAME_LIMIT + 1),
        "a\u{0000}b".to_owned(),
        "line\nbreak".to_owned(),
    ] {
        let e = t
            .err("agent-a", "gcal_create_calendar", json!({ "name": bad }))
            .await;
        if bad.chars().count() > NAME_LIMIT {
            let l = e.to_lowercase();
            assert!(
                l.contains("long") || l.contains(&NAME_LIMIT.to_string()),
                "{e}"
            );
        }
    }
    assert!(t.h.mock.requests().is_empty(), "{:?}", t.h.mock.requests());
    assert!(t.h.calendars_of("agent-a").await.is_empty());
    // Exactly the limit is fine (also with padding).
    let ok = format!("  {}  ", "y".repeat(NAME_LIMIT));
    let id = t.create_calendar("agent-a", &ok).await;
    assert_eq!(
        t.h.mock.calendar(&id).unwrap().summary.chars().count(),
        NAME_LIMIT
    );
    t.assert_clean();
}

#[tokio::test]
async fn different_agents_may_share_a_name() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let b = t.create_calendar("agent-b", "行程").await;
    assert_ne!(a, b);
    assert_eq!(t.listed("agent-a").await, vec![(a, "行程".into(), true)]);
    assert_eq!(t.listed("agent-b").await, vec![(b, "行程".into(), true)]);
}

// ------------------------------------------------------- MODIFIED Calendar 工具

#[tokio::test]
async fn create_with_reminder_on_default() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let _x = t.create_calendar("agent-a", "專案 X").await;
    let v = t
        .ok("agent-a", "gcal_create_event", event_input("繳電話費"))
        .await;
    let on = t.h.mock.calendar(&a).unwrap();
    let ev = on
        .events
        .values()
        .next()
        .expect("event on default calendar");
    assert_eq!(ev["summary"], "繳電話費");
    assert_eq!(ev["reminders"]["useDefault"], false);
    assert_eq!(ev["reminders"]["overrides"][0]["method"], "popup");
    assert_eq!(ev["reminders"]["overrides"][0]["minutes"], 30);
    let text = v.to_string();
    assert!(
        string_values(&v, "id").iter().any(|i| ev["id"] == *i),
        "event id in {v}"
    );
    assert!(string_values(&v, "calendar_id").contains(&a), "{v}");
    assert!(text.contains("15:00"), "time in {v}");
}

#[tokio::test]
async fn create_on_named_calendar() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.ok(
        "agent-a",
        "gcal_create_event",
        with(event_input("期中報告"), "calendar_id", json!(x)),
    )
    .await;
    assert_eq!(summaries_on(&t.h, &x), vec!["期中報告".to_owned()]);
    assert!(summaries_on(&t.h, &a).is_empty());
}

#[tokio::test]
async fn list_across_and_on_one_calendar() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.ok("agent-a", "gcal_create_event", event_input("EA"))
        .await;
    t.ok(
        "agent-a",
        "gcal_create_event",
        with(event_input("EX"), "calendar_id", json!(x)),
    )
    .await;
    let v = t.ok("agent-a", "gcal_list_events", json!({})).await;
    let events = v["events"].as_array().expect("events array");
    assert_eq!(events.len(), 2, "{v}");
    for e in events {
        let (cid, cname) = match e["summary"].as_str().unwrap() {
            "EA" => (&a, "行程"),
            "EX" => (&x, "專案 X"),
            o => panic!("unexpected {o}"),
        };
        assert_eq!(e["calendar_id"], json!(cid), "{e}");
        assert_eq!(e["calendar_name"], cname, "{e}");
        assert!(e.get("id").is_some() && e.get("start").is_some() && e.get("end").is_some());
        assert!(e.get("reminders").is_some(), "{e}");
    }
    let v = t
        .ok("agent-a", "gcal_list_events", json!({ "calendar_id": x }))
        .await;
    let s = string_values(&v, "summary");
    assert_eq!(s, vec!["EX".to_owned()], "{v}");
    t.assert_clean();
}

#[tokio::test]
async fn update_and_delete_find_event_without_calendar_id() {
    let t = T::new().await;
    let _a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    let e1 = t.h.mock.add_event(&x, mock_event("move me", 1));
    let e2 = t.h.mock.add_event(&x, mock_event("delete me", 2));
    let d = day(1);
    t.ok(
        "agent-a",
        "gcal_update_event",
        json!({
            "event_id": e1,
            "start": format!("{d}T11:00:00+08:00"),
            "end": format!("{d}T12:00:00+08:00")
        }),
    )
    .await;
    let ev = t.h.mock.calendar(&x).unwrap().events[&e1].clone();
    assert!(
        ev["start"]["dateTime"].as_str().unwrap().contains("11:00"),
        "{ev}"
    );
    t.ok("agent-a", "gcal_delete_event", json!({ "event_id": e2 }))
        .await;
    assert!(!t.h.mock.calendar(&x).unwrap().events.contains_key(&e2));
    assert_eq!(
        t.h.calendars_of("agent-a").await.len(),
        2,
        "nothing removed"
    );
    t.assert_clean();
}

#[tokio::test]
async fn invalid_times_create_nothing() {
    let t = T::new().await;
    let d = day(1);
    let bad = [
        json!({"summary": "S", "start": format!("{d}T16:00"), "end": format!("{d}T15:00"), "time_zone": "Asia/Taipei"}),
        json!({"summary": "S", "start": "tomorrow at 3", "end": "later"}),
        json!({"summary": "S", "start": format!("{d}T15:00"), "end": format!("{d}T16:00"), "time_zone": "Mars/Olympus"}),
        json!({"summary": "S", "start": format!("{d}T15:00"), "end": format!("{d}T16:00"), "time_zone": "Asia/Taipei", "recurrence": ["FREQ=DAILY"]}),
    ];
    for input in bad {
        t.err("agent-a", "gcal_create_event", input).await;
    }
    assert!(t.h.mock.requests().is_empty(), "{:?}", t.h.mock.requests());
    assert!(
        t.h.calendars_of("agent-a").await.is_empty(),
        "no auto calendar"
    );
    // Same for update on an existing event.
    let a = t.create_calendar("agent-a", "行程").await;
    let ev = t.h.mock.add_event(&a, mock_event("keep", 1));
    t.h.mock.clear_requests();
    t.err(
        "agent-a",
        "gcal_update_event",
        json!({"event_id": ev, "start": format!("{d}T16:00"), "end": format!("{d}T15:00"), "time_zone": "Asia/Taipei"}),
    )
    .await;
    assert!(t.h.mock.requests().is_empty());
    t.assert_clean();
}

// ----------------------------------------------------- 尚未授權與授權失效

#[tokio::test]
async fn unauthorized_agent_gets_console_hint_everywhere() {
    let t = T::new().await;
    // agent-c has gcal enabled but never connected; it has a stale record.
    let rec = t.h.record_calendar("agent-c", "行程").await;
    t.h.mock.clear_requests();
    let s = named("agent-c", "小幫手");
    let calls = [
        ("gcal_list_events", json!({})),
        ("gcal_create_event", event_input("E")),
        (
            "gcal_update_event",
            json!({ "event_id": "evt1", "summary": "s" }),
        ),
        ("gcal_delete_event", json!({ "event_id": "evt1" })),
        ("gcal_create_calendar", json!({ "name": "新" })),
        (
            "gcal_rename_calendar",
            json!({ "calendar_id": rec, "name": "新" }),
        ),
    ];
    for (tool, input) in calls {
        let out = t.call_as(&s, tool, input).await;
        assert!(out.is_error, "{tool}: {}", out.content);
        assert!(
            out.content.contains("小幫手 Google services")
                || out.content.contains("小幫手 Google 服務"),
            "{tool}: {}",
            out.content
        );
        assert!(
            out.content.to_lowercase().contains("author"),
            "{tool}: {}",
            out.content
        );
    }
    assert!(t.h.mock.calendar_inserts().is_empty());
    assert_eq!(t.h.calendars_of("agent-c").await.len(), 1);
    t.assert_clean();
}

#[tokio::test]
async fn unauthorized_agent_without_calendars_creates_none() {
    let t = T::new().await;
    let e = t
        .err("agent-c", "gcal_create_event", event_input("E"))
        .await;
    assert!(e.contains("Google services"), "{e}");
    assert!(t.h.mock.calendar_inserts().is_empty());
    assert!(t.h.mock.calendars().is_empty());
    assert!(t.h.calendars_of("agent-c").await.is_empty());
}

#[tokio::test]
async fn revoked_refresh_token_asks_to_reauthorize_and_keeps_calendars() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    t.h.mock.revoke_grant(&refresh_for("code-a"));
    let s = named("agent-a", "行銷助理");
    for (tool, input) in [
        ("gcal_create_event", event_input("E")),
        ("gcal_list_events", json!({})),
        (
            "gcal_rename_calendar",
            json!({ "calendar_id": a, "name": "新" }),
        ),
    ] {
        let out = t.call_as(&s, tool, input).await;
        assert!(out.is_error, "{tool}: {}", out.content);
        assert!(
            out.content.contains("行銷助理 Google services"),
            "{}",
            out.content
        );
        assert!(
            out.content.to_lowercase().contains("reauthoriz"),
            "{}",
            out.content
        );
        assert!(!says_gone_removed(&out.content), "{}", out.content);
    }
    assert_eq!(
        t.h.calendars_of("agent-a").await.len(),
        1,
        "token errors remove nothing"
    );
    // Agent b (same account, different grant) still works.
    t.ok("agent-b", "gcal_list_events", json!({})).await;
    t.assert_clean();
}

// ------------------------------------------------------------ 撤銷 Calendar 授權

#[tokio::test]
async fn disconnect_keeps_records_and_google_calendars() {
    let t = T::new().await;
    let a = t.create_calendar("agent-a", "行程").await;
    let x = t.create_calendar("agent-a", "專案 X").await;
    t.h.mock.add_event(&x, mock_event("keep", 1));
    t.h.mock.clear_requests();
    let d =
        t.h.gcal
            .service()
            .disconnect(&spec("agent-a"))
            .await
            .unwrap();
    assert!(d.had_credential);
    let store = t.h.agent_store("agent-a").await;
    assert!(!store.has_calendar_credential().await.unwrap());
    // Nothing was deleted at Google.
    assert!(
        t.h.mock
            .requests()
            .iter()
            .all(|r| r.method != "DELETE" && !r.is_revoke()),
        "{:?}",
        t.h.mock.requests()
    );
    assert!(t.h.mock.calendar(&a).is_some());
    assert_eq!(summaries_on(&t.h, &x), vec!["keep".to_owned()]);
    // Records kept, listed by the console status.
    let status = t.h.gcal.service().status(&spec("agent-a")).await.unwrap();
    assert!(!status.connected);
    let ids: Vec<_> = status
        .calendars
        .iter()
        .map(|c| c.calendar_id.clone())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&a) && ids.contains(&x));
    // Tools no longer work.
    for (tool, input) in [
        ("gcal_list_events", json!({})),
        ("gcal_create_event", event_input("E")),
        ("gcal_create_calendar", json!({ "name": "新" })),
    ] {
        let e = t.err("agent-a", tool, input).await;
        assert!(e.contains("Google services"), "{tool}: {e}");
    }
    assert!(t.h.mock.calendar_inserts().is_empty());
    assert_eq!(t.h.calendars_of("agent-a").await.len(), 2);
    t.assert_clean();
}
