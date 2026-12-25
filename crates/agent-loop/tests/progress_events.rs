//! discord-progress-feedback tasks 1.2 / 1.3: the loop reports its progress
//! to the run's observer (design D1) without ever leaking tool input, output
//! or error text, and without being slowed down or broken by the observer.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::testing::{response, text_response, tool_use, tool_use_response};
use agents_agent_loop::tools::BashTool;
use agents_agent_loop::{RunEvent, RunObserver, RunOutcome, RunResult};
use agents_core::sandbox::SandboxError;
use agents_core::tool::{Tool, ToolCategory, ToolOutput};
use agents_model::StopReason;
use common::*;
use serde_json::json;

/// Records every event with the time it arrived.
#[derive(Default)]
struct Recorder(Mutex<Vec<(Instant, RunEvent)>>);

impl RunObserver for Recorder {
    fn on_event(&self, event: RunEvent) {
        self.0.lock().unwrap().push((Instant::now(), event));
    }
}

impl Recorder {
    fn events(&self) -> Vec<RunEvent> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, e)| e.clone())
            .collect()
    }

    fn timed(&self) -> Vec<(Instant, RunEvent)> {
        self.0.lock().unwrap().clone()
    }
}

/// An observer that panics on every event.
struct Panicker;

impl RunObserver for Panicker {
    fn on_event(&self, _event: RunEvent) {
        panic!("observer bug");
    }
}

async fn run_observed(
    h: &Harness,
    tools: Vec<Arc<dyn Tool>>,
    observer: Option<Arc<dyn RunObserver>>,
) -> RunOutcome {
    let mut input = h.input("p1", "do it", tools);
    input.observer = observer;
    h.agent_loop().run(input).await
}

fn started(id: &str, category: ToolCategory) -> RunEvent {
    RunEvent::ToolStarted {
        id: id.into(),
        category,
    }
}

fn finished(id: &str, ok: bool) -> RunEvent {
    RunEvent::ToolFinished { id: id.into(), ok }
}

fn reply(text: &str) -> RunResult {
    RunResult::Reply {
        text: text.into(),
        incomplete: false,
    }
}

#[tokio::test]
async fn model_bash_model_sequence_without_tool_input_or_output() {
    let h = Harness::new().await;
    h.provider.push_response(tool_use_response(&[(
        "tu_1",
        "bash",
        json!({"command": "echo SECRET_INPUT_7f3"}),
    )]));
    h.sandbox.push_output(0, "SECRET_OUTPUT_9c1\n");
    h.provider.push_response(text_response("All done."));
    let rec = Arc::new(Recorder::default());

    let out = run_observed(&h, vec![Arc::new(BashTool)], Some(rec.clone())).await;

    assert_eq!(out.result, reply("All done."));
    let events = rec.events();
    assert_eq!(
        events,
        [
            RunEvent::ModelCall { n: 1 },
            started("tu_1", ToolCategory::Command),
            finished("tu_1", true),
            RunEvent::ModelCall { n: 2 },
        ]
    );
    let dump = format!("{events:?}");
    for leak in ["SECRET_INPUT_7f3", "echo", "SECRET_OUTPUT_9c1", "command"] {
        assert!(!dump.contains(leak), "{leak} leaked into {dump}");
    }
}

#[tokio::test]
async fn failing_unknown_and_invalid_calls_finish_not_ok_and_the_run_continues() {
    let h = Harness::new().await;
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let failing = RecordingTool::new("lookup", &calls, |_| {
        ToolOutput::error("SECRET_ERROR_TEXT: lookup failed")
    })
    .arc();
    h.provider.push_response(response(
        vec![
            tool_use("tu_a", "lookup", json!({"arg": "SECRET_ARG_1"})),
            tool_use("tu_b", "no_such_tool", json!({"arg": "SECRET_ARG_2"})),
            tool_use("tu_c", "lookup", json!("SECRET_NOT_AN_OBJECT")),
        ],
        StopReason::ToolUse,
    ));
    h.provider.push_response(text_response("Sorry, it failed."));
    let rec = Arc::new(Recorder::default());

    let out = run_observed(&h, vec![failing], Some(rec.clone())).await;

    assert_eq!(out.result, reply("Sorry, it failed."));
    assert_eq!(out.model_calls, 2);
    let events = rec.events();
    assert_eq!(events.first(), Some(&RunEvent::ModelCall { n: 1 }));
    assert_eq!(events.last(), Some(&RunEvent::ModelCall { n: 2 }));
    for (id, category) in [
        ("tu_a", ToolCategory::Other),
        ("tu_b", ToolCategory::Other),
        ("tu_c", ToolCategory::Other),
    ] {
        let s = events
            .iter()
            .position(|e| *e == started(id, category))
            .unwrap_or_else(|| panic!("{id} started in {events:?}"));
        let f = events
            .iter()
            .position(|e| *e == finished(id, false))
            .unwrap_or_else(|| panic!("{id} finished not ok in {events:?}"));
        assert!(s < f, "{id}: {events:?}");
    }
    assert_eq!(events.len(), 2 + 3 * 2, "{events:?}");
    let dump = format!("{events:?}");
    for leak in ["SECRET", "lookup", "no_such_tool"] {
        assert!(!dump.contains(leak), "{leak} leaked into {dump}");
    }
}

