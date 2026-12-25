//! idle-warm-compaction tasks 3.1-3.3: the loop keeps each conversation's
//! last model request and reply, and a compaction by that request's model
//! repeats it (plus the reply and the summary instructions) so that the
//! summary request reads the conversation's cached prefix. Another summary
//! model, or nothing kept, falls back to the transcript; a reply with a
//! tool call is no summary and the tool never runs.

mod common;

use std::sync::Arc;

use agents_agent_loop::compaction::{
    CACHED_SUMMARY_INSTRUCTIONS, COMPACTION_INSTRUCTIONS, is_cached_summary_request,
    is_summary_request,
};
use agents_agent_loop::testing::{
    FakeProvider, response, text_response, tool_use, tool_use_response, usage,
};
use agents_agent_loop::{AgentLoop, Pricing, RunOutcome, RunTrace};
use agents_core::RunId;
use agents_core::config::{
    CompactionConfig, PlatformPrice, PricingEntry, ProviderKind as ConfigKind,
};
use agents_core::tool::{Tool, ToolOutput};
use agents_model::{
    ContextEditing, MessagesRequest, ProviderError, ProviderKind, StopReason, wire_body,
};
use agents_store::{AgentStore, CompactionTrigger, ConversationId};
use common::{CallLog, Harness, RecordingTool};
use serde_json::{Value, json};

const EDITING: ContextEditing = ContextEditing {
    trigger_input_tokens: 60_000,
    keep_tool_uses: 5,
    clear_at_least_input_tokens: 20_000,
    clear_tool_inputs: true,
    keep_thinking_turns: None,
};

const HAIKU: &str = "claude-haiku-4-5";

/// The fake responses report 100 input tokens, so a trigger of 100 fires
/// after every run and 1,000,000 never does.
fn config(trigger: u64) -> CompactionConfig {
    CompactionConfig {
        enabled: true,
        trigger_prompt_tokens: trigger,
        keep_recent_runs: 1,
        max_tokens: 4096,
        // Not about the benefit gate (compaction-summary-size D2).
        min_summarized_tokens: 0,
        ..Default::default()
    }
}

fn pricing() -> Pricing {
    Pricing::new(vec![PricingEntry {
        provider: ConfigKind::Anthropic,
        model: common::MODEL.into(),
        input_per_mtok_micros: 3_000_000,
        output_per_mtok_micros: 15_000_000,
        cache_write_per_mtok_micros: 3_750_000,
        cache_read_per_mtok_micros: 300_000,
    }])
}

fn loop_with(h: &Harness, p: &FakeProvider, compaction: Option<CompactionConfig>) -> AgentLoop {
    AgentLoop::new(Arc::new(p.clone()), h.store.clone(), pricing(), h.limits)
        .with_context_editing(Some(EDITING))
        .with_compaction(compaction)
}

fn recording_tool(log: &CallLog) -> Arc<dyn Tool> {
    RecordingTool::new("lookup", log, |_| ToolOutput::ok("DOC-42 contents")).arc()
}

async fn run_with(
    lp: &AgentLoop,
    h: &Harness,
    key: &str,
    text: &str,
    tools: Vec<Arc<dyn Tool>>,
    trace: Option<Arc<RunTrace>>,
) -> RunOutcome {
    let mut input = h.input_with(RunId::new(), common::thread(key), text, tools);
    input.trace = trace;
    lp.run(input).await
}

async fn run(lp: &AgentLoop, h: &Harness, key: &str, text: &str) -> RunOutcome {
    let out = run_with(lp, h, key, text, vec![], None).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    out
}

async fn agent_store(h: &Harness) -> AgentStore {
    h.store
        .tenant(h.agent.tenant_id)
        .agent(h.agent.key)
        .await
        .unwrap()
}

/// A final answer with a thinking block (kept in the reply as sent).
fn thinking_reply(text: &str) -> agents_model::MessagesResponse {
    response(
        vec![
            json!({"type": "thinking", "thinking": "let me answer", "signature": "SIG-1"}),
            json!({"type": "text", "text": text}),
        ],
        StopReason::EndTurn,
    )
}

