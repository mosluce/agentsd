//! gcal-multi-calendar tasks 2.3–2.4 and 3.1–3.6: an agent's calendars on
//! demand — the calendar tools, the whitelist, the automatic default
//! calendar (one under concurrency), listing across calendars, finding
//! events on any calendar, and calendars that are gone at Google — against
//! the local Google mock.

mod common;

use std::sync::Arc;

use agents_connector_gcal::TOOL_NAMES;
use agents_core::RunId;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_store::MAX_AGENT_CALENDARS;
use common::*;
use serde_json::{Value, json};

const MAX_NAME: usize = agents_connector_gcal::MAX_CALENDAR_NAME_CHARS;

struct Rig {
    h: Harness,
    tools: Vec<Arc<dyn Tool>>,
    /// Every tool output so far (checked for URLs and slash commands).
    outputs: std::sync::Mutex<Vec<String>>,
}

impl Rig {
    /// `agent-a` and `agent-b` connected, without calendars.
    async fn connected() -> Self {
        let h = Harness::start().await;
        h.connect_ok("agent-a", "code-a").await;
        h.connect_ok("agent-b", "code-b").await;
        h.mock.clear_requests();
        let tools = h.gcal.tools();
        Self {
            h,
            tools,
            outputs: std::sync::Mutex::new(Vec::new()),
        }
    }

    async fn call_spec(
        &self,
        spec: &agents_core::AgentSpec,
        tool: &str,
        input: Value,
    ) -> ToolOutput {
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
            .unwrap_or_else(|| panic!("tool {tool}"));
        let out = t.call(&ctx, input).await.unwrap();
        assert!(!lazy.started());
        self.outputs.lock().unwrap().push(out.content.clone());
        out
    }

    async fn call(&self, id: &str, tool: &str, input: Value) -> ToolOutput {
        self.call_spec(&spec(id), tool, input).await
    }

    async fn ok(&self, id: &str, tool: &str, input: Value) -> Value {
        let out = self.call(id, tool, input.clone()).await;
        assert!(!out.is_error, "{tool}({input}): {}", out.content);
        serde_json::from_str(&out.content).expect("JSON result")
    }

    async fn err(&self, id: &str, tool: &str, input: Value) -> String {
        let out = self.call(id, tool, input.clone()).await;
        assert!(out.is_error, "{tool}({input}) should fail: {}", out.content);
        out.content
    }

    /// `id` creates a calendar `name` through the tool; returns its id.
    async fn create_calendar(&self, id: &str, name: &str) -> String {
        let v = self
            .ok(id, "gcal_create_calendar", json!({ "name": name }))
            .await;
        v["created"]["calendar_id"].as_str().unwrap().to_owned()
    }

    /// Model-facing texts never carry URLs or slash commands (event
    /// results may carry Google's own `html_link`).
    fn assert_no_urls_in_errors_or_notes(&self) {
        for out in self.outputs.lock().unwrap().iter() {
            let text = match serde_json::from_str::<Value>(out) {
                Ok(mut v) => {
                    strip_links(&mut v);
                    v.to_string()
                }
                Err(_) => out.clone(),
            };
            for bad in ["http://", "https://", "/calendar", "/gcal", "www."] {
                assert!(!text.contains(bad), "{bad} in {out}");
            }
        }
    }
}

/// Remove `html_link` fields (Google's event links) from a result.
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

fn tomorrow_15() -> Value {
    let d = chrono::Utc::now().date_naive() + chrono::Duration::days(1);
    json!({
        "summary": "繳電話費",
        "start": format!("{d}T15:00"),
        "end": format!("{d}T16:00"),
        "time_zone": "Asia/Taipei",
        "reminders": [{"method": "popup", "minutes": 30}]
    })
}

/// A timed mock event (Google resource shape) on a given local time.
fn mock_event(summary: &str, start: &str, end: &str) -> Value {
    json!({
        "summary": summary,
        "start": { "dateTime": start, "timeZone": TIME_ZONE },
        "end": { "dateTime": end, "timeZone": TIME_ZONE },
    })
}

