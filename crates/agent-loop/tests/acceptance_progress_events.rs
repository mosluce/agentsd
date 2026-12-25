//! Blind acceptance tests for discord-progress-feedback, agent-runtime spec
//! requirements "執行進度事件" (run progress events) and "工具類別" (tool
//! categories), written against the public loop interfaces only.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{response, text_response, tool_use, tool_use_response};
use agents_agent_loop::{RunEvent, RunObserver, RunOutcome, RunResult, ToolRegistry};
use agents_core::tool::{Tool, ToolCategory, ToolContext, ToolFatal, ToolOutput};
use agents_model::StopReason;
use agents_store::StoredMessage;
use async_trait::async_trait;
use common::*;
use serde_json::{Value, json};

// ---------------------------------------------------------------- helpers

/// Records every event it receives, in order.
#[derive(Default)]
struct Recorder(Mutex<Vec<RunEvent>>);

impl Recorder {
    fn events(&self) -> Vec<RunEvent> {
        self.0.lock().unwrap().clone()
    }
}

impl RunObserver for Recorder {
    fn on_event(&self, event: RunEvent) {
        self.0.lock().unwrap().push(event);
    }
}

/// Panics on every event (after recording it).
#[derive(Default)]
struct Panicker(Mutex<usize>);

impl RunObserver for Panicker {
    fn on_event(&self, _event: RunEvent) {
        *self.0.lock().unwrap() += 1;
        panic!("observer exploded");
    }
}

type Answer = dyn Fn(&Value) -> ToolOutput + Send + Sync;

/// A platform or sandbox tool with an explicit category.
struct CatTool {
    name: String,
    category: ToolCategory,
    sandbox: bool,
    delay: Option<Duration>,
    barrier: Option<Arc<tokio::sync::Barrier>>,
    answer: Box<Answer>,
}

impl CatTool {
    fn new(
        name: &str,
        category: ToolCategory,
        answer: impl Fn(&Value) -> ToolOutput + Send + Sync + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            category,
            sandbox: false,
            delay: None,
            barrier: None,
            answer: Box::new(answer),
        }
    }

    fn arc(self) -> Arc<dyn Tool> {
        Arc::new(self)
    }
}

#[async_trait]
impl Tool for CatTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn definition(&self) -> Value {
        json!({
            "name": self.name,
            "description": "test tool",
            "input_schema": {"type": "object"},
        })
    }

    fn uses_sandbox(&self) -> bool {
        self.sandbox
    }

    fn category(&self) -> ToolCategory {
        self.category
    }

    async fn call(&self, _ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        if let Some(b) = &self.barrier {
            b.wait().await;
        }
        if let Some(d) = self.delay {
            tokio::time::sleep(d).await;
        }
        Ok((self.answer)(&input))
    }
}

/// A response with a text block followed by tool_use blocks.
fn narrated(text: &str, calls: &[(&str, &str, Value)]) -> agents_model::MessagesResponse {
    let mut content = vec![json!({"type": "text", "text": text})];
    content.extend(
        calls
            .iter()
            .map(|(id, name, input)| tool_use(id, name, input.clone())),
    );
    response(content, StopReason::ToolUse)
}

fn bash_tool() -> Arc<dyn Tool> {
    agents_agent_loop::tools::sandbox_tools()
        .into_iter()
        .find(|t| t.category() == ToolCategory::Command)
        .expect("sandbox tools include the shell tool")
}

fn editor_tool() -> Arc<dyn Tool> {
    agents_agent_loop::tools::sandbox_tools()
        .into_iter()
        .find(|t| t.category() == ToolCategory::Files)
        .expect("sandbox tools include the file editor tool")
}

