//! idle-warm-compaction tasks 4.1 and 4.2: after a run whose last call was
//! large enough (but below the threshold), the loop compacts the
//! conversation in the background `idle_after_secs` after that call
//! started, before the provider cache expires; a new run of the
//! conversation cancels it. The idle summary is stored with
//! `trigger = idle` and `prefix_read_at`, and a run only starts from it once
//! the prefix that summary request read has left the cache.
//!
//! The runs themselves use real time (the store's SQLite worker thread
//! would let a paused clock jump to the run timeout); the clock is paused
//! only to move it past the idle timers ([`advance`]).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agents_agent_loop::compaction::{is_cached_summary_request, is_summary_request};
use agents_agent_loop::testing::{FakeProvider, response, text_response, usage};
use agents_agent_loop::{AgentLoop, BudgetGuard, Pricing, RunOutcome, RunTrace};
use agents_core::config::{CompactionConfig, PricingEntry, ProviderKind as ConfigKind};
use agents_core::{AgentSpec, RunId};
use agents_model::{MessagesResponse, StopReason};
use agents_store::{AgentStore, CompactionRecord, CompactionTrigger, ConversationId};
use chrono::SubsecRound;
use common::Harness;
use serde_json::{Value, json};

/// Threshold 50k, idle compaction from 40k (the defaults otherwise:
/// enabled, 240 s after the last call's start, applied after 300 s).
fn config() -> CompactionConfig {
    CompactionConfig {
        enabled: true,
        trigger_prompt_tokens: 50_000,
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
        .with_compaction(compaction)
}

/// A final answer whose call had a prompt of `prompt` tokens (with a
/// thinking block, kept in the reply as sent).
fn answer(text: &str, prompt: u64) -> MessagesResponse {
    let mut r = response(
        vec![
            json!({"type": "thinking", "thinking": "let me answer", "signature": "SIG-1"}),
            json!({"type": "text", "text": text}),
        ],
        StopReason::EndTurn,
    );
    r.usage = usage(prompt, 10);
    r
}

fn summary_reply(summary: &str) -> MessagesResponse {
    let mut r = text_response(summary);
    r.usage = usage(500, 50);
    r
}

async fn run_traced(
    lp: &AgentLoop,
    h: &Harness,
    key: &str,
    text: &str,
    trace: Option<Arc<RunTrace>>,
) -> RunOutcome {
    let mut input = h.input_with(RunId::new(), common::thread(key), text, vec![]);
    input.trace = trace;
    let out = lp.run(input).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    out
}

async fn run(lp: &AgentLoop, h: &Harness, key: &str, text: &str) -> ConversationId {
    run_traced(lp, h, key, text, None)
        .await
        .conversation_id
        .unwrap()
}

/// Moves the (paused) clock `secs` forward, lets a timer that came due
/// start its compaction, and waits for the compactions with real time
/// again.
async fn advance(lp: &AgentLoop, conversation: ConversationId, secs: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(secs)).await;
    for _ in 0..100 {
        if !lp.idle_compaction_pending(conversation) {
            break;
        }
        tokio::task::yield_now().await;
    }
    tokio::time::resume();
    lp.wait_for_compactions().await;
}

async fn agent_store(h: &Harness) -> AgentStore {
    h.store
        .tenant(h.agent.tenant_id)
        .agent(h.agent.key)
        .await
        .unwrap()
}

async fn latest(h: &Harness, conversation: ConversationId) -> Option<CompactionRecord> {
    agent_store(h)
        .await
        .latest_usable_compaction(conversation)
        .await
        .unwrap()
}

fn summaries(p: &FakeProvider) -> usize {
    p.requests()
        .iter()
        .filter(|r| is_summary_request(r))
        .count()
}

/// Two runs: a small one (nothing scheduled), then one whose last call had
/// a prompt of `prompt` tokens. Returns the conversation.
async fn two_runs(
    lp: &AgentLoop,
    h: &Harness,
    p: &FakeProvider,
    key: &str,
    prompt: u64,
) -> ConversationId {
    p.push_response(answer("a1", 100));
    let conversation = run(lp, h, key, "u1").await;
    assert!(!lp.idle_compaction_pending(conversation), "small run");
    p.push_response(answer("a2", prompt));
    assert_eq!(run(lp, h, key, "u2").await, conversation);
    conversation
}