/// Agent `id` in the test tenant with the `gcal` connector and display
/// name `name`, registered and holding a Calendar grant.
async fn agent_named(h: &Harness, id: &str, name: &str) -> agents_core::AgentSpec {
    let mut s = agents_core::testing::agent_spec(id);
    s.name = name.to_owned();
    s.connectors = vec!["gcal".to_owned()];
    agents_store::testing::register_test_agents(&h.store, std::slice::from_ref(&s))
        .await
        .unwrap();
    let refresh = refresh_for(id);
    h.mock.state().refresh_issued.push(refresh.clone());
    h.store
        .tenant(s.tenant_id)
        .agent(s.key)
        .await
        .unwrap()
        .save_calendar_credential(&master_key(), &agents_store::SecretString::new(refresh))
        .await
        .unwrap();
    s
}

// ---- 3.1: calendar tools ------------------------------------------------------

#[tokio::test]
async fn seven_tools_in_order_and_none_deletes_a_calendar() {
    assert_eq!(
        TOOL_NAMES,
        [
            "gcal_list_events",
            "gcal_create_event",
            "gcal_update_event",
            "gcal_delete_event",
            "gcal_list_calendars",
            "gcal_create_calendar",
            "gcal_rename_calendar",
        ]
    );
    let rig = Rig::connected().await;
    let names: Vec<&str> = rig.tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, TOOL_NAMES);
    for t in &rig.tools {
        let d = t.definition();
        let text = d.to_string().to_lowercase();
        assert!(!text.contains("http"), "{d}");
        let n = t.name();
        assert!(
            !(n.contains("delete") || n.contains("remove")) || n == "gcal_delete_event",
            "{n}"
        );
    }
    let create = rig
        .tools
        .iter()
        .find(|t| t.name() == "gcal_create_calendar")
        .unwrap()
        .definition();
    let desc = create["description"].as_str().unwrap();
    assert!(desc.contains("default calendar"), "{desc}");
    assert!(desc.contains("explicitly asks"), "{desc}");
}

#[tokio::test]
async fn create_calendar_trims_records_and_first_becomes_default() {
    let rig = Rig::connected().await;
    let v = rig
        .ok(
            "agent-a",
            "gcal_create_calendar",
            json!({"name": "  專案 X  "}),
        )
        .await;
    let id = v["created"]["calendar_id"].as_str().unwrap();
    assert_eq!(v["created"]["name"], "專案 X");
    assert_eq!(v["created"]["is_default"], true);
    let cal = rig.h.mock.calendar(id).unwrap();
    assert_eq!(cal.summary, "專案 X");
    assert_eq!(cal.time_zone, TIME_ZONE);
    let insert = &rig.h.mock.calendar_inserts()[0];
    assert_eq!(
        insert.json(),
        json!({"summary": "專案 X", "timeZone": TIME_ZONE})
    );

    let second = rig.create_calendar("agent-a", "專案 Y").await;
    rig.h.mock.clear_requests();
    let v = rig.ok("agent-a", "gcal_list_calendars", json!({})).await;
    assert_eq!(
        v["calendars"],
        json!([
            {"calendar_id": id, "name": "專案 X", "is_default": true},
            {"calendar_id": second, "name": "專案 Y", "is_default": false},
        ])
    );
    // Listing calendars never asks Google.
    assert!(rig.h.mock.requests().is_empty());
}

#[tokio::test]
async fn create_calendar_refuses_past_the_limit() {
    let rig = Rig::connected().await;
    for i in 0..MAX_AGENT_CALENDARS {
        rig.h.record_calendar("agent-a", &format!("c{i}")).await;
    }
    rig.h.mock.clear_requests();
    let msg = rig
        .err(
            "agent-a",
            "gcal_create_calendar",
            json!({"name": "one more"}),
        )
        .await;
    assert!(msg.contains("limit"), "{msg}");
    assert!(msg.contains(&MAX_AGENT_CALENDARS.to_string()), "{msg}");
    assert!(rig.h.mock.calendar_inserts().is_empty());
    assert_eq!(
        rig.h.calendars_of("agent-a").await.len(),
        MAX_AGENT_CALENDARS
    );
    rig.assert_no_urls_in_errors_or_notes();
}