async fn run_observed(
    h: &Harness,
    key: &str,
    text: &str,
    tools: Vec<Arc<dyn Tool>>,
    observer: Option<Arc<dyn RunObserver>>,
) -> RunOutcome {
    let mut input = h.input(key, text, tools);
    input.observer = observer;
    // Fixed send time so runs on different harnesses are comparable.
    input.context.sent_at = Some(
        chrono::DateTime::parse_from_rfc3339("2026-11-05T08:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
    );
    h.agent_loop().run(input).await
}

fn assert_no_secret(events: &[RunEvent], secrets: &[&str]) {
    for e in events {
        let dbg = format!("{e:?}");
        for s in secrets {
            assert!(!dbg.contains(s), "event {dbg} leaks secret fragment {s:?}");
        }
    }
}

fn model_calls(events: &[RunEvent]) -> Vec<u32> {
    events
        .iter()
        .filter_map(|e| match e {
            RunEvent::ModelCall { n } => Some(*n),
            _ => None,
        })
        .collect()
}

fn reply_text(o: &RunOutcome) -> &str {
    match &o.result {
        RunResult::Reply { text, .. } => text,
        other => panic!("expected a reply, got {other:?}"),
    }
}

// ------------------------------------------------- Scenario: event order

/// Scenario 多輪工具執行的事件順序: model call 1, shell tool started,
/// shell tool finished ok, model call 2 — exactly, with the real bash tool.
#[tokio::test]
async fn multi_turn_shell_run_emits_events_in_order() {
    let h = Harness::new().await;
    h.sandbox.push_output(0, "hello\n");
    let bash = bash_tool();
    let name = bash.name().to_string();
    h.provider.push_response(tool_use_response(&[(
        "tu_1",
        &name,
        json!({"command": "echo hello"}),
    )]));
    h.provider.push_response(text_response("done"));

    let rec = Arc::new(Recorder::default());
    let out = run_observed(&h, "t-order", "say hello", vec![bash], Some(rec.clone())).await;
    assert_eq!(reply_text(&out), "done");

    assert_eq!(
        rec.events(),
        vec![
            RunEvent::ModelCall { n: 1 },
            RunEvent::ToolStarted {
                id: "tu_1".into(),
                category: ToolCategory::Command,
            },
            RunEvent::ToolFinished {
                id: "tu_1".into(),
                ok: true,
            },
            RunEvent::ModelCall { n: 2 },
        ]
    );
}

/// ModelCall numbering is 1-based, consecutive, and each model call event
/// precedes the tool events of that call's response.
#[tokio::test]
async fn model_calls_are_numbered_and_precede_their_tools() {
    let h = Harness::new().await;
    let tool = CatTool::new("probe", ToolCategory::Other, |_| ToolOutput::ok("x")).arc();
    for i in 0..3 {
        h.provider.push_response(tool_use_response(&[(
            &format!("tu_{i}"),
            "probe",
            json!({}),
        )]));
    }
    h.provider.push_response(text_response("finished"));

    let rec = Arc::new(Recorder::default());
    let out = run_observed(&h, "t-num", "go", vec![tool], Some(rec.clone())).await;
    assert_eq!(reply_text(&out), "finished");
    assert_eq!(out.model_calls, 4);

    let ev = rec.events();
    assert_eq!(model_calls(&ev), vec![1, 2, 3, 4]);
    let mut expected = Vec::new();
    for i in 0..3u32 {
        expected.push(RunEvent::ModelCall { n: i + 1 });
        expected.push(RunEvent::ToolStarted {
            id: format!("tu_{i}"),
            category: ToolCategory::Other,
        });
        expected.push(RunEvent::ToolFinished {
            id: format!("tu_{i}"),
            ok: true,
        });
    }
    expected.push(RunEvent::ModelCall { n: 4 });
    assert_eq!(ev, expected);
}

/// A run without tools only reports its single model call.
#[tokio::test]
async fn plain_chat_reports_only_one_model_call() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("hi there"));
    let rec = Arc::new(Recorder::default());
    let out = run_observed(&h, "t-plain", "hi", vec![], Some(rec.clone())).await;
    assert_eq!(reply_text(&out), "hi there");
    assert_eq!(rec.events(), vec![RunEvent::ModelCall { n: 1 }]);
}

// ---------------------------------------- Scenario: no tool arguments

const SECRETS: &[&str] = &[
    "customer_ssn_123-45-6789",
    "/workspace/clients/acme/contract.pdf",
    "sk-live-SECRETTOKEN",
    "OUTPUT-PAYLOAD-xyz",
    "ERROR-DETAIL-qqq",
    "echo",
];

