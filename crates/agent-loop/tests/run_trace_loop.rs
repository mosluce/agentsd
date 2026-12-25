//! The loop's trace events (run-cost-trace tasks 3.2-3.5): `model_call`,
//! `quota_stop`, `tool` and `compaction` events written to the run's
//! [`RunTrace`], and no conversation content in any of them.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agents_agent_loop::compaction::is_summary_request;
use agents_agent_loop::testing::{FakeProvider, response, text_response, tool_use_response, usage};
use agents_agent_loop::trace::{RunEndEvent, TraceLine};
use agents_agent_loop::{
    AgentLoop, BudgetGuard, RunInput, RunOutcome, RunResult, RunTrace, TraceEvent,
};
use agents_core::AgentSpec;
use agents_core::config::{CompactionConfig, PlatformPrice, PricingEntry, ProviderKind as PK};
use agents_core::tool::ToolOutput;
use agents_model::{
    AppliedEdit, ContextEditing, CreateOutcome, MessagesRequest, MessagesResponse, ModelProvider,
    ProviderError, ProviderKind, StopReason, Usage,
};
use async_trait::async_trait;
use common::{CallLog, Harness, RecordingTool};
use serde_json::{Value, json};

fn trace_path(h: &Harness, name: &str) -> PathBuf {
    h.dir
        .path()
        .join("runs/t/a/2026-11-19")
        .join(format!("{name}.jsonl"))
}

fn traced<'a>(input: RunInput<'a>, path: &Path) -> RunInput<'a> {
    RunInput {
        trace: Some(Arc::new(RunTrace::new(path))),
        ..input
    }
}

fn events(path: &Path) -> Vec<TraceEvent> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| {
            let line: TraceLine = serde_json::from_str(l).unwrap();
            assert_eq!(line.v, 1);
            line.event
        })
        .collect()
}

fn kinds(events: &[TraceEvent]) -> Vec<&'static str> {
    events
        .iter()
        .map(|e| match e {
            TraceEvent::RunStart(_) => "run_start",
            TraceEvent::ModelCall(_) => "model_call",
            TraceEvent::Tool(_) => "tool",
            TraceEvent::QuotaStop(_) => "quota_stop",
            TraceEvent::RunEnd(_) => "run_end",
            TraceEvent::Compaction(_) => "compaction",
            TraceEvent::CompactionSkipped(_) => "compaction_skipped",
        })
        .collect()
}

fn model_calls(events: &[TraceEvent]) -> Vec<&agents_agent_loop::trace::ModelCallEvent> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceEvent::ModelCall(c) => Some(c),
            _ => None,
        })
        .collect()
}

fn tools(events: &[TraceEvent]) -> Vec<&agents_agent_loop::trace::ToolEvent> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceEvent::Tool(t) => Some(t),
            _ => None,
        })
        .collect()
}

/// What the daemon appends once the loop returns (task 4.1 writes it).
fn run_end(path: &Path, out: &RunOutcome) {
    RunTrace::new(path).event(TraceEvent::RunEnd(RunEndEvent {
        ts: chrono::Utc::now(),
        result: if out.result.is_success() {
            "reply"
        } else {
            "other"
        }
        .into(),
        model_calls: out.model_calls,
        ms: 0,
    }));
}