#[tokio::test]
async fn create_calendar_refuses_a_duplicate_name_with_the_existing_id() {
    let rig = Rig::connected().await;
    let existing = rig.create_calendar("agent-a", "專案 X").await;
    rig.h.mock.clear_requests();
    let msg = rig
        .err(
            "agent-a",
            "gcal_create_calendar",
            json!({"name": " 專案 X  "}),
        )
        .await;
    assert!(msg.contains("already has a calendar"), "{msg}");
    assert!(msg.contains(&existing), "{msg}");
    assert!(rig.h.mock.calendar_inserts().is_empty());
    // Another agent may use the same name.
    rig.create_calendar("agent-b", "專案 X").await;
    assert_eq!(rig.h.calendars_of("agent-b").await[0].summary, "專案 X");
}

#[tokio::test]
async fn calendar_name_rules_apply_to_create_and_rename() {
    let rig = Rig::connected().await;
    let id = rig.create_calendar("agent-a", "原名").await;
    rig.create_calendar("agent-a", "另一本").await;
    rig.h.mock.clear_requests();
    let long = "長".repeat(MAX_NAME + 1);
    for bad in ["", "   ", "a\u{7}b", long.as_str()] {
        let msg = rig
            .err("agent-a", "gcal_create_calendar", json!({"name": bad}))
            .await;
        assert!(msg.starts_with("invalid arguments"), "{bad:?}: {msg}");
        let msg = rig
            .err(
                "agent-a",
                "gcal_rename_calendar",
                json!({"calendar_id": id, "name": bad}),
            )
            .await;
        assert!(msg.starts_with("invalid arguments"), "{bad:?}: {msg}");
    }
    assert!(
        rig.err("agent-a", "gcal_create_calendar", json!({"name": long}))
            .await
            .contains("longer than 200")
    );
    let msg = rig
        .err(
            "agent-a",
            "gcal_rename_calendar",
            json!({"calendar_id": id, "name": "另一本 "}),
        )
        .await;
    assert!(msg.contains("already has a calendar"), "{msg}");
    assert!(rig.h.mock.requests().is_empty(), "Google unchanged");
    assert_eq!(rig.h.mock.calendar(&id).unwrap().summary, "原名");
}

#[tokio::test]
async fn rename_calendar_syncs_to_google() {
    let rig = Rig::connected().await;
    let id = rig.create_calendar("agent-a", "專案 X").await;
    let v = rig
        .ok(
            "agent-a",
            "gcal_rename_calendar",
            json!({"calendar_id": id, "name": "專案 X（結案）"}),
        )
        .await;
    assert_eq!(
        v["renamed"],
        json!({"calendar_id": id, "name": "專案 X（結案）"})
    );
    assert_eq!(rig.h.mock.calendar(&id).unwrap().summary, "專案 X（結案）");
    let v = rig.ok("agent-a", "gcal_list_calendars", json!({})).await;
    assert_eq!(v["calendars"][0]["name"], "專案 X（結案）");
}

// ---- 3.2: the whitelist ---------------------------------------------------------