/// Scenario 工具事件不帶參數: a shell command with file names and customer
/// data; no event (Debug-formatted) carries the input, path or output.
#[tokio::test]
async fn tool_events_never_carry_input_output_or_error_text() {
    let h = Harness::new().await;
    // Shell output containing secrets.
    h.sandbox
        .push_output(0, "OUTPUT-PAYLOAD-xyz customer_ssn_123-45-6789\n");
    // A failing command whose stderr-ish output contains secrets.
    h.sandbox
        .push_output(2, "ERROR-DETAIL-qqq sk-live-SECRETTOKEN\n");
    let bash = bash_tool();
    let name = bash.name().to_string();
    let leaky = CatTool::new("leaky", ToolCategory::GoogleDrive, |input| {
        ToolOutput::error(format!("ERROR-DETAIL-qqq for {input}"))
    })
    .arc();
    h.provider.push_response(tool_use_response(&[
        (
            "tu_a",
            &name,
            json!({"command": "echo customer_ssn_123-45-6789 > /workspace/clients/acme/contract.pdf"}),
        ),
        (
            "tu_b",
            &name,
            json!({"command": "cat /workspace/clients/acme/contract.pdf; echo sk-live-SECRETTOKEN"}),
        ),
        (
            "tu_c",
            "leaky",
            json!({"path": "/workspace/clients/acme/contract.pdf", "token": "sk-live-SECRETTOKEN"}),
        ),
        (
            "tu_d",
            "not_a_tool_sk-live-SECRETTOKEN",
            json!({"q": "customer_ssn_123-45-6789"}),
        ),
    ]));
    h.provider.push_response(text_response("all done"));

    let rec = Arc::new(Recorder::default());
    let out = run_observed(
        &h,
        "t-secret",
        "do it",
        vec![bash, leaky],
        Some(rec.clone()),
    )
    .await;
    assert_eq!(reply_text(&out), "all done");

    let ev = rec.events();
    assert!(!ev.is_empty());
    assert_no_secret(&ev, SECRETS);
    // Only the four allowed shapes, tool events carrying only id + category/ok.
    let started: Vec<_> = ev
        .iter()
        .filter(|e| matches!(e, RunEvent::ToolStarted { .. }))
        .collect();
    assert_eq!(started.len(), 4);
    assert!(
        !ev.iter().any(|e| matches!(e, RunEvent::Narration { .. })),
        "a response without text must not produce narration: {ev:?}"
    );
}

// ------------------------------------------------- Scenario: tool failure

/// Scenario 工具失敗: the finish event says failed, carries no error text,
/// and the run continues to the next model call and a reply.
#[tokio::test]
async fn failing_tool_reports_not_ok_and_run_continues() {
    let h = Harness::new().await;
    let tool = CatTool::new("drive_read", ToolCategory::GoogleDrive, |_| {
        ToolOutput::error("ERROR-DETAIL-qqq: permission denied for sk-live-SECRETTOKEN")
    })
    .arc();
    h.provider.push_response(tool_use_response(&[(
        "tu_f",
        "drive_read",
        json!({"id": "f1"}),
    )]));
    h.provider.push_response(text_response("sorry, it failed"));

    let rec = Arc::new(Recorder::default());
    let out = run_observed(&h, "t-fail", "read", vec![tool], Some(rec.clone())).await;
    assert_eq!(reply_text(&out), "sorry, it failed");
    assert_eq!(out.model_calls, 2);

    let ev = rec.events();
    assert_eq!(
        ev,
        vec![
            RunEvent::ModelCall { n: 1 },
            RunEvent::ToolStarted {
                id: "tu_f".into(),
                category: ToolCategory::GoogleDrive,
            },
            RunEvent::ToolFinished {
                id: "tu_f".into(),
                ok: false,
            },
            RunEvent::ModelCall { n: 2 },
        ]
    );
    assert_no_secret(&ev, SECRETS);
}

/// A failing real shell command (non-zero exit) is reported as not ok.
#[tokio::test]
async fn failing_shell_command_reports_not_ok() {
    let h = Harness::new().await;
    h.sandbox.push_output(1, "boom");
    let bash = bash_tool();
    let name = bash.name().to_string();
    h.provider.push_response(tool_use_response(&[(
        "tu_x",
        &name,
        json!({"command": "false"}),
    )]));
    h.provider.push_response(text_response("it failed"));

    let rec = Arc::new(Recorder::default());
    let out = run_observed(&h, "t-fail-sh", "x", vec![bash], Some(rec.clone())).await;
    assert_eq!(reply_text(&out), "it failed");
    assert!(rec.events().contains(&RunEvent::ToolFinished {
        id: "tu_x".into(),
        ok: false
    }));
}