fn summary_reply(summary: &str) -> agents_model::MessagesResponse {
    let mut r = text_response(summary);
    r.usage = usage(500, 50);
    r
}

/// idle-warm-compaction 3.1: the last request of a run that ended without a
/// tool call is kept, replaced by the next run's, and removed when a run
/// starts (a failed run leaves nothing). Without compaction, nothing is
/// kept.
#[tokio::test]
async fn the_last_request_is_kept_replaced_and_removed() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, Some(config(1_000_000)));
    let log: CallLog = Arc::default();

    p.push_response(thinking_reply("a1"));
    let out = run(&lp, &h, "keep", "u1").await;
    let conversation = out.conversation_id.unwrap();
    assert_eq!(lp.kept_request(conversation), Some(p.requests()[0].clone()));

    // Run 2 calls a tool: the request of its final call replaces it.
    p.push_response(tool_use_response(&[("t1", "lookup", json!({"arg": "x"}))]));
    p.push_response(text_response("a2"));
    let out = run_with(&lp, &h, "keep", "u2", vec![recording_tool(&log)], None).await;
    assert!(out.result.is_success());
    let reqs = p.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(lp.kept_request(conversation), Some(reqs[2].clone()));

    // Run 3 fails: the kept request was removed when it started.
    p.push_error(ProviderError::Other("down".into()), vec![]);
    let out = run_with(&lp, &h, "keep", "u3", vec![], None).await;
    assert!(!out.result.is_success());
    assert_eq!(lp.kept_request(conversation), None);

    // Run 4 ends on a tool call cut off at max_tokens: its unanswered call
    // cannot be followed by a summary instruction, so nothing is kept.
    p.push_response(response(
        vec![tool_use("t2", "lookup", json!({}))],
        StopReason::MaxTokens,
    ));
    run_with(&lp, &h, "keep", "u4", vec![recording_tool(&log)], None).await;
    assert_eq!(lp.kept_request(conversation), None);

    // Other conversations are independent.
    p.push_response(text_response("b1"));
    let other = run(&lp, &h, "other", "v1").await.conversation_id.unwrap();
    assert!(lp.kept_request(other).is_some());
    assert_eq!(lp.kept_request(conversation), None);

    // Without compaction nothing is kept.
    let off = loop_with(&h, &p, None);
    p.push_response(text_response("c1"));
    let out = run(&off, &h, "off", "w1").await;
    assert_eq!(off.kept_request(out.conversation_id.unwrap()), None);
}

/// The wire body of `req` (Anthropic), as a JSON object.
fn wire(req: &MessagesRequest) -> serde_json::Map<String, Value> {
    match wire_body(ProviderKind::Anthropic, req).unwrap() {
        Value::Object(o) => o,
        other => panic!("not an object: {other}"),
    }
}