#[tokio::test]
async fn other_calendars_are_not_found_without_any_google_request() {
    let rig = Rig::connected().await;
    let a = rig.create_calendar("agent-a", "A").await;
    let b = rig.create_calendar("agent-b", "B").await;
    let eb = rig.ok("agent-b", "gcal_create_event", tomorrow_15()).await["created"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // The user's primary calendar exists at Google.
    rig.h.mock.state().calendars.insert(
        "owner@gmail.com".into(),
        MockCalendar {
            summary: "Personal".into(),
            time_zone: TIME_ZONE.into(),
            events: Default::default(),
        },
    );
    rig.h.mock.clear_requests();
    for other in ["owner@gmail.com", "primary", b.as_str()] {
        let with_cal = |mut v: Value| {
            v["calendar_id"] = json!(other);
            v
        };
        for (tool, input) in [
            ("gcal_list_events", json!({"calendar_id": other})),
            ("gcal_create_event", with_cal(tomorrow_15())),
            (
                "gcal_update_event",
                json!({"calendar_id": other, "event_id": eb, "summary": "hijack"}),
            ),
            (
                "gcal_delete_event",
                json!({"calendar_id": other, "event_id": eb}),
            ),
            (
                "gcal_rename_calendar",
                json!({"calendar_id": other, "name": "hijack"}),
            ),
        ] {
            let msg = rig.err("agent-a", tool, input).await;
            assert!(msg.starts_with("calendar not found"), "{tool}: {msg}");
        }
    }
    assert!(
        rig.h.mock.requests().is_empty(),
        "{:?}",
        rig.h.mock.requests()
    );
    assert_eq!(rig.h.mock.calendar(&b).unwrap().summary, "B");
    assert_eq!(
        rig.h.mock.calendar(&b).unwrap().events[&eb]["summary"],
        "繳電話費"
    );
    assert!(
        rig.h
            .mock
            .calendar("owner@gmail.com")
            .unwrap()
            .events
            .is_empty()
    );
    // agent-a's own calendar is unaffected.
    assert_eq!(rig.h.calendars_of("agent-a").await[0].calendar_id, a);
    rig.assert_no_urls_in_errors_or_notes();
}

#[tokio::test]
async fn event_of_no_own_calendar_is_not_found() {
    let rig = Rig::connected().await;
    rig.create_calendar("agent-a", "A1").await;
    rig.create_calendar("agent-a", "A2").await;
    rig.create_calendar("agent-b", "B").await;
    let eb = rig.ok("agent-b", "gcal_create_event", tomorrow_15()).await["created"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for (tool, input) in [
        ("gcal_update_event", json!({"event_id": eb, "summary": "x"})),
        ("gcal_delete_event", json!({"event_id": eb})),
    ] {
        rig.h.mock.clear_requests();
        let msg = rig.err("agent-a", tool, input).await;
        assert!(msg.starts_with("event not found"), "{msg}");
        // Both of agent-a's calendars were searched, nothing else.
        let reqs = rig.h.mock.calendar_requests();
        assert_eq!(reqs.len(), 2, "{reqs:?}");
    }
    assert_eq!(
        rig.h.calendars_of("agent-a").await.len(),
        2,
        "nothing removed"
    );
}

// ---- 2.3 / 3.3: the default calendar is created on demand ------------------------

#[tokio::test]
async fn first_event_creates_the_default_calendar() {
    let rig = Rig::connected().await;
    let s = agent_named(&rig.h, "mkt", "行銷助理").await;
    let out = rig.call_spec(&s, "gcal_create_event", tomorrow_15()).await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    let cal = v["created"]["calendar_id"].as_str().unwrap();
    assert_eq!(v["created"]["calendar_name"], "oh my agent · 行銷助理");
    assert_eq!(
        rig.h.mock.calendar(cal).unwrap().summary,
        "oh my agent · 行銷助理"
    );
    assert_eq!(rig.h.mock.calendar(cal).unwrap().events.len(), 1);
    let store = rig.h.store.tenant(s.tenant_id).agent(s.key).await.unwrap();
    let rec = store.default_calendar().await.unwrap().unwrap();
    assert_eq!(rec.calendar_id, cal);
    // Reminder and time as asked.
    let ev = rig
        .h
        .mock
        .calendar(cal)
        .unwrap()
        .events
        .values()
        .next()
        .cloned()
        .unwrap();
    assert_eq!(ev["reminders"]["overrides"][0]["minutes"], 30);
    assert_eq!(ev["start"]["timeZone"], "Asia/Taipei");
    // The next event goes to the same calendar.
    let out = rig.call_spec(&s, "gcal_create_event", tomorrow_15()).await;
    assert!(!out.is_error);
    assert_eq!(rig.h.mock.calendar_inserts().len(), 1);
}

#[tokio::test]
async fn default_calendar_name_uses_the_slug_or_is_cut_to_the_limit() {
    let rig = Rig::connected().await;
    let blank = agent_named(&rig.h, "helper", "   ").await;
    rig.call_spec(&blank, "gcal_create_event", tomorrow_15())
        .await;
    let long = agent_named(&rig.h, "longname", &"名".repeat(MAX_NAME * 2)).await;
    rig.call_spec(&long, "gcal_create_event", tomorrow_15())
        .await;
    let names: Vec<String> = rig
        .h
        .mock
        .calendar_inserts()
        .iter()
        .map(|r| r.json()["summary"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names[0], "oh my agent · helper");
    assert!(names[1].starts_with("oh my agent · 名"), "{}", names[1]);
    assert_eq!(names[1].chars().count(), MAX_NAME);
}

#[tokio::test]
async fn concurrent_first_events_create_one_calendar() {
    let rig = Rig::connected().await;
    let input = tomorrow_15();
    let (a, b, c, d) = tokio::join!(
        rig.call("agent-a", "gcal_create_event", input.clone()),
        rig.call("agent-a", "gcal_create_event", input.clone()),
        rig.call("agent-a", "gcal_create_event", input.clone()),
        rig.call("agent-a", "gcal_create_event", input.clone()),
    );
    for out in [&a, &b, &c, &d] {
        assert!(!out.is_error, "{}", out.content);
    }
    assert_eq!(rig.h.mock.calendar_inserts().len(), 1, "one calendar only");
    let cals = rig.h.calendars_of("agent-a").await;
    assert_eq!(cals.len(), 1);
    assert!(cals[0].is_default);
    assert_eq!(
        rig.h
            .mock
            .calendar(&cals[0].calendar_id)
            .unwrap()
            .events
            .len(),
        4
    );
}

#[tokio::test]
async fn no_calendar_is_created_for_invalid_input_or_without_authorization() {
    let rig = Rig::connected().await;
    for bad in [
        json!({"summary": "x", "start": "2026-11-06T16:00", "end": "2026-11-06T15:00"}),
        json!({"summary": "x", "start": "soon", "end": "later"}),
        json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "time_zone": "Mars/Base"}),
        json!({"summary": "x", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00", "recurrence": ["FREQ=DAILY"]}),
    ] {
        let msg = rig.err("agent-a", "gcal_create_event", bad).await;
        assert!(msg.starts_with("invalid arguments"), "{msg}");
    }
    // agent-c never authorized.
    let msg = rig.err("agent-c", "gcal_create_event", tomorrow_15()).await;
    assert!(msg.contains("authorization"), "{msg}");
    // Listing never creates one either.
    let v = rig.ok("agent-a", "gcal_list_events", json!({})).await;
    assert_eq!(v["count"], 0);
    assert!(
        rig.h.mock.requests().is_empty(),
        "{:?}",
        rig.h.mock.requests()
    );
    assert!(rig.h.calendars_of("agent-a").await.is_empty());
    assert!(rig.h.calendars_of("agent-c").await.is_empty());
}

#[tokio::test]
async fn create_event_on_a_named_calendar() {
    let rig = Rig::connected().await;
    let plans = rig.create_calendar("agent-a", "行程").await;
    let project = rig.create_calendar("agent-a", "專案 X").await;
    let mut input = tomorrow_15();
    input["summary"] = json!("期中報告");
    input["calendar_id"] = json!(project);
    let v = rig.ok("agent-a", "gcal_create_event", input).await;
    assert_eq!(v["created"]["calendar_id"], project);
    assert_eq!(v["created"]["calendar_name"], "專案 X");
    assert_eq!(rig.h.mock.calendar(&project).unwrap().events.len(), 1);
    assert!(rig.h.mock.calendar(&plans).unwrap().events.is_empty());
    // Without calendar_id: the default calendar.
    let v = rig.ok("agent-a", "gcal_create_event", tomorrow_15()).await;
    assert_eq!(v["created"]["calendar_id"], plans);
}

// ---- 3.4: listing across calendars ----------------------------------------------

#[tokio::test]
async fn list_merges_all_calendars_by_start_time() {
    let rig = Rig::connected().await;
    let plans = rig.create_calendar("agent-a", "行程").await;
    let project = rig.create_calendar("agent-a", "專案 X").await;
    rig.h.mock.add_event(
        &plans,
        mock_event(
            "P2",
            "2030-01-02T10:00:00+08:00",
            "2030-01-02T11:00:00+08:00",
        ),
    );
    rig.h.mock.add_event(
        &project,
        mock_event(
            "X1",
            "2030-01-01T09:00:00+08:00",
            "2030-01-01T10:00:00+08:00",
        ),
    );
    rig.h.mock.add_event(
        &plans,
        mock_event(
            "P1",
            "2030-01-01T08:00:00+08:00",
            "2030-01-01T09:00:00+08:00",
        ),
    );
    rig.h.mock.add_event(
        &project,
        json!({
            "summary": "X-allday",
            "start": {"date": "2030-01-02"}, "end": {"date": "2030-01-03"}
        }),
    );
    rig.h.mock.clear_requests();
    let range = json!({"time_min": "2030-01-01", "time_max": "2030-01-08"});
    let v = rig.ok("agent-a", "gcal_list_events", range.clone()).await;
    let got: Vec<(&str, &str)> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["summary"].as_str().unwrap(),
                e["calendar_name"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("P1", "行程"),
            ("X1", "專案 X"),
            ("X-allday", "專案 X"),
            ("P2", "行程")
        ]
    );
    assert_eq!(v["events"][1]["calendar_id"], project);
    assert_eq!(v["count"], 4);
    assert!(v.get("more_events").is_none(), "{v}");
    assert_eq!(rig.h.mock.calendar_requests().len(), 2);

    // max_results caps the merged list and flags more events.
    let mut q = range.clone();
    q["max_results"] = json!(3);
    let v = rig.ok("agent-a", "gcal_list_events", q).await;
    assert_eq!(v["count"], 3);
    assert_eq!(v["more_events"], true);
    assert_eq!(v["events"][2]["summary"], "X-allday");

    // Only the named calendar.
    rig.h.mock.clear_requests();
    let mut q = range;
    q["calendar_id"] = json!(project);
    let v = rig.ok("agent-a", "gcal_list_events", q).await;
    let names: Vec<&str> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["summary"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["X1", "X-allday"]);
    let reqs = rig.h.mock.calendar_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        percent_decode(reqs[0].path.split('/').nth(5).unwrap()),
        project
    );
}

#[tokio::test]
async fn list_queries_every_calendar_of_many() {
    let rig = Rig::connected().await;
    let mut ids = Vec::new();
    for i in 0..9 {
        let id = rig.h.record_calendar("agent-a", &format!("c{i}")).await;
        rig.h.mock.add_event(
            &id,
            mock_event(
                &format!("e{i}"),
                &format!("2030-01-01T{:02}:00:00+08:00", 9 + i),
                &format!("2030-01-01T{:02}:30:00+08:00", 9 + i),
            ),
        );
        ids.push(id);
    }
    rig.h.mock.clear_requests();
    let v = rig
        .ok(
            "agent-a",
            "gcal_list_events",
            json!({"time_min": "2030-01-01", "time_max": "2030-01-02"}),
        )
        .await;
    assert_eq!(v["count"], 9);
    let names: Vec<String> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["summary"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, (0..9).map(|i| format!("e{i}")).collect::<Vec<_>>());
    let mut queried: Vec<String> = rig
        .h
        .mock
        .calendar_requests()
        .iter()
        .map(|r| percent_decode(r.path.split('/').nth(5).unwrap()))
        .collect();
    queried.sort();
    ids.sort();
    assert_eq!(queried, ids);
}

#[tokio::test]
async fn list_reports_and_forgets_a_calendar_gone_at_google() {
    let rig = Rig::connected().await;
    let plans = rig.create_calendar("agent-a", "行程").await;
    let x = rig.create_calendar("agent-a", "專案 X").await;
    let y = rig.create_calendar("agent-a", "專案 Y").await;
    for (cal, name) in [(&plans, "P"), (&x, "X"), (&y, "Y")] {
        rig.h.mock.add_event(
            cal,
            mock_event(
                name,
                "2030-01-01T09:00:00+08:00",
                "2030-01-01T10:00:00+08:00",
            ),
        );
    }
    rig.h.mock.delete_calendar(&y);
    let v = rig
        .ok(
            "agent-a",
            "gcal_list_events",
            json!({"time_min": "2030-01-01", "time_max": "2030-01-02"}),
        )
        .await;
    let names: Vec<&str> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["summary"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["P", "X"]);
    assert_eq!(
        v["removed_calendars"],
        json!([{"calendar_id": y, "name": "專案 Y"}])
    );
    assert!(
        v["removed_note"]
            .as_str()
            .unwrap()
            .contains("no longer exist")
    );
    let v = rig.ok("agent-a", "gcal_list_calendars", json!({})).await;
    assert_eq!(v["count"], 2);
    rig.assert_no_urls_in_errors_or_notes();
}

// ---- 3.5: update / delete search the agent's calendars ----------------------------

#[tokio::test]
async fn update_and_delete_find_events_on_other_calendars() {
    let rig = Rig::connected().await;
    let plans = rig.create_calendar("agent-a", "行程").await;
    let x = rig.create_calendar("agent-a", "專案 X").await;
    let e1 = rig.h.mock.add_event(
        &x,
        mock_event(
            "Move me",
            "2030-01-01T09:00:00+08:00",
            "2030-01-01T10:00:00+08:00",
        ),
    );
    let e2 = rig.h.mock.add_event(
        &x,
        mock_event(
            "Drop me",
            "2030-01-01T11:00:00+08:00",
            "2030-01-01T12:00:00+08:00",
        ),
    );
    rig.h.mock.clear_requests();
    let v = rig
        .ok(
            "agent-a",
            "gcal_update_event",
            json!({"event_id": e1, "start": "2030-01-01T10:00", "end": "2030-01-01T11:00"}),
        )
        .await;
    assert_eq!(v["updated"]["start"], "2030-01-01T10:00:00+08:00");
    assert_eq!(v["updated"]["calendar_id"], x);
    // The default calendar first (404), then the next one.
    let reqs = rig.h.mock.calendar_requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].path.contains(&plans) || percent_decode(&reqs[0].path).contains(&plans));
    let v = rig
        .ok("agent-a", "gcal_delete_event", json!({"event_id": e2}))
        .await;
    assert_eq!(v["deleted"], e2);
    assert_eq!(v["calendar_name"], "專案 X");
    assert!(!rig.h.mock.calendar(&x).unwrap().events.contains_key(&e2));
    assert_eq!(
        rig.h.mock.calendar(&x).unwrap().events[&e1]["start"]["dateTime"],
        "2030-01-01T10:00:00+08:00"
    );
    // With calendar_id: only that calendar.
    rig.h.mock.clear_requests();
    rig.ok(
        "agent-a",
        "gcal_update_event",
        json!({"event_id": e1, "calendar_id": x, "summary": "Moved"}),
    )
    .await;
    assert_eq!(rig.h.mock.calendar_requests().len(), 1);
    // A wrong calendar_id: the event is not found there.
    let msg = rig
        .err(
            "agent-a",
            "gcal_delete_event",
            json!({"event_id": e1, "calendar_id": plans}),
        )
        .await;
    assert!(msg.starts_with("event not found"), "{msg}");
    assert_eq!(rig.h.calendars_of("agent-a").await.len(), 2);
}