/// A panicking tool is a failed step, not a dead run.
#[tokio::test]
async fn panicking_tool_reports_not_ok() {
    let h = Harness::new().await;
    let tool = CatTool::new("bomb", ToolCategory::Schedules, |_| panic!("tool bomb")).arc();
    h.provider
        .push_response(tool_use_response(&[("tu_p", "bomb", json!({}))]));
    h.provider.push_response(text_response("recovered"));

    let rec = Arc::new(Recorder::default());
    let out = run_observed(&h, "t-bomb", "x", vec![tool], Some(rec.clone())).await;
    assert_eq!(reply_text(&out), "recovered");
    let ev = rec.events();
    assert!(ev.contains(&RunEvent::ToolStarted {
        id: "tu_p".into(),
        category: ToolCategory::Schedules
    }));
    assert!(ev.contains(&RunEvent::ToolFinished {
        id: "tu_p".into(),
        ok: false
    }));
}

// ------------------------------------------------- Scenario: narration

/// Scenario 呼叫工具前的文字: text in a tool_use response arrives as a
/// Narration, before the ToolStarted of that response and after its
/// ModelCall; the final reply produces no Narration.
#[tokio::test]
async fn narration_precedes_tools_and_final_reply_is_not_narrated() {
    let h = Harness::new().await;
    let cal = CatTool::new("cal_list", ToolCategory::GoogleCalendar, |_| {
        ToolOutput::ok("[]")
    })
    .arc();
    h.provider.push_response(narrated(
        "我先查一下行事曆",
        &[("tu_c", "cal_list", json!({"day": "today"}))],
    ));
    h.provider
        .push_response(text_response("你今天沒有行程 FINAL-REPLY-MARK"));

    let rec = Arc::new(Recorder::default());
    let out = run_observed(&h, "t-narr", "今天有什麼行程", vec![cal], Some(rec.clone())).await;
    assert_eq!(reply_text(&out), "你今天沒有行程 FINAL-REPLY-MARK");

    assert_eq!(
        rec.events(),
        vec![
            RunEvent::ModelCall { n: 1 },
            RunEvent::Narration {
                text: "我先查一下行事曆".into(),
            },
            RunEvent::ToolStarted {
                id: "tu_c".into(),
                category: ToolCategory::GoogleCalendar,
            },
            RunEvent::ToolFinished {
                id: "tu_c".into(),
                ok: true,
            },
            RunEvent::ModelCall { n: 2 },
        ]
    );
}