#[tokio::test]
async fn two_calls_and_a_tool_are_traced_in_order() {
    let h = Harness::new().await;
    let log = CallLog::default();
    let tool = RecordingTool::new("lookup", &log, |_| ToolOutput::ok("x".repeat(1500))).arc();
    let mut first = tool_use_response(&[("t1", "lookup", json!({"arg": "abc"}))]);
    first.applied_edits = vec![AppliedEdit {
        kind: "clear_tool_uses_20250919".into(),
        cleared_count: 3,
        cleared_input_tokens: 8000,
    }];
    // The first call is retried once by the provider: two attempts.
    h.provider.push(CreateOutcome {
        attempts: vec![usage(5, 0), first.usage],
        result: Ok(first),
    });
    let mut second = text_response("done");
    second.usage = Usage {
        input_tokens: 300,
        output_tokens: 20,
        cache_creation_input_tokens: 7,
        cache_read_input_tokens: 9,
    };
    h.provider.push_response(second);

    let path = trace_path(&h, "two-calls");
    let out = h
        .agent_loop()
        .run(traced(h.input("k1", "hello", vec![tool]), &path))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);

    let ev = events(&path);
    // run_start / run_end are written by the daemon, not the loop.
    assert_eq!(kinds(&ev), ["model_call", "tool", "model_call"]);
    let calls = model_calls(&ev);
    assert_eq!(calls[0].n, 1);
    assert_eq!(calls[0].retries, 1);
    assert_eq!(calls[0].attempts.len(), 2);
    assert_eq!(
        (calls[0].attempts[0].input, calls[0].attempts[1].input),
        (5, 100)
    );
    assert_eq!(calls[0].stop_reason.as_deref(), Some("tool_use"));
    assert_eq!(calls[0].error_kind, None);
    assert_eq!(calls[0].applied_edits.len(), 1);
    assert_eq!(calls[0].applied_edits[0].kind, "clear_tool_uses_20250919");
    assert_eq!(calls[0].applied_edits[0].cleared, 3);
    assert_eq!(calls[0].applied_edits[0].cleared_input_tokens, 8000);
    assert!(!calls[0].context_editing_retry);
    assert_eq!(calls[0].request.history_messages, 1);
    assert_eq!(calls[0].request.tools_count, 1);
    assert!(calls[0].request.system_bytes > 0);
    assert!(calls[0].request.tools_bytes > 0);
    assert_eq!(calls[0].request.tool_result_bytes, 0);
    assert_eq!(calls[0].request.summary_bytes, 0);
    assert!(!calls[0].request.context_editing);

    assert_eq!(calls[1].n, 2);
    assert_eq!(calls[1].retries, 0);
    assert_eq!(calls[1].attempts[0].input, 300);
    assert_eq!(calls[1].attempts[0].output, 20);
    assert_eq!(calls[1].attempts[0].cache_write, 7);
    assert_eq!(calls[1].attempts[0].cache_read, 9);
    assert_eq!(calls[1].stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(calls[1].request.history_messages, 3);
    // The second request carries the 1,500-byte tool result.
    assert!(calls[1].request.tool_result_bytes > 1500);
    assert!(calls[1].request.history_bytes > calls[1].request.tool_result_bytes);
    // The sizes are those of the request actually sent.
    let reqs = h.provider.requests();
    assert_eq!(
        calls[1].request,
        agents_agent_loop::RequestSizes::measure(&reqs[1], None)
    );

    let t = tools(&ev);
    assert_eq!(t[0].n, 1);
    assert_eq!(t[0].name, "lookup");
    assert_eq!(t[0].category, "other");
    assert!(t[0].ok);
    assert_eq!(t[0].input_excerpt, r#"{"arg":"abc"}"#);
    assert_eq!(t[0].result_bytes, 1500);
    assert!(!t[0].truncated);
}

#[tokio::test]
async fn provider_errors_are_traced_by_variant_name_only() {
    let h = Harness::new().await;
    const SECRET: &str = "PROMPT-ECHO-7f3a in the provider message";
    h.provider.push_error(
        ProviderError::Transient {
            retry_after: None,
            message: SECRET.into(),
        },
        vec![usage(10, 0), usage(10, 0), usage(10, 0)],
    );
    let path = trace_path(&h, "provider-error");
    let out = h
        .agent_loop()
        .run(traced(h.input("k-err", "hi", vec![]), &path))
        .await;
    assert!(matches!(out.result, RunResult::ProviderError(_)));
    let ev = events(&path);
    assert_eq!(kinds(&ev), ["model_call"]);
    let call = model_calls(&ev)[0];
    assert_eq!(call.error_kind.as_deref(), Some("Transient"));
    assert_eq!(call.stop_reason, None);
    assert_eq!(call.retries, 2);
    assert_eq!(call.attempts.len(), 3);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("PROMPT-ECHO"), "{text}");
}