// ---- 2.4 / 3.6: calendars gone at Google ----------------------------------------

#[tokio::test]
async fn deleted_named_calendar_is_removed_and_reported() {
    let rig = Rig::connected().await;
    rig.create_calendar("agent-a", "行程").await;
    let x = rig.create_calendar("agent-a", "專案 X").await;
    rig.h.mock.delete_calendar(&x);
    rig.h.mock.clear_requests();
    let mut input = tomorrow_15();
    input["calendar_id"] = json!(x);
    let msg = rig.err("agent-a", "gcal_create_event", input).await;
    assert!(msg.contains("\"專案 X\""), "{msg}");
    assert!(
        msg.contains("no longer exists") && msg.contains("removed"),
        "{msg}"
    );
    assert!(
        !msg.contains("Google services") && !msg.contains("reconnect"),
        "{msg}"
    );
    // Confirmed with calendars.get before forgetting it.
    let reqs = rig.h.mock.calendar_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].method, "GET");
    let v = rig.ok("agent-a", "gcal_list_calendars", json!({})).await;
    assert_eq!(v["count"], 1);
    assert_eq!(v["calendars"][0]["name"], "行程");
    rig.assert_no_urls_in_errors_or_notes();
}

#[tokio::test]
async fn deleted_default_calendar_is_replaced_by_the_oldest_or_recreated() {
    let rig = Rig::connected().await;
    let plans = rig.create_calendar("agent-a", "行程").await;
    let x = rig.create_calendar("agent-a", "專案 X").await;
    rig.create_calendar("agent-a", "專案 Y").await;
    rig.h.mock.delete_calendar(&plans);
    let msg = rig.err("agent-a", "gcal_create_event", tomorrow_15()).await;
    assert!(
        msg.contains("no longer exists") && msg.contains("default calendar"),
        "{msg}"
    );
    let cals = rig.h.calendars_of("agent-a").await;
    assert_eq!(cals.len(), 2);
    assert_eq!(cals[0].calendar_id, x);
    assert!(
        cals[0].is_default,
        "the oldest remaining one is the default"
    );

    // An agent whose only (default) calendar was deleted gets a new one on
    // the next event.
    let only = rig.create_calendar("agent-b", "唯一").await;
    rig.h.mock.delete_calendar(&only);
    let msg = rig.err("agent-b", "gcal_create_event", tomorrow_15()).await;
    assert!(msg.contains("default calendar"), "{msg}");
    assert!(rig.h.calendars_of("agent-b").await.is_empty());
    let v = rig.ok("agent-b", "gcal_create_event", tomorrow_15()).await;
    assert_eq!(v["created"]["calendar_name"], default_name("agent-b"));
    assert_ne!(v["created"]["calendar_id"], json!(only));
}