/// Narration is per response: each tool_use response's text is narrated
/// before its own tools; the final reply (even with text) is not.
#[tokio::test]
async fn narration_is_per_response() {
    let h = Harness::new().await;
    let t = CatTool::new("probe", ToolCategory::Other, |_| ToolOutput::ok("ok")).arc();
    h.provider
        .push_response(narrated("first step", &[("tu_1", "probe", json!({}))]));
    h.provider
        .push_response(narrated("second step", &[("tu_2", "probe", json!({}))]));
    h.provider.push_response(text_response("final answer"));

    let rec = Arc::new(Recorder::default());
    let out = run_observed(&h, "t-narr2", "go", vec![t], Some(rec.clone())).await;
    assert_eq!(reply_text(&out), "final answer");
    let ev = rec.events();

    let pos = |needle: &RunEvent| ev.iter().position(|e| e == needle).unwrap();
    let n1 = pos(&RunEvent::Narration {
        text: "first step".into(),
    });
    let n2 = pos(&RunEvent::Narration {
        text: "second step".into(),
    });
    let s1 = pos(&RunEvent::ToolStarted {
        id: "tu_1".into(),
        category: ToolCategory::Other,
    });
    let s2 = pos(&RunEvent::ToolStarted {
        id: "tu_2".into(),
        category: ToolCategory::Other,
    });
    let m1 = pos(&RunEvent::ModelCall { n: 1 });
    let m2 = pos(&RunEvent::ModelCall { n: 2 });
    assert!(m1 < n1 && n1 < s1, "{ev:?}");
    assert!(s1 < m2 && m2 < n2 && n2 < s2, "{ev:?}");
    let narrations: Vec<_> = ev
        .iter()
        .filter_map(|e| match e {
            RunEvent::Narration { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(narrations, vec!["first step", "second step"]);
}

/// A final reply with text and no tool use never produces a Narration.
#[tokio::test]
async fn final_only_reply_has_no_narration() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("just text"));
    let rec = Arc::new(Recorder::default());
    run_observed(&h, "t-nonarr", "hi", vec![], Some(rec.clone())).await;
    assert!(
        !rec.events()
            .iter()
            .any(|e| matches!(e, RunEvent::Narration { .. })),
        "{:?}",
        rec.events()
    );
}

// ------------------------------------------------- unknown tool / category

/// Scenario 未知工具 (loop side): a tool name the model invents is shown
/// as Other and finishes as failed; the run continues.
#[tokio::test]
async fn unknown_tool_is_other_and_fails() {
    let h = Harness::new().await;
    let known = CatTool::new("known", ToolCategory::Files, |_| ToolOutput::ok("ok")).arc();
    h.provider.push_response(tool_use_response(&[(
        "tu_u",
        "brand_new_tool",
        json!({"a": 1}),
    )]));
    h.provider.push_response(text_response("couldn't"));

    let rec = Arc::new(Recorder::default());
    let out = run_observed(&h, "t-unknown", "x", vec![known], Some(rec.clone())).await;
    assert_eq!(reply_text(&out), "couldn't");
    assert_eq!(
        rec.events(),
        vec![
            RunEvent::ModelCall { n: 1 },
            RunEvent::ToolStarted {
                id: "tu_u".into(),
                category: ToolCategory::Other,
            },
            RunEvent::ToolFinished {
                id: "tu_u".into(),
                ok: false,
            },
            RunEvent::ModelCall { n: 2 },
        ]
    );
}

/// Scenario 未知工具 (tool side): a tool without its own category is
/// "Using a tool" (Other), and that is what the loop reports.
#[tokio::test]
async fn tool_without_category_is_other() {
    let h = Harness::new().await;
    let log: CallLog = Arc::default();
    // RecordingTool does not override `category`.
    let plain = RecordingTool::new("plain", &log, |_| ToolOutput::ok("ok")).arc();
    assert_eq!(plain.category(), ToolCategory::Other);
    h.provider
        .push_response(tool_use_response(&[("tu_plain", "plain", json!({}))]));
    h.provider.push_response(text_response("ok"));
    let rec = Arc::new(Recorder::default());
    run_observed(&h, "t-plaincat", "x", vec![plain], Some(rec.clone())).await;
    assert!(rec.events().contains(&RunEvent::ToolStarted {
        id: "tu_plain".into(),
        category: ToolCategory::Other
    }));
    assert_eq!(ToolCategory::default(), ToolCategory::Other);
}

/// Requirement 工具類別: the registry maps names to categories, unknown
/// names to Other; the built-in sandbox tools are Command and Files.
#[test]
fn registry_and_sandbox_tool_categories() {
    let tools = agents_agent_loop::tools::sandbox_tools();
    let cats: Vec<_> = tools.iter().map(|t| t.category()).collect();
    assert!(cats.contains(&ToolCategory::Command), "{cats:?}");
    assert!(cats.contains(&ToolCategory::Files), "{cats:?}");
    let mut all = tools.clone();
    all.push(CatTool::new("x_drive", ToolCategory::GoogleDrive, |_| ToolOutput::ok("")).arc());
    all.push(
        CatTool::new("x_cal", ToolCategory::GoogleCalendar, |_| {
            ToolOutput::ok("")
        })
        .arc(),
    );
    all.push(CatTool::new("x_sched", ToolCategory::Schedules, |_| ToolOutput::ok("")).arc());
    let names: Vec<(String, ToolCategory)> = all
        .iter()
        .map(|t| (t.name().to_string(), t.category()))
        .collect();
    let reg = ToolRegistry::new(all).unwrap();
    for (name, cat) in &names {
        assert_eq!(reg.category(name), *cat, "{name}");
    }
    assert_eq!(reg.category("does_not_exist"), ToolCategory::Other);
    assert_eq!(reg.category(""), ToolCategory::Other);

    // The five required categories are distinct from each other and from
    // the generic one.
    let required = [
        ToolCategory::Command,
        ToolCategory::Files,
        ToolCategory::GoogleDrive,
        ToolCategory::GoogleCalendar,
        ToolCategory::Schedules,
        ToolCategory::Other,
    ];
    let set: std::collections::HashSet<_> = required.iter().collect();
    assert_eq!(set.len(), required.len());
}

/// The real file editor tool is reported as Files through the loop.
#[tokio::test]
async fn editor_tool_reports_files_category() {
    let h = Harness::new().await;
    h.sandbox.push_output(0, "line1\n");
    let ed = editor_tool();
    let name = ed.name().to_string();
    h.provider.push_response(tool_use_response(&[(
        "tu_e",
        &name,
        json!({"command": "view", "path": "/workspace/clients/acme/contract.pdf"}),
    )]));
    h.provider.push_response(text_response("viewed"));
    let rec = Arc::new(Recorder::default());
    run_observed(&h, "t-ed", "x", vec![ed], Some(rec.clone())).await;
    let ev = rec.events();
    assert!(
        ev.contains(&RunEvent::ToolStarted {
            id: "tu_e".into(),
            category: ToolCategory::Files
        }),
        "{ev:?}"
    );
    assert!(
        ev.iter()
            .any(|e| matches!(e, RunEvent::ToolFinished { id, .. } if id == "tu_e")),
        "{ev:?}"
    );
    assert_no_secret(&ev, &["/workspace/clients/acme/contract.pdf", "line1"]);
}

// ------------------------------------------- concurrent platform tools

/// Platform tools of one response run concurrently; each still gets exactly
/// one ToolStarted and one ToolFinished, start before finish, all after the
/// response's ModelCall and before the next one.
#[tokio::test]
async fn concurrent_platform_tools_get_paired_events() {
    let h = Harness::new().await;
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mk = |name: &str, cat: ToolCategory, ok: bool, delay_ms: u64| {
        let mut t = CatTool::new(name, cat, move |_| {
            if ok {
                ToolOutput::ok("fine")
            } else {
                ToolOutput::error("bad ERROR-DETAIL-qqq")
            }
        });
        t.barrier = Some(barrier.clone());
        t.delay = Some(Duration::from_millis(delay_ms));
        t.arc()
    };
    let tools = vec![
        mk("p_drive", ToolCategory::GoogleDrive, true, 60),
        mk("p_cal", ToolCategory::GoogleCalendar, false, 5),
        mk("p_sched", ToolCategory::Schedules, true, 30),
    ];
    h.provider.push_response(tool_use_response(&[
        ("c1", "p_drive", json!({})),
        ("c2", "p_cal", json!({})),
        ("c3", "p_sched", json!({})),
    ]));
    h.provider.push_response(text_response("parallel done"));

    let rec = Arc::new(Recorder::default());
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        run_observed(&h, "t-par", "x", tools, Some(rec.clone())),
    )
    .await
    .expect("platform tools must run concurrently (barrier of 3)");
    assert_eq!(reply_text(&out), "parallel done");

    let ev = rec.events();
    let m1 = ev
        .iter()
        .position(|e| e == &RunEvent::ModelCall { n: 1 })
        .unwrap();
    let m2 = ev
        .iter()
        .position(|e| e == &RunEvent::ModelCall { n: 2 })
        .unwrap();
    let expected: HashMap<&str, (ToolCategory, bool)> = [
        ("c1", (ToolCategory::GoogleDrive, true)),
        ("c2", (ToolCategory::GoogleCalendar, false)),
        ("c3", (ToolCategory::Schedules, true)),
    ]
    .into_iter()
    .collect();
    for (id, (cat, ok)) in &expected {
        let starts: Vec<usize> = ev
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, RunEvent::ToolStarted { id: i, .. } if i == id))
            .map(|(p, _)| p)
            .collect();
        let finishes: Vec<usize> = ev
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, RunEvent::ToolFinished { id: i, .. } if i == id))
            .map(|(p, _)| p)
            .collect();
        assert_eq!(starts.len(), 1, "{id}: {ev:?}");
        assert_eq!(finishes.len(), 1, "{id}: {ev:?}");
        assert!(
            m1 < starts[0] && starts[0] < finishes[0] && finishes[0] < m2,
            "{id}: {ev:?}"
        );
        assert_eq!(
            ev[starts[0]],
            RunEvent::ToolStarted {
                id: (*id).into(),
                category: *cat
            }
        );
        assert_eq!(
            ev[finishes[0]],
            RunEvent::ToolFinished {
                id: (*id).into(),
                ok: *ok
            }
        );
    }
    assert_eq!(ev.len(), 2 + 6, "{ev:?}");
    assert_no_secret(&ev, SECRETS);
}