#[tokio::test]
async fn a_context_editing_retry_is_its_own_model_call() {
    let h = Harness::new().await;
    h.provider.push_error(
        ProviderError::InvalidRequest("context_management: Extra inputs are not permitted".into()),
        vec![],
    );
    h.provider.push_response(text_response("ok"));
    let path = trace_path(&h, "ce-retry");
    let lp = h.agent_loop().with_context_editing(Some(ContextEditing {
        trigger_input_tokens: 1,
        keep_tool_uses: 1,
        clear_at_least_input_tokens: 1,
        clear_tool_inputs: false,
        keep_thinking_turns: Some(1),
    }));
    let out = lp.run(traced(h.input("k-ce", "hi", vec![]), &path)).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let ev = events(&path);
    let calls = model_calls(&ev);
    assert_eq!(calls.len(), 2);
    assert_eq!((calls[0].n, calls[1].n), (1, 2));
    assert_eq!(calls[0].error_kind.as_deref(), Some("InvalidRequest"));
    assert!(calls[0].request.context_editing);
    assert!(!calls[0].context_editing_retry);
    assert!(calls[1].context_editing_retry);
    assert!(!calls[1].request.context_editing);
    assert_eq!(calls[1].stop_reason.as_deref(), Some("end_turn"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("Extra inputs"), "{text}");
}

/// Allows the first `n` model calls, then refuses.
struct AllowFirst(Mutex<u32>);

#[async_trait]
impl BudgetGuard for AllowFirst {
    async fn allows(&self, _agent: &AgentSpec) -> bool {
        let mut left = self.0.lock().unwrap();
        let allowed = *left > 0;
        *left = left.saturating_sub(1);
        allowed
    }

    async fn recorded(&self, _agent: &AgentSpec, _cost_micros: u64) {}
}

#[tokio::test]
async fn quota_running_out_mid_run_is_traced() {
    let h = Harness::new().await;
    let log = CallLog::default();
    let tool = RecordingTool::new("lookup", &log, |_| ToolOutput::ok("r")).arc();
    h.provider
        .push_response(tool_use_response(&[("t1", "lookup", json!({}))]));
    let path = trace_path(&h, "quota");
    let lp = h
        .agent_loop()
        .with_budget(Arc::new(AllowFirst(Mutex::new(1))));
    let out = lp
        .run(traced(h.input("k-q", "hi", vec![tool]), &path))
        .await;
    assert!(matches!(out.result, RunResult::QuotaExhausted { .. }));
    let ev = events(&path);
    assert_eq!(kinds(&ev), ["model_call", "tool", "quota_stop"]);
    let TraceEvent::QuotaStop(q) = &ev[2] else {
        unreachable!()
    };
    assert_eq!(q.after_model_calls, 1);
}

#[tokio::test]
async fn unknown_failing_and_truncated_tools_are_traced_without_output() {
    let mut h = Harness::new().await;
    h.limits.tool_result_max_bytes = 1000;
    let log = CallLog::default();
    let failing = RecordingTool::new("failing", &log, |_| {
        ToolOutput::error("TOOL-ERROR-TEXT-91c2 went wrong")
    })
    .arc();
    let big = RecordingTool::new("big", &log, |_| {
        ToolOutput::ok(format!("TOOL-OUTPUT-TEXT-55aa{}", "y".repeat(5000)))
    })
    .arc();
    h.provider.push_response(tool_use_response(&[
        ("t1", "nope", json!({"arg": "u"})),
        ("t2", "failing", json!({"arg": "f"})),
        ("t3", "big", json!({"arg": "b"})),
        ("t4", "big", json!("not an object")),
    ]));
    h.provider.push_response(text_response("ok"));
    let path = trace_path(&h, "tools");
    let out = h
        .agent_loop()
        .run(traced(h.input("k-t", "hi", vec![failing, big]), &path))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);

    let ev = events(&path);
    assert_eq!(
        kinds(&ev),
        ["model_call", "tool", "tool", "tool", "tool", "model_call"]
    );
    let t = tools(&ev);
    // In block order, all requested by model call 1.
    let names: Vec<&str> = t.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["nope", "failing", "big", "big"]);
    assert!(t.iter().all(|t| t.n == 1));
    assert!(!t[0].ok && t[0].ms == 0 && !t[0].truncated);
    assert!(!t[1].ok && !t[1].truncated);
    assert_eq!(t[1].input_excerpt, r#"{"arg":"f"}"#);
    assert!(t[1].result_bytes > 0);
    assert!(t[2].ok && t[2].truncated);
    assert!(t[2].result_bytes <= 1000, "{}", t[2].result_bytes);
    assert!(!t[3].ok);
    assert_eq!(t[3].input_excerpt, r#""not an object""#);

    let text = std::fs::read_to_string(&path).unwrap();
    for needle in [
        "TOOL-ERROR-TEXT",
        "TOOL-OUTPUT-TEXT",
        "yyyyyyyy",
        "went wrong",
    ] {
        assert!(!text.contains(needle), "{needle}: {text}");
    }
}

#[tokio::test]
async fn an_untraced_run_writes_nothing() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("ok"));
    let out = h.run("k-none", "hi", vec![]).await;
    assert!(out.result.is_success());
    assert!(!h.dir.path().join("runs").exists());
}

