//! compaction-clear-kept-tool-results tasks 2.3 and 3.1: a compaction
//! records the kept range (the last message it loaded) and the configured
//! length on the summary; the requests using that summary cut longer tool
//! results in the range, with one fixed shape for every request (so the
//! cached prefix stays warm). Off, nothing is recorded; a changed length
//! only applies to later summaries; idle summaries record the range too.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agents_agent_loop::compaction::{KEPT_TOOL_RESULT_CUT_NOTE, is_summary_request};
use agents_agent_loop::testing::{FakeProvider, response, text_response, tool_use_response, usage};
use agents_agent_loop::{AgentLoop, Pricing, RunOutcome};
use agents_core::RunId;
use agents_core::config::{CompactionConfig, PricingEntry, ProviderKind as ConfigKind};
use agents_core::tool::{Tool, ToolOutput};
use agents_model::{
    CreateOutcome, MessagesRequest, MessagesResponse, ModelProvider, ProviderKind, StopReason,
};
use agents_store::{
    AgentStore, CompactionRecord, CompactionTrigger, ConversationId, KeptToolResults,
};
use async_trait::async_trait;
use common::{CallLog, Harness, RecordingTool};
use serde_json::{Value, json};

/// Characters of the lookup tool's result.
const BIG: usize = 10_000;

/// The fake responses report 100 input tokens, so a trigger of 100 fires
/// after every run and 1,000,000 never does. One run is kept.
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

fn loop_with(h: &Harness, p: &FakeProvider, compaction: CompactionConfig) -> AgentLoop {
    AgentLoop::new(Arc::new(p.clone()), h.store.clone(), pricing(), h.limits)
        .with_compaction(Some(compaction))
}

/// A tool whose result is `BIG` characters of `fill`.
fn lookup(log: &CallLog, fill: char) -> Arc<dyn Tool> {
    RecordingTool::new("lookup", log, move |_| {
        ToolOutput::ok(fill.to_string().repeat(BIG))
    })
    .arc()
}

async fn run(
    lp: &AgentLoop,
    h: &Harness,
    key: &str,
    text: &str,
    tools: Vec<Arc<dyn Tool>>,
) -> RunOutcome {
    let out = lp
        .run(h.input_with(RunId::new(), common::thread(key), text, tools))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    out
}

fn summary_reply(summary: &str) -> MessagesResponse {
    let mut r = text_response(summary);
    r.usage = usage(500, 50);
    r
}

/// A final answer whose call had a prompt of `prompt` tokens.
fn answer(text: &str, prompt: u64) -> MessagesResponse {
    let mut r = response(
        vec![json!({"type": "text", "text": text})],
        StopReason::EndTurn,
    );
    r.usage = usage(prompt, 10);
    r
}

async fn agent_store(h: &Harness) -> AgentStore {
    h.store
        .tenant(h.agent.tenant_id)
        .agent(h.agent.key)
        .await
        .unwrap()
}

async fn latest(h: &Harness, conversation: ConversationId) -> CompactionRecord {
    agent_store(h)
        .await
        .latest_usable_compaction(conversation)
        .await
        .unwrap()
        .unwrap()
}

/// The `content` of the tool result for `tool_use_id` in `req`.
fn result_content(req: &MessagesRequest, tool_use_id: &str) -> Value {
    req.messages
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == tool_use_id)
        .map(|b| b["content"].clone())
        .unwrap_or_else(|| panic!("no result for {tool_use_id}: {:?}", req.messages))
}

/// The text of a tool result `content` (a string or text blocks).
fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
        other => panic!("unexpected content {other}"),
    }
}

/// Run 1 (text only), then run 2 that calls the lookup tool (result `BIG`
/// characters of `x`) and is followed by a threshold compaction of run 1.
async fn compacted_after_a_big_result(
    lp: &AgentLoop,
    h: &Harness,
    p: &FakeProvider,
    key: &str,
) -> ConversationId {
    let log = CallLog::default();
    p.push_response(text_response("a1"));
    let out = run(lp, h, key, "u1", vec![]).await;
    lp.wait_for_compactions().await;
    p.push_response(tool_use_response(&[("t1", "lookup", json!({"q": "big"}))]));
    p.push_response(text_response("a2"));
    p.push_response(summary_reply("S1"));
    run(lp, h, key, "u2", vec![lookup(&log, 'x')]).await;
    lp.wait_for_compactions().await;
    assert_eq!(log.lock().unwrap().len(), 1);
    out.conversation_id.unwrap()
}