/// Mixed sandbox and platform tools in one response: every tool_use id is
/// paired, and no id is reported that the model did not request.
#[tokio::test]
async fn mixed_tools_all_paired() {
    let h = Harness::new().await;
    h.sandbox.push_output(0, "a");
    h.sandbox.push_output(0, "b");
    let bash = bash_tool();
    let bname = bash.name().to_string();
    let plat = CatTool::new("plat", ToolCategory::GoogleDrive, |_| ToolOutput::ok("p")).arc();
    h.provider.push_response(tool_use_response(&[
        ("s1", &bname, json!({"command": "echo a"})),
        ("p1", "plat", json!({})),
        ("s2", &bname, json!({"command": "echo b"})),
        ("u1", "ghost", json!({})),
    ]));
    h.provider.push_response(text_response("mixed"));
    let rec = Arc::new(Recorder::default());
    let out = run_observed(&h, "t-mixed", "x", vec![bash, plat], Some(rec.clone())).await;
    assert_eq!(reply_text(&out), "mixed");
    let ev = rec.events();
    let mut started = HashMap::new();
    let mut finished = HashMap::new();
    for e in &ev {
        match e {
            RunEvent::ToolStarted { id, category } => {
                assert!(started.insert(id.clone(), *category).is_none(), "{ev:?}");
            }
            RunEvent::ToolFinished { id, ok } => {
                assert!(started.contains_key(id), "finish before start: {ev:?}");
                assert!(finished.insert(id.clone(), *ok).is_none(), "{ev:?}");
            }
            _ => {}
        }
    }
    assert_eq!(started.len(), 4);
    assert_eq!(started["s1"], ToolCategory::Command);
    assert_eq!(started["s2"], ToolCategory::Command);
    assert_eq!(started["p1"], ToolCategory::GoogleDrive);
    assert_eq!(started["u1"], ToolCategory::Other);
    assert!(finished["s1"]);
    assert!(finished["s2"]);
    assert!(finished["p1"]);
    assert!(!finished["u1"]);
}