#[tokio::test]
async fn invalid_input_to_a_known_tool_keeps_its_category() {
    let h = Harness::new().await;
    h.provider.push_response(tool_use_response(&[(
        "tu_1",
        "bash",
        json!("SECRET_NOT_AN_OBJECT"),
    )]));
    h.provider.push_response(text_response("ok"));
    let rec = Arc::new(Recorder::default());

    let out = run_observed(&h, vec![Arc::new(BashTool)], Some(rec.clone())).await;

    assert_eq!(out.result, reply("ok"));
    assert_eq!(
        rec.events(),
        [
            RunEvent::ModelCall { n: 1 },
            started("tu_1", ToolCategory::Command),
            finished("tu_1", false),
            RunEvent::ModelCall { n: 2 },
        ]
    );
}

#[tokio::test]
async fn narration_is_sent_before_the_tools_and_not_for_the_final_reply() {
    let h = Harness::new().await;
    h.provider.push_response(response(
        vec![
            json!({"type": "text", "text": "  Let me check the calendar first.\n"}),
            tool_use("tu_1", "bash", json!({"command": "date"})),
        ],
        StopReason::ToolUse,
    ));
    h.sandbox.push_output(0, "today\n");
    // A tool-use response without text sends no narration.
    h.provider.push_response(tool_use_response(&[(
        "tu_2",
        "bash",
        json!({"command": "true"}),
    )]));
    h.sandbox.push_output(0, "");
    h.provider.push_response(text_response("It is today."));
    let rec = Arc::new(Recorder::default());

    let out = run_observed(&h, vec![Arc::new(BashTool)], Some(rec.clone())).await;

    assert_eq!(out.result, reply("It is today."));
    assert_eq!(
        rec.events(),
        [
            RunEvent::ModelCall { n: 1 },
            RunEvent::Narration {
                text: "Let me check the calendar first.".into()
            },
            started("tu_1", ToolCategory::Command),
            finished("tu_1", true),
            RunEvent::ModelCall { n: 2 },
            started("tu_2", ToolCategory::Command),
            finished("tu_2", true),
            RunEvent::ModelCall { n: 3 },
        ]
    );
}

#[tokio::test]
async fn calls_skipped_after_a_sandbox_failure_finish_not_ok() {
    let h = Harness::new().await;
    h.sandbox
        .fail_next_start(SandboxError::Unavailable("docker down".into()));
    h.provider.push_response(tool_use_response(&[
        ("tu_1", "bash", json!({"command": "ls"})),
        ("tu_2", "bash", json!({"command": "pwd"})),
    ]));
    let rec = Arc::new(Recorder::default());

    let out = run_observed(&h, vec![Arc::new(BashTool)], Some(rec.clone())).await;

    assert!(
        matches!(out.result, RunResult::SandboxUnavailable(_)),
        "{:?}",
        out.result
    );
    assert_eq!(
        rec.events(),
        [
            RunEvent::ModelCall { n: 1 },
            started("tu_1", ToolCategory::Command),
            finished("tu_1", false),
            started("tu_2", ToolCategory::Command),
            finished("tu_2", false),
        ]
    );
}

#[tokio::test]
async fn concurrent_platform_tools_may_overlap() {
    let h = Harness::new().await;
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    // Both tools wait on a two-party barrier, so both must be running at
    // the same time: both starts come before either finish.
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut a = RecordingTool::new("tool_a", &calls, |_| ToolOutput::ok("a"));
    a.barrier = Some(barrier.clone());
    let mut b = RecordingTool::new("tool_b", &calls, |_| ToolOutput::ok("b"));
    b.barrier = Some(barrier);
    h.provider.push_response(tool_use_response(&[
        ("tu_a", "tool_a", json!({})),
        ("tu_b", "tool_b", json!({})),
    ]));
    h.provider.push_response(text_response("both"));
    let rec = Arc::new(Recorder::default());

    let out = run_observed(&h, vec![a.arc(), b.arc()], Some(rec.clone())).await;

    assert_eq!(out.result, reply("both"));
    let events = rec.events();
    assert_eq!(events.len(), 6, "{events:?}");
    let tool_events = &events[1..5];
    assert!(
        tool_events[..2]
            .iter()
            .all(|e| matches!(e, RunEvent::ToolStarted { .. })),
        "{events:?}"
    );
    assert!(tool_events.contains(&finished("tu_a", true)));
    assert!(tool_events.contains(&finished("tu_b", true)));
}