/// agent-runtime「閒置後預先壓縮」(4.1): 240 s after the last call started,
/// the conversation is compacted in the background with the kept request
/// (a cached summary request), stored as an idle summary with the time its
/// request started, and traced with `trigger = idle`.
#[tokio::test]
async fn an_idle_conversation_is_compacted_before_the_cache_expires() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, Some(config()));
    let trace_path = h.dir.path().join("runs/idle.jsonl");

    p.push_response(answer("a1", 100));
    let conversation = run(&lp, &h, "idle", "u1").await;
    p.push_response(answer("a2", 40_000));
    let trace = Arc::new(RunTrace::new(&trace_path));
    run_traced(&lp, &h, "idle", "u2", Some(trace)).await;
    assert!(lp.idle_compaction_pending(conversation));
    let last = lp.kept_request(conversation).unwrap();
    let observed = p.request_count();

    // Not yet: 239 s after the last call started.
    advance(&lp, conversation, 239).await;
    assert!(lp.idle_compaction_pending(conversation));
    assert_eq!(p.request_count(), observed);

    p.push_response(summary_reply("IDLE-S"));
    let before = chrono::Utc::now().trunc_subsecs(0);
    advance(&lp, conversation, 2).await;
    let after = chrono::Utc::now();
    assert!(!lp.idle_compaction_pending(conversation));

    let reqs = p.requests();
    assert_eq!(reqs.len(), observed + 1);
    let summary = reqs.last().unwrap();
    assert!(is_cached_summary_request(summary));
    let n = last.messages.len();
    assert_eq!(summary.messages[..n], last.messages[..]);
    assert_eq!(summary.system, last.system);
    assert_eq!(summary.tools, last.tools);
    assert_eq!(summary.max_tokens, 4096);
    // The compaction took the kept request.
    assert_eq!(lp.kept_request(conversation), None);

    let record = latest(&h, conversation).await.unwrap();
    assert_eq!(record.trigger, CompactionTrigger::Idle);
    assert_eq!(record.block, json!({"type": "text", "text": "IDLE-S"}));
    assert_eq!(record.through_seq, 2, "run 1 summarized, run 2 kept");
    assert_eq!(record.prompt_tokens_before, 40_000);
    let read_at = record
        .prefix_read_at
        .expect("an idle summary has prefix_read_at");
    assert!(read_at >= before && read_at <= after + chrono::Duration::seconds(1));

    // Metered as a compaction call of the run; no message to the user
    // (the history has only the two runs).
    assert_eq!(h.history(conversation).await.len(), 4);
    assert_eq!(h.usage_rows().await.len(), 3);

    let lines = std::fs::read_to_string(&trace_path).unwrap();
    let events: Vec<Value> = lines
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|v: &Value| v["ev"] == "compaction")
        .collect();
    assert_eq!(events.len(), 1, "{lines}");
    assert_eq!(events[0]["trigger"], "idle");
    assert_eq!(events[0]["ok"], true);
    assert!(!lines.contains("IDLE-S"), "no summary text in the trace");
}

/// agent-runtime「閒置前有新訊息」(4.1): a run 2 minutes later cancels the
/// pending idle compaction and schedules its own, counted from its own
/// last call.
#[tokio::test]
async fn a_new_run_cancels_the_pending_idle_compaction() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, Some(config()));
    let conversation = two_runs(&lp, &h, &p, "cancel", 45_000).await;

    advance(&lp, conversation, 120).await;
    assert!(lp.idle_compaction_pending(conversation));
    p.push_response(answer("a3", 45_000));
    run(&lp, &h, "cancel", "u3").await;
    let observed = p.request_count();
    // The full history was sent (nothing summarized yet).
    let turn = p.requests().pop().unwrap();
    assert!(
        serde_json::to_string(&turn.messages)
            .unwrap()
            .contains("u1")
    );

    // 250 s after run 2's last call: its timer would have fired.
    advance(&lp, conversation, 130).await;
    assert_eq!(p.request_count(), observed, "run 2's timer was cancelled");
    assert!(lp.idle_compaction_pending(conversation), "run 3's timer");
    assert!(latest(&h, conversation).await.is_none());

    // 250 s after run 3's last call: its timer fired.
    p.push_response(summary_reply("S3"));
    advance(&lp, conversation, 120).await;
    assert_eq!(p.request_count(), observed + 1);
    let record = latest(&h, conversation).await.unwrap();
    assert_eq!(record.trigger, CompactionTrigger::Idle);
    assert_eq!(record.through_seq, 4, "runs 1 and 2 summarized");
}