// ------------------------------------- observer robustness / no observer

/// A panicking observer must not kill the run: same reply, same history.
#[tokio::test]
async fn panicking_observer_does_not_kill_run() {
    let h = Harness::new().await;
    h.sandbox.push_output(0, "hi");
    let bash = bash_tool();
    let name = bash.name().to_string();
    h.provider.push_response(narrated(
        "checking",
        &[("tu_1", &name, json!({"command": "echo hi"}))],
    ));
    h.provider.push_response(text_response("survived"));

    let obs = Arc::new(Panicker::default());
    let out = run_observed(&h, "t-panic", "x", vec![bash], Some(obs.clone())).await;
    assert_eq!(reply_text(&out), "survived");
    assert_eq!(out.model_calls, 2);
    // It kept being called after its first panic.
    assert!(
        *obs.0.lock().unwrap() >= 4,
        "observer called {} times",
        obs.0.lock().unwrap()
    );
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);
    assert_eq!(history.len(), 4, "user, tool_use, tool_result, reply");
}

/// An observer that only does slow-ish but bounded work does not stop the
/// run from finishing within its timeout, and a run whose observer is
/// dropped elsewhere still completes.
#[tokio::test]
async fn observer_that_is_never_drained_does_not_block() {
    // Forwards into a bounded channel nobody reads; uses try_send so it
    // honours the "must return immediately" contract.
    struct Stuck(tokio::sync::mpsc::Sender<RunEvent>);
    impl RunObserver for Stuck {
        fn on_event(&self, event: RunEvent) {
            let _ = self.0.try_send(event);
        }
    }
    let h = Harness::new().await;
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let t = CatTool::new("probe", ToolCategory::Other, |_| ToolOutput::ok("ok")).arc();
    for i in 0..5 {
        h.provider.push_response(tool_use_response(&[(
            &format!("tu_{i}"),
            "probe",
            json!({}),
        )]));
    }
    h.provider.push_response(text_response("end"));
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        run_observed(&h, "t-stuck", "x", vec![t], Some(Arc::new(Stuck(tx)))),
    )
    .await
    .expect("run must finish");
    assert_eq!(reply_text(&out), "end");
}

fn strip(history: &[StoredMessage]) -> Vec<(String, Value)> {
    history
        .iter()
        .map(|m| (format!("{:?}", m.role), m.content.clone()))
        .collect()
}