/// agent-runtime「門檻壓縮後截斷大型工具結果」「同一份摘要的請求形狀一致」
/// (2.3, 3.1): the threshold compaction records the kept range up to the
/// last stored message; the next runs send the tool result cut to the
/// recorded length, with the same bytes each time, and the stored history
/// is unchanged.
#[tokio::test]
async fn a_threshold_summary_cuts_the_kept_tool_results() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, config(100));
    let conversation = compacted_after_a_big_result(&lp, &h, &p, "t").await;

    let history = h.history(conversation).await;
    let record = latest(&h, conversation).await;
    assert_eq!(record.trigger, CompactionTrigger::Threshold);
    assert_eq!(record.through_seq, 2, "run 1 is summarized");
    assert_eq!(
        record.kept_tool_results,
        Some(KeptToolResults {
            kept_through_seq: history.last().unwrap().seq,
            max_chars: 2_000,
        })
    );

    // Two more runs, below the trigger, both start from that summary.
    let lp = loop_with(&h, &p, config(1_000_000));
    let log = CallLog::default();
    for (text, answer) in [("u3", "a3"), ("u4", "a4")] {
        p.push_response(tool_use_response(&[(
            if text == "u3" { "t3" } else { "t4" },
            "lookup",
            json!({}),
        )]));
        p.push_response(text_response(answer));
        run(&lp, &h, "t", text, vec![lookup(&log, 'z')]).await;
    }
    let reqs: Vec<MessagesRequest> = p
        .requests()
        .into_iter()
        .filter(|r| !is_summary_request(r))
        .collect();
    // Requests 0-2: runs 1 and 2; 3-4: run 3; 5-6: run 4.
    let run3 = &reqs[3];
    let cut = result_text(&result_content(run3, "t1"));
    assert_eq!(
        cut,
        format!("{}{KEPT_TOOL_RESULT_CUT_NOTE}", "x".repeat(2_000))
    );
    // The tool call stays, so the model can call the tool again.
    assert!(
        serde_json::to_string(&run3.messages)
            .unwrap()
            .contains("\"q\":\"big\"")
    );

    // 截斷後的新訊息不受影響: run 3's own result is sent whole in run 4.
    let run4 = &reqs[5];
    assert_eq!(result_text(&result_content(run4, "t3")), "z".repeat(BIG));
    // The kept part is byte for byte the same in both runs' first calls
    // (run 3's first request is a prefix of run 4's first request).
    let a = serde_json::to_string(&run3.messages[..run3.messages.len() - 1]).unwrap();
    let b = serde_json::to_string(&run4.messages[..run3.messages.len() - 1]).unwrap();
    assert_eq!(a, b);

    // 保存的歷史不變.
    let stored = h.history(conversation).await;
    let whole = stored
        .iter()
        .flat_map(|m| m.content.as_array().cloned().unwrap_or_default())
        .find(|b| b["tool_use_id"] == "t1")
        .unwrap();
    assert_eq!(result_text(&whole["content"]), "x".repeat(BIG));
    for m in &stored {
        assert!(
            !m.content.to_string().contains(KEPT_TOOL_RESULT_CUT_NOTE),
            "{m:?}"
        );
    }
}

/// agent-runtime「營運者關閉截斷」: new summaries record nothing and the
/// kept results are sent whole.
#[tokio::test]
async fn with_the_setting_off_nothing_is_recorded_or_cut() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let off = CompactionConfig {
        clear_kept_tool_results: false,
        ..config(100)
    };
    let lp = loop_with(&h, &p, off.clone());
    let conversation = compacted_after_a_big_result(&lp, &h, &p, "off").await;
    assert_eq!(latest(&h, conversation).await.kept_tool_results, None);

    let lp = loop_with(
        &h,
        &p,
        CompactionConfig {
            trigger_prompt_tokens: 1_000_000,
            ..off
        },
    );
    p.push_response(text_response("a3"));
    run(&lp, &h, "off", "u3", vec![]).await;
    let last = p.requests().pop().unwrap();
    assert_eq!(result_text(&result_content(&last, "t1")), "x".repeat(BIG));
}

/// agent-runtime「營運者改截斷長度」: an existing summary keeps the length
/// it recorded; later summaries record the new one.
#[tokio::test]
async fn a_changed_length_only_applies_to_later_summaries() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, config(100));
    let conversation = compacted_after_a_big_result(&lp, &h, &p, "len").await;

    let longer = CompactionConfig {
        kept_tool_result_max_chars: 5_000,
        ..config(1_000_000)
    };
    let lp = loop_with(&h, &p, longer.clone());
    p.push_response(text_response("a3"));
    run(&lp, &h, "len", "u3", vec![]).await;
    let last = p.requests().pop().unwrap();
    let text = result_text(&result_content(&last, "t1"));
    assert_eq!(
        text.chars().count(),
        2_000 + KEPT_TOOL_RESULT_CUT_NOTE.chars().count()
    );

    // A later summary records the new length.
    let lp = loop_with(
        &h,
        &p,
        CompactionConfig {
            trigger_prompt_tokens: 100,
            ..longer
        },
    );
    p.push_response(text_response("a4"));
    p.push_response(summary_reply("S2"));
    run(&lp, &h, "len", "u4", vec![]).await;
    lp.wait_for_compactions().await;
    let record = latest(&h, conversation).await;
    assert_eq!(record.kept_tool_results.unwrap().max_chars, 5_000);
}