/// agent-runtime「對話太小」(4.1): a last call below
/// `idle_min_prompt_tokens` schedules nothing; neither does a failed run.
#[tokio::test]
async fn small_conversations_and_failed_runs_are_not_compacted_when_idle() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, Some(config()));
    let conversation = two_runs(&lp, &h, &p, "small", 8_000).await;
    assert!(!lp.idle_compaction_pending(conversation));
    advance(&lp, conversation, 300).await;
    assert_eq!(summaries(&p), 0);

    // A failed run (the provider rejected the call) schedules nothing.
    p.push_error(agents_model::ProviderError::Other("down".into()), vec![]);
    let out = lp
        .run(h.input_with(RunId::new(), common::thread("small"), "u3", vec![]))
        .await;
    assert!(!out.result.is_success());
    assert!(!lp.idle_compaction_pending(conversation));
}

/// agent-runtime「已達門檻壓縮」(4.1): a run that reached the threshold is
/// compacted right away and schedules no idle compaction.
#[tokio::test]
async fn a_threshold_compaction_schedules_no_idle_one() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, Some(config()));
    p.push_response(answer("a1", 100));
    let conversation = run(&lp, &h, "threshold", "u1").await;
    p.push_response(answer("a2", 60_000));
    p.push_response(summary_reply("T"));
    run(&lp, &h, "threshold", "u2").await;
    lp.wait_for_compactions().await;
    assert!(!lp.idle_compaction_pending(conversation));
    assert_eq!(summaries(&p), 1);
    assert_eq!(
        latest(&h, conversation).await.unwrap().trigger,
        CompactionTrigger::Threshold
    );

    advance(&lp, conversation, 300).await;
    assert_eq!(summaries(&p), 1, "no idle compaction");
}

/// A budget that can be exhausted from the test.
#[derive(Default)]
struct Switch {
    exhausted: AtomicBool,
}

#[async_trait::async_trait]
impl BudgetGuard for Switch {
    async fn allows(&self, _agent: &AgentSpec) -> bool {
        !self.exhausted.load(Ordering::SeqCst)
    }

    async fn recorded(&self, _agent: &AgentSpec, _cost_micros: u64) {}
}

/// agent-runtime「額度用盡」(4.1): a tenant on platform credentials whose
/// quota ran out by the time the timer fires is not compacted.
#[tokio::test]
async fn an_exhausted_quota_is_not_compacted_when_idle() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let budget = Arc::new(Switch::default());
    let lp = loop_with(&h, &p, Some(config())).with_budget(budget.clone());
    let conversation = two_runs(&lp, &h, &p, "quota", 45_000).await;
    assert!(lp.idle_compaction_pending(conversation));
    budget.exhausted.store(true, Ordering::SeqCst);
    p.push_response(summary_reply("never"));
    advance(&lp, conversation, 241).await;
    assert_eq!(summaries(&p), 0);
    assert_eq!(p.remaining(), 1);
    assert!(latest(&h, conversation).await.is_none());
}

/// agent-runtime「只關閉閒置壓縮」(4.1): `idle_enabled = false` schedules
/// nothing, and threshold compaction still runs.
#[tokio::test]
async fn idle_compaction_can_be_turned_off_alone() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let cfg = CompactionConfig {
        idle_enabled: false,
        ..config()
    };
    let lp = loop_with(&h, &p, Some(cfg));
    let conversation = two_runs(&lp, &h, &p, "off", 45_000).await;
    assert!(!lp.idle_compaction_pending(conversation));
    advance(&lp, conversation, 300).await;
    assert_eq!(summaries(&p), 0);

    p.push_response(answer("a3", 60_000));
    p.push_response(summary_reply("T"));
    run(&lp, &h, "off", "u3").await;
    lp.wait_for_compactions().await;
    let record = latest(&h, conversation).await.unwrap();
    assert_eq!(record.trigger, CompactionTrigger::Threshold);
}