// ================================================================ compaction

const RUN_MODEL: &str = "claude-opus-5-5";
const SUMMARY_MODEL: &str = "claude-haiku-4-5";

/// Passes every request to a [`FakeProvider`], holding summary requests
/// until the gate is opened (so the test controls when the background
/// compaction writes its event).
#[derive(Clone)]
struct Gated {
    inner: FakeProvider,
    gate: Arc<tokio::sync::Semaphore>,
    summaries: Arc<Mutex<Vec<MessagesRequest>>>,
}

impl Gated {
    fn new(inner: FakeProvider) -> Self {
        Self {
            inner,
            gate: Arc::new(tokio::sync::Semaphore::new(0)),
            summaries: Arc::default(),
        }
    }

    fn open(&self) {
        self.gate.add_permits(100);
    }
}

#[async_trait]
impl ModelProvider for Gated {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        if is_summary_request(req) {
            self.summaries.lock().unwrap().push(req.clone());
            let _permit = self.gate.acquire().await.unwrap();
        }
        self.inner.create(req).await
    }
}

fn price(model: &str) -> PricingEntry {
    PricingEntry {
        provider: PK::Anthropic,
        model: model.into(),
        input_per_mtok_micros: 1,
        output_per_mtok_micros: 1,
        cache_write_per_mtok_micros: 1,
        cache_read_per_mtok_micros: 1,
    }
}

fn compaction(model: Option<&str>) -> CompactionConfig {
    CompactionConfig {
        enabled: true,
        trigger_prompt_tokens: 60_000,
        keep_recent_runs: 1,
        max_tokens: 8_192,
        model: model.map(str::to_owned),
        price: model.map(|_| PlatformPrice {
            input_per_mtok_micros: 1,
            output_per_mtok_micros: 1,
            cache_write_per_mtok_micros: 1,
            cache_read_per_mtok_micros: 1,
        }),
        // Not about the benefit gate (compaction-summary-size D2).
        min_summarized_tokens: 0,
        ..Default::default()
    }
}

fn big_reply(text: &str) -> MessagesResponse {
    let mut r = text_response(text);
    r.usage = usage(70_000, 10);
    r
}