#[tokio::test]
async fn forbidden_calendar_is_removed_but_a_rate_limit_is_not() {
    let rig = Rig::connected().await;
    let limited = rig.create_calendar("agent-a", "忙碌").await;
    let forbidden = rig.create_calendar("agent-a", "別人的").await;
    rig.h.mock.rate_limit_calendar(&limited);
    rig.h.mock.forbid_calendar(&forbidden);

    // Rate limited: a temporary error, the record stays (default too).
    let msg = rig.err("agent-a", "gcal_create_event", tomorrow_15()).await;
    assert!(msg.contains("rate limit"), "{msg}");
    assert!(!msg.contains("removed"), "{msg}");
    let msg = rig
        .err(
            "agent-a",
            "gcal_list_events",
            json!({"calendar_id": limited}),
        )
        .await;
    assert!(msg.contains("rate limit"), "{msg}");
    let msg = rig
        .err(
            "agent-a",
            "gcal_rename_calendar",
            json!({"calendar_id": limited, "name": "新名"}),
        )
        .await;
    assert!(msg.contains("rate limit"), "{msg}");
    assert_eq!(rig.h.calendars_of("agent-a").await.len(), 2);

    // Forbidden (no access any more): confirmed and removed.
    let mut input = tomorrow_15();
    input["calendar_id"] = json!(forbidden);
    let msg = rig.err("agent-a", "gcal_create_event", input).await;
    assert!(
        msg.contains("no longer") && msg.contains("removed"),
        "{msg}"
    );
    let cals = rig.h.calendars_of("agent-a").await;
    assert_eq!(cals.len(), 1);
    assert_eq!(cals[0].calendar_id, limited);
    rig.assert_no_urls_in_errors_or_notes();
}