/// Moves the conversation's idle summaries' `prefix_read_at` `minutes`
/// into the past (as if the user came back that much later).
async fn age_idle_summaries(h: &Harness, minutes: i64) {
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

fn first_text(req: &agents_model::MessagesRequest) -> String {
    req.messages[0]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// Runs 1 and 2, then an idle summary of run 1. Returns the conversation
/// and run 2's last request (kept before the compaction took it).
async fn idle_summary(
    lp: &AgentLoop,
    h: &Harness,
    p: &FakeProvider,
    key: &str,
) -> (ConversationId, agents_model::MessagesRequest) {
    let conversation = two_runs(lp, h, p, key, 45_000).await;
    let last = lp.kept_request(conversation).unwrap();
    p.push_response(summary_reply("IDLE-S"));
    advance(lp, conversation, 241).await;
    let record = latest(h, conversation).await.unwrap();
    assert_eq!(record.trigger, CompactionTrigger::Idle);
    (conversation, last)
}

/// agent-runtime「閒置 20 分鐘後回來」(4.2): the next run starts with the
/// idle summary, then run 2 verbatim and the new message; its prompt is
/// smaller than the full history.
#[tokio::test]
async fn back_after_twenty_minutes_starts_with_the_idle_summary() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, Some(config()));
    let (conversation, last) = idle_summary(&lp, &h, &p, "late").await;
    age_idle_summaries(&h, 20).await;

    p.push_response(answer("a3", 100));
    assert_eq!(run(&lp, &h, "late", "u3").await, conversation);
    let turn = p.requests().pop().unwrap();
    assert!(!is_summary_request(&turn));
    assert_eq!(first_text(&turn), "[先前對話摘要]\nIDLE-S");
    let sent = serde_json::to_string(&turn.messages).unwrap();
    assert!(
        !sent.contains("u1") && !sent.contains("a1"),
        "run 1 summarized"
    );
    assert!(sent.contains("u2") && sent.contains("a2") && sent.contains("u3"));
    // Summary + run 2 + run 3, instead of run 1 + run 2 + run 3.
    assert_eq!(turn.messages.len(), 3, "{sent}");
    assert!(turn.messages.len() < last.messages.len() + 2);
    assert_eq!(summaries(&p), 1, "only the idle summary request");
}

/// agent-runtime「摘要產生後很快回來」(4.2): within 5 minutes of the
/// summary request's start, the next run sends the same history as before
/// the summary (the last request's messages and reply), so it reads the
/// cache.
#[tokio::test]
async fn back_soon_after_the_idle_summary_sends_the_same_history() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, Some(config()));
    let (_, last) = idle_summary(&lp, &h, &p, "soon").await;

    p.push_response(answer("a3", 100));
    run(&lp, &h, "soon", "u3").await;
    let turn = p.requests().pop().unwrap();
    let sent = serde_json::to_string(&turn.messages).unwrap();
    assert!(!sent.contains("先前對話摘要"), "{sent}");
    let n = last.messages.len();
    assert_eq!(turn.messages[..n], last.messages[..], "same prefix");
    assert_eq!(
        turn.messages[n],
        json!({"role": "assistant", "content": answer("a2", 0).content})
    );
    assert!(sent.contains("u3"));
}

/// agent-runtime「先有門檻摘要再有閒置摘要」(4.2): back before the cache
/// expired, the run starts from the threshold summary; 20 minutes later,
/// from the idle one.
#[tokio::test]
async fn a_threshold_summary_is_used_until_the_idle_one_applies() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, &p, Some(config()));
    p.push_response(answer("a1", 100));
    let conversation = run(&lp, &h, "both", "u1").await;
    p.push_response(answer("a2", 60_000));
    p.push_response(summary_reply("THRESHOLD-S"));
    run(&lp, &h, "both", "u2").await;
    lp.wait_for_compactions().await;
    p.push_response(answer("a3", 45_000));
    run(&lp, &h, "both", "u3").await;
    assert_eq!(
        first_text(&p.requests().pop().unwrap()),
        "[先前對話摘要]\nTHRESHOLD-S"
    );
    p.push_response(summary_reply("IDLE-S"));
    advance(&lp, conversation, 241).await;
    let idle = latest(&h, conversation).await.unwrap();
    assert_eq!(idle.trigger, CompactionTrigger::Idle);
    assert_eq!(idle.through_seq, 4, "through run 2");

    // Back soon: the threshold summary, then runs 2-4.
    p.push_response(answer("a4", 100));
    run(&lp, &h, "both", "u4").await;
    let turn = p.requests().pop().unwrap();
    assert_eq!(first_text(&turn), "[先前對話摘要]\nTHRESHOLD-S");
    let sent = serde_json::to_string(&turn.messages).unwrap();
    assert!(sent.contains("u2") && sent.contains("u3") && sent.contains("u4"));

    // 20 minutes later: the idle summary, then runs 3-5.
    age_idle_summaries(&h, 20).await;
    p.push_response(answer("a5", 100));
    run(&lp, &h, "both", "u5").await;
    let turn = p.requests().pop().unwrap();
    assert_eq!(first_text(&turn), "[先前對話摘要]\nIDLE-S");
    let sent = serde_json::to_string(&turn.messages).unwrap();
    assert!(!sent.contains("u2") && !sent.contains("THRESHOLD-S"));
    assert!(sent.contains("u3") && sent.contains("u4") && sent.contains("u5"));
}