/// agent-runtime「門檻壓縮命中快取」(idle-warm-compaction 3.2): the summary
/// request is the run's last request, byte for byte, plus the reply and
/// the summary instructions; only `max_tokens` differs. The summary is
/// stored as a threshold summary and traced with its trigger (3.3).
#[tokio::test]
async fn a_threshold_summary_repeats_the_last_request_byte_for_byte() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, Some(config(100)));
    let log: CallLog = Arc::default();
    let trace_path = h.dir.path().join("runs/r2.jsonl");

    // Run 1: nothing to summarize yet (the last run is kept).
    p.push_response(text_response("a1"));
    run(&lp, &h, "cache", "u1").await;
    lp.wait_for_compactions().await;
    assert_eq!(p.request_count(), 1);

    // Run 2: a tool round, then an answer with thinking; run 1 is
    // summarized in the background.
    p.push_response(tool_use_response(&[("t1", "lookup", json!({"arg": "x"}))]));
    p.push_response(thinking_reply("a2"));
    p.push_response(summary_reply("S1"));
    let trace = Arc::new(RunTrace::new(&trace_path));
    let out = run_with(
        &lp,
        &h,
        "cache",
        "u2",
        vec![recording_tool(&log)],
        Some(trace),
    )
    .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    lp.wait_for_compactions().await;

    let reqs = p.requests();
    assert_eq!(reqs.len(), 4);
    let last = &reqs[2];
    let summary = &reqs[3];
    assert!(!is_summary_request(last));
    assert!(is_summary_request(summary) && is_cached_summary_request(summary));

    // Same model, system, tools, effort, context editing and caching; the
    // last request's messages, then the reply and the instructions.
    assert_eq!(summary.model, last.model);
    assert_eq!(summary.system, last.system);
    assert_eq!(summary.tools, last.tools);
    assert!(!summary.tools.is_empty());
    assert_eq!(summary.effort, last.effort);
    assert_eq!(summary.context_editing, Some(EDITING));
    assert!(summary.cache_prompt);
    assert_eq!(summary.max_tokens, 4096);
    let n = last.messages.len();
    assert_eq!(summary.messages.len(), n + 2);
    assert_eq!(summary.messages[..n], last.messages[..]);
    assert_eq!(
        summary.messages[n],
        json!({"role": "assistant", "content": thinking_reply("a2").content})
    );
    assert_eq!(
        summary.messages[n + 1],
        json!({"role": "user", "content": [
            {"type": "text", "text": CACHED_SUMMARY_INSTRUCTIONS}
        ]})
    );

    // On the wire: every field but max_tokens and messages is identical,
    // and the serialized messages start with the last request's, byte for
    // byte.
    let (mut a, mut b) = (wire(last), wire(summary));
    let a_messages = serde_json::to_string(&a.remove("messages").unwrap()).unwrap();
    let b_messages = serde_json::to_string(&b.remove("messages").unwrap()).unwrap();
    assert_eq!(a.remove("max_tokens"), Some(json!(h.limits.max_tokens)));
    assert_eq!(b.remove("max_tokens"), Some(json!(4096)));
    assert_eq!(
        serde_json::to_string(&a).unwrap(),
        serde_json::to_string(&b).unwrap()
    );
    assert!(a.contains_key("cache_control") && a.contains_key("context_management"));
    let prefix = a_messages.strip_suffix(']').unwrap();
    assert!(b_messages.starts_with(prefix), "{b_messages}");
    assert!(b_messages[prefix.len()..].starts_with(",{"));

    // The summary tool was offered but nothing ran besides run 2's call.
    assert_eq!(log.lock().unwrap().len(), 1);

    let conversation = out.conversation_id.unwrap();
    let record = agent_store(&h)
        .await
        .latest_usable_compaction(conversation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.block, json!({"type": "text", "text": "S1"}));
    assert_eq!(record.through_seq, 2);
    assert_eq!(record.trigger, CompactionTrigger::Threshold);
    assert_eq!(record.prefix_read_at, None);
    // The compaction took the kept request.
    assert_eq!(lp.kept_request(conversation), None);

    // The trace's compaction event names its trigger.
    let lines = std::fs::read_to_string(&trace_path).unwrap();
    let events: Vec<Value> = lines
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|v: &Value| v["ev"] == "compaction")
        .collect();
    assert_eq!(events.len(), 1, "{lines}");
    assert_eq!(events[0]["trigger"], "threshold");
    assert_eq!(events[0]["ok"], true);
    assert!(!lines.contains("S1"), "no summary text in the trace");
    assert!(!lines.contains("平台指示"), "no instructions in the trace");

    // The next run starts with the summary.
    p.push_response(text_response("a3"));
    p.push_response(summary_reply("S2"));
    run(&lp, &h, "cache", "u3").await;
    lp.wait_for_compactions().await;
    let reqs = p.requests();
    let turn = &reqs[4];
    let first = turn.messages[0]["content"][0]["text"].as_str().unwrap();
    assert_eq!(first, "[先前對話摘要]\nS1");
    // And its own compaction repeats that request.
    assert!(is_cached_summary_request(&reqs[5]));
    assert_eq!(reqs[5].messages[..turn.messages.len()], turn.messages[..]);
}