/// Holds summary requests until released; other requests pass through.
#[derive(Clone)]
struct Gated {
    inner: FakeProvider,
    started: Arc<AtomicUsize>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl ModelProvider for Gated {
    fn kind(&self) -> ProviderKind {
        self.inner.kind()
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        if is_summary_request(req) {
            self.started.fetch_add(1, Ordering::SeqCst);
            self.release.acquire().await.unwrap().forget();
        }
        self.inner.create(req).await
    }
}

/// 「壓縮進行中收到新訊息」 with a kept range: a run that stores messages
/// while the compaction is held leaves them out of its range, and the next
/// run sends them whole.
#[tokio::test]
async fn messages_stored_during_a_compaction_are_not_in_its_range() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let gated = Gated {
        inner: p.clone(),
        started: Arc::default(),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let lp = AgentLoop::new(
        Arc::new(gated.clone()),
        h.store.clone(),
        pricing(),
        h.limits,
    )
    .with_compaction(Some(config(100)));
    let log = CallLog::default();

    p.push_response(text_response("a1"));
    let conversation = run(&lp, &h, "busy", "u1", vec![])
        .await
        .conversation_id
        .unwrap();
    lp.wait_for_compactions().await;
    p.push_response(tool_use_response(&[("t1", "lookup", json!({}))]));
    p.push_response(text_response("a2"));
    run(&lp, &h, "busy", "u2", vec![lookup(&log, 'x')]).await;
    // The compaction has loaded the history and waits for its summary.
    for _ in 0..500 {
        if gated.started.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(gated.started.load(Ordering::SeqCst), 1);
    let end_of_run_2 = h.history(conversation).await.last().unwrap().seq;

    // Run 3 stores a big result of its own meanwhile.
    p.push_response(tool_use_response(&[("t3", "lookup", json!({}))]));
    p.push_response(text_response("a3"));
    run(&lp, &h, "busy", "u3", vec![lookup(&log, 'z')]).await;
    p.push_response(summary_reply("S1"));
    gated.release.add_permits(1);
    lp.wait_for_compactions().await;

    let record = latest(&h, conversation).await;
    assert_eq!(
        record.kept_tool_results.unwrap().kept_through_seq,
        end_of_run_2
    );
    let lp = loop_with(&h, &p, config(1_000_000));
    p.push_response(text_response("a4"));
    run(&lp, &h, "busy", "u4", vec![]).await;
    let last = p.requests().pop().unwrap();
    assert!(result_text(&result_content(&last, "t1")).ends_with(KEPT_TOOL_RESULT_CUT_NOTE));
    assert_eq!(result_text(&result_content(&last, "t3")), "z".repeat(BIG));
}

/// agent-runtime「閒置摘要套用時截斷」: an idle compaction records the
/// kept range too, and a run after the cache expired sends the cut result.
#[tokio::test]
async fn an_idle_summary_records_and_cuts_the_kept_results() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    // Threshold 50k, idle from 20k: the fake prompts decide which runs.
    let lp = loop_with(
        &h,
        &p,
        CompactionConfig {
            trigger_prompt_tokens: 50_000,
            ..config(50_000)
        },
    );
    let log = CallLog::default();
    p.push_response(answer("a1", 100));
    let conversation = run(&lp, &h, "idle", "u1", vec![])
        .await
        .conversation_id
        .unwrap();
    p.push_response(tool_use_response(&[("t1", "lookup", json!({}))]));
    p.push_response(answer("a2", 40_000));
    run(&lp, &h, "idle", "u2", vec![lookup(&log, 'x')]).await;
    assert!(lp.idle_compaction_pending(conversation));

    // 241 s later the idle compaction runs.
    p.push_response(summary_reply("IDLE-S"));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(241)).await;
    for _ in 0..100 {
        if !lp.idle_compaction_pending(conversation) {
            break;
        }
        tokio::task::yield_now().await;
    }
    tokio::time::resume();
    lp.wait_for_compactions().await;

    let record = latest(&h, conversation).await;
    assert_eq!(record.trigger, CompactionTrigger::Idle);
    let end = h.history(conversation).await.last().unwrap().seq;
    assert_eq!(
        record.kept_tool_results,
        Some(KeptToolResults {
            kept_through_seq: end,
            max_chars: 2_000,
        })
    );

    // Once the cache expired (the summary's request started > 300 s ago),
    // a run starts from it and sends the cut result.
    age_idle_summaries(&h, 10).await;
    p.push_response(answer("a3", 100));
    run(&lp, &h, "idle", "u3", vec![]).await;
    let last = p.requests().pop().unwrap();
    assert_eq!(
        result_text(&result_content(&last, "t1")),
        format!("{}{KEPT_TOOL_RESULT_CUT_NOTE}", "x".repeat(2_000))
    );
}

/// Moves the idle summaries' `prefix_read_at` `minutes` into the past, so a
/// run starting now uses them (as in tests/idle_compaction.rs).
async fn age_idle_summaries(h: &Harness, minutes: i64) {
    use chrono::SubsecRound;
    let url = format!("sqlite://{}", h.db_path().display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let at = chrono::Utc::now().trunc_subsecs(0) - chrono::Duration::minutes(minutes);
    let n = sqlx::query(
        "UPDATE conversation_compactions SET prefix_read_at = ? WHERE trigger = 'idle'",
    )
    .bind(at)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert!(n > 0);
    pool.close().await;
}