/// The compaction events (`compaction` and `compaction_skipped`) of a trace.
fn compaction_events(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|v: &Value| v["ev"] == "compaction" || v["ev"] == "compaction_skipped")
        .collect()
}

/// agent-runtime「壓縮的效益門檻」/「新內容太少不壓縮」 and run-trace
/// 「因效益不足跳過的追蹤」(compaction-summary-size D2/D3): an idle
/// compaction whose new messages are a small run is skipped: no summary
/// call, no record, no metering; the trace has a skip event with numbers.
#[tokio::test]
async fn an_idle_compaction_with_too_little_new_is_skipped() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let cfg = CompactionConfig {
        min_summarized_tokens: 10_000,
        ..config()
    };
    let lp = loop_with(&h, &p, Some(cfg));
    let trace_path = h.dir.path().join("runs/idle-skip.jsonl");

    p.push_response(answer("a1", 100));
    let conversation = run(&lp, &h, "idle-skip", "u1").await;
    p.push_response(answer("a2", 45_000));
    let trace = Arc::new(RunTrace::new(&trace_path));
    run_traced(&lp, &h, "idle-skip", "u2", Some(trace)).await;
    assert!(lp.idle_compaction_pending(conversation));
    let observed = p.request_count();

    p.push_response(summary_reply("MUST-NOT-BE-USED"));
    advance(&lp, conversation, 241).await;
    assert!(!lp.idle_compaction_pending(conversation));
    assert_eq!(p.request_count(), observed, "no summary call");
    assert_eq!(summaries(&p), 0);
    assert_eq!(latest(&h, conversation).await, None);
    assert_eq!(h.usage_rows().await.len(), 2, "only the two runs' calls");

    let events = compaction_events(&trace_path);
    assert_eq!(events.len(), 1, "{events:?}");
    let skip = &events[0];
    assert_eq!(skip["ev"], "compaction_skipped");
    assert_eq!(skip["trigger"], "idle");
    assert_eq!(skip["reason"], "too_little_to_summarize");
    assert_eq!(skip["min_summarized_tokens"], 10_000);
    let est = skip["summarized_tokens_est"].as_u64().unwrap();
    assert!(est < 10_000, "{est}");
    assert!(!std::fs::read_to_string(&trace_path).unwrap().contains("u1"));
}

/// agent-runtime「新內容足夠照常壓縮」 and run-trace「壓縮成功的追蹤」
/// (compaction-summary-size D2/D3): the run to summarize carries most of
/// the prompt, so the idle compaction runs, and its trace event has the
/// summary's length and the estimate.
#[tokio::test]
async fn an_idle_compaction_with_enough_new_runs_and_traces_its_size() {
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let cfg = CompactionConfig {
        min_summarized_tokens: 10_000,
        ..config()
    };
    let lp = loop_with(&h, &p, Some(cfg));
    let trace_path = h.dir.path().join("runs/idle-big.jsonl");

    p.push_response(answer("a1", 100));
    let big = format!("u1 {}", "x".repeat(30_000));
    let conversation = run(&lp, &h, "idle-big", &big).await;
    p.push_response(answer("a2", 45_000));
    let trace = Arc::new(RunTrace::new(&trace_path));
    run_traced(&lp, &h, "idle-big", "u2", Some(trace)).await;

    p.push_response(summary_reply("IDLE-SUMMARY"));
    advance(&lp, conversation, 241).await;
    assert_eq!(summaries(&p), 1);
    assert_eq!(
        latest(&h, conversation).await.unwrap().trigger,
        CompactionTrigger::Idle
    );

    let events = compaction_events(&trace_path);
    assert_eq!(events.len(), 1, "{events:?}");
    let done = &events[0];
    assert_eq!(done["ev"], "compaction");
    assert_eq!(done["ok"], true);
    assert_eq!(done["summary_chars"], "IDLE-SUMMARY".chars().count());
    let est = done["summarized_tokens_est"].as_u64().unwrap();
    assert!((10_000..=45_000).contains(&est), "{est}");
    assert!(
        !std::fs::read_to_string(&trace_path)
            .unwrap()
            .contains("IDLE-SUMMARY")
    );
}