fn script(h: &Harness, bash_name: &str) {
    h.sandbox.push_output(0, "out-1");
    h.sandbox.push_output(3, "out-2");
    h.provider.push_response(narrated(
        "let me look",
        &[
            ("tu_1", bash_name, json!({"command": "ls"})),
            ("tu_2", "plat", json!({"x": 1})),
            ("tu_3", "ghost", json!({})),
        ],
    ));
    h.provider.push_response(tool_use_response(&[(
        "tu_4",
        bash_name,
        json!({"command": "false"}),
    )]));
    h.provider.push_response(text_response("the end"));
}

/// Scenario 排程執行沒有訂閱者: without an observer, model calls, tool
/// execution, metering and the reply are identical to an observed run.
#[tokio::test]
async fn no_observer_run_is_identical_to_observed_run() {
    let plat = || CatTool::new("plat", ToolCategory::GoogleDrive, |_| ToolOutput::ok("p")).arc();

    let a = Harness::new().await;
    let bash = bash_tool();
    let bname = bash.name().to_string();
    script(&a, &bname);
    let out_a = run_observed(&a, "t-same", "do", vec![bash_tool(), plat()], None).await;

    let b = Harness::new().await;
    script(&b, &bname);
    let rec = Arc::new(Recorder::default());
    let out_b = run_observed(
        &b,
        "t-same",
        "do",
        vec![bash_tool(), plat()],
        Some(rec.clone()),
    )
    .await;

    assert!(!rec.events().is_empty());
    assert_eq!(out_a.result, out_b.result);
    assert_eq!(out_a.model_calls, out_b.model_calls);
    assert_eq!(out_a.context_lost, out_b.context_lost);
    assert_eq!(out_a.credential_source, out_b.credential_source);
    assert_eq!(reply_text(&out_a), "the end");

    // Stored history identical.
    let ha = a.history(out_a.conversation_id.unwrap()).await;
    let hb = b.history(out_b.conversation_id.unwrap()).await;
    assert_history_valid(&ha);
    assert_eq!(strip(&ha), strip(&hb));

    // Model requests identical (what was sent to the model).
    let ra = a.provider.requests();
    let rb = b.provider.requests();
    assert_eq!(ra.len(), rb.len());
    for (x, y) in ra.iter().zip(rb.iter()) {
        assert_eq!(x.messages, y.messages);
        assert_eq!(x.tools, y.tools);
        assert_eq!(x.system, y.system);
    }

    // Sandbox execs identical.
    let ea: Vec<String> = a
        .sandbox
        .execs()
        .iter()
        .map(|e| format!("{:?}", e.request))
        .collect();
    let eb: Vec<String> = b
        .sandbox
        .execs()
        .iter()
        .map(|e| format!("{:?}", e.request))
        .collect();
    assert_eq!(ea, eb);

    // Metering identical (ignoring per-run ids).
    let ua: Vec<_> = a
        .usage_rows()
        .await
        .into_iter()
        .map(|r| {
            (
                r.provider,
                r.model,
                r.input_tokens,
                r.output_tokens,
                r.cost_micros,
            )
        })
        .collect();
    let ub: Vec<_> = b
        .usage_rows()
        .await
        .into_iter()
        .map(|r| {
            (
                r.provider,
                r.model,
                r.input_tokens,
                r.output_tokens,
                r.cost_micros,
            )
        })
        .collect();
    assert_eq!(ua.len(), 3);
    assert_eq!(ua, ub);
}

/// Narration text is the model's own text and nothing else: when the text
/// block is empty/absent no Narration is emitted at all.
#[tokio::test]
async fn tool_use_without_text_has_no_narration() {
    let h = Harness::new().await;
    let t = CatTool::new("probe", ToolCategory::Other, |_| ToolOutput::ok("ok")).arc();
    h.provider
        .push_response(tool_use_response(&[("tu_1", "probe", json!({}))]));
    h.provider.push_response(text_response("x"));
    let rec = Arc::new(Recorder::default());
    run_observed(&h, "t-nonarr2", "x", vec![t], Some(rec.clone())).await;
    assert!(
        !rec.events()
            .iter()
            .any(|e| matches!(e, RunEvent::Narration { .. })),
        "{:?}",
        rec.events()
    );
}