#[tokio::test]
async fn rename_of_a_deleted_calendar_removes_it() {
    let rig = Rig::connected().await;
    let x = rig.create_calendar("agent-a", "專案 X").await;
    rig.h.mock.delete_calendar(&x);
    let msg = rig
        .err(
            "agent-a",
            "gcal_rename_calendar",
            json!({"calendar_id": x, "name": "新名"}),
        )
        .await;
    assert!(
        msg.contains("no longer exists") && msg.contains("removed"),
        "{msg}"
    );
    assert!(rig.h.calendars_of("agent-a").await.is_empty());
}

#[tokio::test]
async fn token_failures_never_remove_calendars() {
    let mut rig = Rig::connected().await;
    rig.create_calendar("agent-a", "行程").await;
    rig.h.mock.revoke_grant(&refresh_for("code-a"));
    rig.h.restart();
    rig.tools = rig.h.gcal.tools();
    for (tool, input) in [
        ("gcal_list_events", json!({})),
        ("gcal_create_event", tomorrow_15()),
        ("gcal_delete_event", json!({"event_id": "e"})),
    ] {
        let msg = rig.err("agent-a", tool, input).await;
        assert!(msg.contains("reauthorized"), "{tool}: {msg}");
        assert!(msg.contains("Google services"), "{tool}: {msg}");
    }
    assert_eq!(rig.h.calendars_of("agent-a").await.len(), 1);
}