#[tokio::test]
async fn events_arrive_live_and_the_observer_does_not_slow_the_run() {
    const DELAY: Duration = Duration::from_millis(300);
    let script = |h: &Harness| {
        h.provider
            .push_response(tool_use_response(&[("tu_1", "slow", json!({}))]));
        h.provider.push_response(text_response("done"));
    };
    let slow = |calls: &CallLog| {
        let mut t = RecordingTool::new("slow", calls, |_| ToolOutput::ok("ok"));
        t.delay = Some(DELAY);
        t.arc()
    };

    let h = Harness::new().await;
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    script(&h);
    let begin = Instant::now();
    let plain = run_observed(&h, vec![slow(&calls)], None).await;
    let plain_took = begin.elapsed();

    let h = Harness::new().await;
    script(&h);
    let rec = Arc::new(Recorder::default());
    let begin = Instant::now();
    let observed = run_observed(&h, vec![slow(&calls)], Some(rec.clone())).await;
    let observed_took = begin.elapsed();

    assert_eq!(plain.result, observed.result);
    // Events are delivered while the run is going on, not afterwards: the
    // tool's start is reported a full tool delay before its finish.
    let timed = rec.timed();
    let at = |e: &RunEvent| timed.iter().find(|(_, x)| x == e).unwrap().0;
    let start = at(&started("tu_1", ToolCategory::Other));
    let finish = at(&finished("tu_1", true));
    assert!(finish.duration_since(start) >= DELAY, "{timed:?}");
    assert!(start.duration_since(begin) < DELAY, "{timed:?}");
    // The observer adds no waiting of its own.
    assert!(
        observed_took < plain_took + DELAY,
        "observed {observed_took:?} vs plain {plain_took:?}"
    );
}

#[tokio::test]
async fn a_panicking_observer_does_not_break_the_run() {
    let h = Harness::new().await;
    h.provider.push_response(tool_use_response(&[(
        "tu_1",
        "bash",
        json!({"command": "ls"}),
    )]));
    h.sandbox.push_output(0, "file\n");
    h.provider.push_response(text_response("Listed."));

    let out = run_observed(&h, vec![Arc::new(BashTool)], Some(Arc::new(Panicker))).await;

    assert_eq!(out.result, reply("Listed."));
    assert_eq!(out.model_calls, 2);
    assert_eq!(h.sandbox.execs().len(), 1);
}

#[tokio::test]
async fn without_an_observer_the_run_is_identical() {
    let script = |h: &Harness| {
        h.provider.push_response(response(
            vec![
                json!({"type": "text", "text": "Checking."}),
                tool_use("tu_1", "bash", json!({"command": "ls"})),
            ],
            StopReason::ToolUse,
        ));
        h.sandbox.push_output(0, "a\nb\n");
        h.provider.push_response(text_response("Two files."));
    };

    let plain_h = Harness::new().await;
    script(&plain_h);
    let plain = run_observed(&plain_h, vec![Arc::new(BashTool)], None).await;

    let obs_h = Harness::new().await;
    script(&obs_h);
    let rec = Arc::new(Recorder::default());
    let observed = run_observed(&obs_h, vec![Arc::new(BashTool)], Some(rec.clone())).await;

    assert!(!rec.events().is_empty());
    assert_eq!(plain.result, observed.result);
    assert_eq!(plain.model_calls, observed.model_calls);
    assert_eq!(plain.context_lost, observed.context_lost);
    let messages = |h: &Harness| -> Vec<_> {
        h.provider
            .requests()
            .into_iter()
            .map(|r| r.messages)
            .collect()
    };
    // The two runs may straddle a second boundary, so the per-turn
    // `current time` context line is masked before comparing.
    assert_eq!(
        mask_time(format!("{:?}", messages(&plain_h))),
        mask_time(format!("{:?}", messages(&obs_h)))
    );
    let plain_history = plain_h.history(plain.conversation_id.unwrap()).await;
    let obs_history = obs_h.history(observed.conversation_id.unwrap()).await;
    let contents = |hist: &[agents_store::StoredMessage]| -> Vec<_> {
        hist.iter().map(|m| (m.role, m.content.clone())).collect()
    };
    assert_eq!(
        mask_time(format!("{:?}", contents(&plain_history))),
        mask_time(format!("{:?}", contents(&obs_history)))
    );
}

/// Replaces every `current time: <ts>` value with a fixed marker.
fn mask_time(s: String) -> String {
    const KEY: &str = "current time: ";
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(i) = rest.find(KEY) {
        out.push_str(&rest[..i + KEY.len()]);
        rest = &rest[i + KEY.len()..];
        let end = rest.find([';', '"', '\\']).unwrap_or(rest.len());
        out.push_str("<time>");
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}