/// idle-warm-compaction 3.2: a separately configured summary model cannot
/// read the run model's cache, so it gets the transcript.
#[tokio::test]
async fn another_summary_model_gets_the_transcript() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let cfg = CompactionConfig {
        model: Some(HAIKU.into()),
        price: Some(PlatformPrice {
            input_per_mtok_micros: 1_000_000,
            output_per_mtok_micros: 5_000_000,
            cache_write_per_mtok_micros: 1_250_000,
            cache_read_per_mtok_micros: 100_000,
        }),
        ..config(100)
    };
    let lp = loop_with(&h, &p, Some(cfg));
    p.push_response(text_response("a1"));
    run(&lp, &h, "haiku", "u1").await;
    lp.wait_for_compactions().await;
    p.push_response(text_response("a2"));
    p.push_response(summary_reply("S"));
    let out = run(&lp, &h, "haiku", "u2").await;
    lp.wait_for_compactions().await;

    let reqs = p.requests();
    assert_eq!(reqs.len(), 3);
    let summary = &reqs[2];
    assert_eq!(summary.model, HAIKU);
    assert!(is_summary_request(summary) && !is_cached_summary_request(summary));
    assert_eq!(
        summary.system,
        vec![json!({"type": "text", "text": COMPACTION_INSTRUCTIONS})]
    );
    assert!(summary.tools.is_empty());
    assert_eq!(summary.context_editing, None);
    assert!(!summary.cache_prompt);
    assert_eq!(summary.messages.len(), 1);
    let record = agent_store(&h)
        .await
        .latest_usable_compaction(out.conversation_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.model, HAIKU);
}

/// agent-runtime「摘要請求要求使用工具」(idle-warm-compaction 3.2): a
/// summary reply that calls a tool is no summary: nothing is stored, the
/// tool never runs, and the next run sends the full history.
#[tokio::test]
async fn a_summary_reply_with_a_tool_call_is_no_summary() {
    let replies = [
        // The model stopped to call the tool.
        response(
            vec![
                json!({"type": "text", "text": "let me look"}),
                tool_use("s1", "lookup", json!({"arg": "y"})),
            ],
            StopReason::ToolUse,
        ),
        // A tool call in an end_turn reply is not a summary either.
        response(
            vec![
                json!({"type": "text", "text": "SUMMARY"}),
                tool_use("s2", "lookup", json!({"arg": "z"})),
            ],
            StopReason::EndTurn,
        ),
    ];
    for (i, reply) in replies.into_iter().enumerate() {
        let h = Harness::new().await;
        let p = FakeProvider::new();
        let lp = loop_with(&h, &p, Some(config(100)));
        let log: CallLog = Arc::default();
        let key = format!("tool-{i}");
        p.push_response(text_response("a1"));
        run_with(&lp, &h, &key, "u1", vec![recording_tool(&log)], None).await;
        lp.wait_for_compactions().await;
        p.push_response(text_response("a2"));
        p.push_response(reply);
        let out = run_with(&lp, &h, &key, "u2", vec![recording_tool(&log)], None).await;
        assert!(out.result.is_success());
        lp.wait_for_compactions().await;

        let reqs = p.requests();
        assert_eq!(reqs.len(), 3, "case {i}");
        assert!(is_cached_summary_request(&reqs[2]));
        assert!(!reqs[2].tools.is_empty(), "the run's tools were offered");
        assert!(log.lock().unwrap().is_empty(), "case {i}: no tool ran");
        let conversation: ConversationId = out.conversation_id.unwrap();
        assert!(
            agent_store(&h)
                .await
                .latest_usable_compaction(conversation)
                .await
                .unwrap()
                .is_none(),
            "case {i}: no summary stored"
        );
        // The stored history has only the runs' messages.
        assert_eq!(h.history(conversation).await.len(), 4, "case {i}");

        // The next run sends the full history.
        p.push_response(text_response("a3"));
        let lp = loop_with(&h, &p, Some(config(1_000_000)));
        run(&lp, &h, &key, "u3").await;
        let turn = p.requests().pop().unwrap();
        assert!(
            !serde_json::to_string(&turn.messages)
                .unwrap()
                .contains("先前對話摘要")
        );
        assert!(
            serde_json::to_string(&turn.messages)
                .unwrap()
                .contains("u1")
        );
    }
}