fn summary(text: &str) -> MessagesResponse {
    response(
        vec![json!({"type": "text", "text": text})],
        StopReason::EndTurn,
    )
}

struct CompactionCase {
    h: Harness,
    fake: FakeProvider,
    gated: Gated,
    lp: AgentLoop,
}

async fn compaction_case(summary_model: Option<&str>) -> CompactionCase {
    let mut h = Harness::new().await;
    h.agent.model = RUN_MODEL.into();
    let fake = FakeProvider::new();
    let gated = Gated::new(fake.clone());
    let lp = AgentLoop::new(
        Arc::new(gated.clone()),
        h.store.clone(),
        agents_agent_loop::Pricing::new(vec![price(RUN_MODEL)]),
        h.limits,
    )
    .with_compaction(Some(compaction(summary_model)));
    h.pricing = agents_agent_loop::Pricing::new(vec![price(RUN_MODEL)]);
    CompactionCase { h, fake, gated, lp }
}

async fn settle(lp: &AgentLoop) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        lp.wait_for_compactions(),
    )
    .await
    .expect("compactions finish");
}

#[tokio::test]
async fn compaction_events_follow_run_end_in_the_same_trace() {
    let c = compaction_case(None).await;
    c.fake.push_response(text_response("first answer"));
    c.fake.push_response(big_reply("second answer"));
    c.fake.push_response(summary("the summary"));
    let out = c.lp.run(c.h.input("k-c", "one", vec![])).await;
    assert!(out.result.is_success());

    let path = trace_path(&c.h, "compaction");
    let out =
        c.lp.run(traced(c.h.input("k-c", "two", vec![]), &path))
            .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    // The daemon writes run_end when the loop returns; the compaction is
    // still waiting for its provider call.
    run_end(&path, &out);
    c.gated.open();
    settle(&c.lp).await;
    assert_eq!(c.gated.summaries.lock().unwrap().len(), 1);

    let ev = events(&path);
    assert_eq!(kinds(&ev), ["model_call", "run_end", "compaction"]);
    let TraceEvent::Compaction(comp) = &ev[2] else {
        unreachable!()
    };
    assert_eq!(comp.model, RUN_MODEL);
    assert!(comp.ok);
    assert!(!comp.fallback);
    assert_eq!(comp.attempts.len(), 1);
    assert_eq!(comp.attempts[0].input, 100);
}

