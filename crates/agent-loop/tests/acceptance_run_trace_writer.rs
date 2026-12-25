//! Blind acceptance tests for run-trace writer behaviour.

use agents_agent_loop::trace::{
    CompactionEvent, INPUT_EXCERPT_CHARS, ModelCallEvent, RequestSizes, RunEndEvent, RunTrace,
    ToolEvent, TraceEvent, TraceLine, TraceUsage, input_excerpt,
};
use chrono::Utc;
use serde_json::json;

fn run_end() -> TraceEvent {
    TraceEvent::RunEnd(RunEndEvent {
        ts: Utc::now(),
        result: "reply".into(),
        model_calls: 1,
        ms: 5,
    })
}

fn model_call(n: u32) -> TraceEvent {
    TraceEvent::ModelCall(ModelCallEvent {
        n,
        ts: Utc::now(),
        ms: 1,
        request: RequestSizes::default(),
        attempts: vec![TraceUsage::default()],
        retries: 0,
        stop_reason: None,
        error_kind: None,
        applied_edits: vec![],
        context_editing_retry: false,
    })
}

fn tool() -> TraceEvent {
    TraceEvent::Tool(ToolEvent {
        n: 1,
        name: "bash".into(),
        category: "command".into(),
        ms: 1,
        ok: true,
        input_excerpt: "x".into(),
        result_bytes: 1,
        truncated: false,
    })
}

#[test]
fn events_are_written_in_order_one_per_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs/t/a/2026-11-19/r.jsonl");
    let t = RunTrace::new(&path);
    t.event(model_call(1));
    t.event(tool());
    t.event(model_call(2));
    t.event(run_end());
    t.event(TraceEvent::Compaction(CompactionEvent {
        ts: Utc::now(),
        ms: 1,
        model: "m".into(),
        attempts: vec![],
        ok: true,
        fallback: false,
        trigger: "threshold".into(),
        summary_chars: Some(10),
        summarized_tokens_est: Some(20_000),
    }));
    let text = std::fs::read_to_string(&path).unwrap();
    let evs: Vec<String> = text
        .lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            assert_eq!(v["v"], 1);
            let _: TraceLine = serde_json::from_str(l).unwrap();
            v["ev"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        evs,
        ["model_call", "tool", "model_call", "run_end", "compaction"]
    );
}

#[cfg(unix)]
#[test]
fn permissions_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs/t/a/2026-11-19/r.jsonl");
    RunTrace::new(&path).event(run_end());
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    for up in 1..=4 {
        let d = path.ancestors().nth(up).unwrap();
        assert_eq!(mode(d), 0o700, "{}", d.display());
    }
}

#[cfg(unix)]
#[test]
fn unwritable_dir_does_not_panic_and_drops_events() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let ro = dir.path().join("ro");
    std::fs::create_dir(&ro).unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
    let path = ro.join("sub/r.jsonl");
    let t = RunTrace::new(&path);
    for _ in 0..3 {
        t.event(run_end());
    }
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Running as root would make the dir writable; only assert when it failed.
    if !path.exists() {
        t.event(run_end());
        assert!(!path.exists(), "events must stay dropped after a failure");
    }
}

#[test]
fn file_as_parent_dir_does_not_panic() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "x").unwrap();
    let t = RunTrace::new(blocker.join("r.jsonl"));
    t.event(run_end());
    t.event(run_end());
}

#[test]
fn excerpt_limits_to_200_chars_without_splitting_multibyte() {
    let long = "指".repeat(500);
    let e = input_excerpt(&json!({ "command": long }));
    assert_eq!(e.chars().count(), INPUT_EXCERPT_CHARS);
    assert_eq!(INPUT_EXCERPT_CHARS, 200);
    assert!(e.starts_with("{\"command\":\"指"));
    let ascii = input_excerpt(&json!({ "command": "a".repeat(500) }));
    assert_eq!(ascii.chars().count(), 200);
    let short = input_excerpt(&json!({"a": 1}));
    assert_eq!(short, "{\"a\":1}");
    let emoji = input_excerpt(&json!("😀".repeat(300)));
    assert_eq!(emoji.chars().count(), 200);
}