#[tokio::test]
async fn a_summary_model_fallback_is_traced_as_two_compaction_events() {
    let c = compaction_case(Some(SUMMARY_MODEL)).await;
    c.fake.push_response(text_response("first answer"));
    c.fake.push_response(big_reply("second answer"));
    // The configured summary model refuses; the run's model writes it.
    c.fake.push_response(response(vec![], StopReason::Refusal));
    c.fake.push_response(summary("the summary"));
    c.lp.run(c.h.input("k-fb", "one", vec![])).await;

    let path = trace_path(&c.h, "fallback");
    let out =
        c.lp.run(traced(c.h.input("k-fb", "two", vec![]), &path))
            .await;
    run_end(&path, &out);
    c.gated.open();
    settle(&c.lp).await;

    let ev = events(&path);
    assert_eq!(
        kinds(&ev),
        ["model_call", "run_end", "compaction", "compaction"]
    );
    let comps: Vec<_> = ev
        .iter()
        .filter_map(|e| match e {
            TraceEvent::Compaction(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(comps[0].model, SUMMARY_MODEL);
    assert!(!comps[0].ok && !comps[0].fallback);
    assert_eq!(comps[1].model, RUN_MODEL);
    assert!(comps[1].ok && comps[1].fallback);
}

// ================================================================ no content (3.5)

const IN_SYSTEM: &str = "MARK-SYSTEM-1a2b";
const IN_USER: &str = "MARK-USER-3c4d";
const IN_REPLY: &str = "MARK-REPLY-5e6f";
const IN_NARRATION: &str = "MARK-NARRATION-7a8b";
const IN_TOOL_OUTPUT: &str = "MARK-TOOL-OUTPUT-9c0d";
const IN_SUMMARY: &str = "MARK-SUMMARY-e1f2";
const IN_TOOL_INPUT: &str = "MARK-TOOL-INPUT-a3b4";

#[tokio::test]
async fn traces_hold_no_conversation_content() {
    let mut c = compaction_case(None).await;
    c.h.agent.instructions = format!("You are Alpha. {IN_SYSTEM}");
    let log = CallLog::default();
    let tool = RecordingTool::new("lookup", &log, |_| {
        ToolOutput::ok(format!("result {IN_TOOL_OUTPUT}"))
    })
    .arc();

    // Run 1: a narrated tool call, then a reply; its last prompt is long.
    let mut narrated = tool_use_response(&[("t1", "lookup", json!({ "arg": IN_TOOL_INPUT }))]);
    narrated
        .content
        .insert(0, json!({"type": "text", "text": IN_NARRATION}));
    c.fake.push_response(narrated);
    c.fake
        .push_response(big_reply(&format!("first {IN_REPLY}")));
    let first = c.h.dir.path().join("runs/first.jsonl");
    let out =
        c.lp.run(traced(
            c.h.input("k-nc", &format!("question {IN_USER}"), vec![tool.clone()]),
            &first,
        ))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    run_end(&first, &out);
    c.gated.open();
    settle(&c.lp).await;

    // Run 2: long again, compacts run 1 into a summary with a marker.
    c.fake
        .push_response(big_reply(&format!("second {IN_REPLY}")));
    c.fake
        .push_response(summary(&format!("summary {IN_SUMMARY}")));
    let second = c.h.dir.path().join("runs/second.jsonl");
    let out =
        c.lp.run(traced(
            c.h.input("k-nc", &format!("again {IN_USER}"), vec![tool.clone()]),
            &second,
        ))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    run_end(&second, &out);
    settle(&c.lp).await;

    // Run 3: the summary is sent with the request.
    c.fake
        .push_response(text_response(&format!("third {IN_REPLY}")));
    let third = c.h.dir.path().join("runs/third.jsonl");
    let out =
        c.lp.run(traced(
            c.h.input("k-nc", &format!("last {IN_USER}"), vec![tool]),
            &third,
        ))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let reqs = c.fake.requests();
    let last = serde_json::to_string(&reqs.last().unwrap().messages).unwrap();
    assert!(last.contains(IN_SUMMARY), "the summary was sent: {last}");
    let ev = events(&third);
    assert!(model_calls(&ev)[0].request.summary_bytes > 0);

    // The runs did see every marker; their traces have none, except the
    // tool argument excerpt.
    let sent: String = reqs
        .iter()
        .map(|r| {
            format!(
                "{}{}",
                serde_json::to_string(&r.system).unwrap(),
                serde_json::to_string(&r.messages).unwrap()
            )
        })
        .collect();
    for needle in [IN_SYSTEM, IN_USER, IN_NARRATION, IN_TOOL_OUTPUT, IN_SUMMARY] {
        assert!(sent.contains(needle), "{needle} never reached the model");
    }
    let mut all = String::new();
    for path in [&first, &second, &third] {
        all.push_str(&std::fs::read_to_string(path).unwrap());
    }
    assert!(all.contains("\"ev\":\"compaction\""), "{all}");
    for needle in [
        IN_SYSTEM,
        IN_USER,
        IN_REPLY,
        IN_NARRATION,
        IN_TOOL_OUTPUT,
        IN_SUMMARY,
        "You are Alpha",
        "question",
    ] {
        assert!(!all.contains(needle), "{needle} leaked into a trace: {all}");
    }
    assert!(all.contains(IN_TOOL_INPUT), "the excerpt is the exception");
    // No image data or credentials either: only the known keys appear.
    for line in all.lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        assert!(v["ev"].is_string());
    }
}
