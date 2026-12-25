//! Blind acceptance tests (idle-warm-compaction), loop side, from the spec
//! delta (specs/agent-runtime/spec.md) and design.md only:
//! - 閒置時預先壓縮 (all scenarios, plus the D3 280 s give-up)
//! - 閒置摘要只在快取過期後使用 (all scenarios)
//! - 壓縮沿用對話的快取 (cached summary request = last request + reply +
//!   instructions; another summary model -> transcript; tool_use reply)
//! - 長對話壓縮的記錄 (trigger, prefix_read_at, trace `trigger`)
//! - 長對話的上下文清理 (keep "all" by default, `thinking_turns` N, off)
//!
//! The idle timer runs on tokio time: the tests pause the clock only to
//! `advance` it past the timer and resume it at once, so the store's I/O
//! never runs on a paused clock. "20 minutes later" is simulated by moving
//! the idle record's `prefix_read_at` back (the apply rule uses wall time).

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use agents_agent_loop::compaction::{
    CACHED_SUMMARY_INSTRUCTIONS, COMPACTION_INSTRUCTIONS, is_cached_summary_request,
    is_summary_request,
};
use agents_agent_loop::{
    AgentLoop, BudgetGuard, Pricing, RunOutcome, RunTrace, context_editing_from_config,
};
use agents_core::config::{
    CompactionConfig, ContextEditingConfig, PlatformPrice, PricingEntry, ProviderKind as PK,
};
use agents_core::tool::{Tool, ToolOutput};
use agents_core::{AgentSpec, RunId};
use agents_model::{
    CreateOutcome, MessagesRequest, MessagesResponse, ModelProvider, ProviderError, ProviderKind,
    StopReason, Usage, wire_body,
};
use agents_store::{CompactionRecord, CompactionTrigger, ConversationId};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use common::{CallLog, Harness, MODEL, RecordingTool, thread};
use serde_json::{Value, json};

const HAIKU: &str = "claude-haiku-4-5";
const PREFIX: &str = "[先前對話摘要]\n";

// ================================================================ logs

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, d: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(d);
        Ok(d.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
    type Writer = Buf;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

static LOGS: OnceLock<Buf> = OnceLock::new();

fn logs() -> &'static Buf {
    LOGS.get_or_init(|| {
        let buf = Buf::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(sub).expect("global subscriber");
        tracing::callsite::rebuild_interest_cache();
        buf
    })
}

fn log_text() -> String {
    String::from_utf8_lossy(&logs().0.lock().unwrap()).into_owned()
}

// ================================================================ fake provider

#[derive(Default)]
struct St {
    turns: VecDeque<MessagesResponse>,
    comps: VecDeque<MessagesResponse>,
    reqs: Vec<MessagesRequest>,
}

/// Summary requests are answered from `comps`, all others from `turns`.
#[derive(Clone)]
struct Fake {
    kind: ProviderKind,
    s: Arc<Mutex<St>>,
}

impl Fake {
    fn new(kind: ProviderKind) -> Self {
        Self {
            kind,
            s: Arc::default(),
        }
    }
    /// A final reply (thinking + text) at `prompt` prompt tokens.
    fn turn(&self, text: &str, prompt: u64) {
        self.s.lock().unwrap().turns.push_back(resp(
            vec![
                json!({"type": "thinking", "thinking": format!("thinking about {text}"),
                       "signature": format!("sig-{text}")}),
                json!({"type": "text", "text": text}),
            ],
            StopReason::EndTurn,
            prompt,
        ));
    }
    /// A tool call of `tool` at `prompt` prompt tokens.
    fn tool_turn(&self, tool: &str, id: &str, prompt: u64) {
        self.s.lock().unwrap().turns.push_back(resp(
            vec![
                json!({"type": "thinking", "thinking": "need a tool", "signature": "sig-tool"}),
                json!({"type": "tool_use", "id": id, "name": tool, "input": {"arg": "x"}}),
            ],
            StopReason::ToolUse,
            prompt,
        ));
    }
    fn comp(&self, content: Vec<Value>, stop: StopReason) {
        self.s
            .lock()
            .unwrap()
            .comps
            .push_back(resp(content, stop, 80_000));
    }
    fn comp_text(&self, summary: &str) {
        self.comp(
            vec![json!({"type": "text", "text": summary})],
            StopReason::EndTurn,
        );
    }
    fn all(&self) -> Vec<MessagesRequest> {
        self.s.lock().unwrap().reqs.clone()
    }
    fn turns(&self) -> Vec<MessagesRequest> {
        self.all()
            .into_iter()
            .filter(|r| !is_summary_request(r))
            .collect()
    }
    fn comps(&self) -> Vec<MessagesRequest> {
        self.all().into_iter().filter(is_summary_request).collect()
    }
}

#[async_trait]
impl ModelProvider for Fake {
    fn kind(&self) -> ProviderKind {
        self.kind
    }
    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        let comp = is_summary_request(req);
        let r = {
            let mut s = self.s.lock().unwrap();
            s.reqs.push(req.clone());
            if comp {
                s.comps.pop_front()
            } else {
                s.turns.pop_front()
            }
        };
        match r {
            Some(r) => CreateOutcome {
                attempts: vec![r.usage],
                result: Ok(r),
            },
            None => CreateOutcome {
                result: Err(ProviderError::Other("fake: nothing scripted".into())),
                attempts: vec![],
            },
        }
    }
}

fn resp(content: Vec<Value>, stop: StopReason, prompt: u64) -> MessagesResponse {
    MessagesResponse {
        id: "msg_idle".into(),
        model: MODEL.into(),
        content,
        stop_reason: stop,
        usage: Usage {
            input_tokens: prompt,
            output_tokens: 10,
            ..Usage::default()
        },
        applied_edits: Vec::new(),
    }
}

// ================================================================ budget

/// Allows calls until `exhaust()`.
#[derive(Default)]
struct Switch(AtomicBool);

impl Switch {
    fn exhaust(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl BudgetGuard for Switch {
    async fn allows(&self, _agent: &AgentSpec) -> bool {
        !self.0.load(Ordering::SeqCst)
    }
    async fn recorded(&self, _agent: &AgentSpec, _cost_micros: u64) {}
}

// ================================================================ setup

fn entry(kind: PK, model: &str) -> PricingEntry {
    PricingEntry {
        provider: kind,
        model: model.into(),
        input_per_mtok_micros: 4_000_000,
        output_per_mtok_micros: 20_000_000,
        cache_write_per_mtok_micros: 5_000_000,
        cache_read_per_mtok_micros: 200_000,
    }
}

fn pricing() -> Pricing {
    Pricing::new(vec![entry(PK::Anthropic, MODEL), entry(PK::Bedrock, MODEL)])
}

/// Threshold at 100,000 so that 60,000-token runs are only idle candidates;
/// idle settings are the defaults (240 s / 300 s / 40,000).
fn cfg() -> CompactionConfig {
    CompactionConfig {
        enabled: true,
        trigger_prompt_tokens: 100_000,
        keep_recent_runs: 1,
        max_tokens: 8_192,
        // Not about the benefit gate (compaction-summary-size D2).
        min_summarized_tokens: 0,
        ..Default::default()
    }
}

async fn harness() -> Harness {
    let _ = logs();
    Harness::new().await
}

fn lp(h: &Harness, p: &Fake, c: Option<CompactionConfig>) -> AgentLoop {
    AgentLoop::new(Arc::new(p.clone()), h.store.clone(), pricing(), h.limits)
        .with_compaction(c)
        .with_context_editing(context_editing_from_config(&ContextEditingConfig::default()))
}

struct Ctx {
    h: Harness,
    p: Fake,
    l: AgentLoop,
    log: CallLog,
}

impl Ctx {
    async fn new(kind: ProviderKind, c: Option<CompactionConfig>) -> Self {
        let h = harness().await;
        let p = Fake::new(kind);
        let l = lp(&h, &p, c);
        Self {
            h,
            p,
            l,
            log: CallLog::default(),
        }
    }

    fn tool(&self) -> Arc<dyn Tool> {
        RecordingTool::new("lookup", &self.log, |_| ToolOutput::ok("LOOKUP-RESULT-42")).arc()
    }

    async fn run_traced(&self, key: &str, text: &str, trace: Option<Arc<RunTrace>>) -> RunOutcome {
        let mut input = self
            .h
            .input_with(RunId::new(), thread(key), text, vec![self.tool()]);
        input.trace = trace;
        let out = tokio::time::timeout(Duration::from_secs(10), self.l.run(input))
            .await
            .expect("a run never waits for a background compaction");
        assert!(out.result.is_success(), "{:?}", out.result);
        out
    }

    async fn run(&self, key: &str, text: &str) -> RunOutcome {
        self.run_traced(key, text, None).await
    }

    /// Run 1 small (OLD-Q / OLD-A, with a tool call), run 2 ends at `prompt`
    /// tokens (KEPT-Q / KEPT-A). Returns run 2's conversation.
    async fn long(&self, key: &str, prompt: u64) -> ConversationId {
        self.long_traced(key, prompt, None).await
    }

    async fn long_traced(
        &self,
        key: &str,
        prompt: u64,
        trace: Option<Arc<RunTrace>>,
    ) -> ConversationId {
        self.p.tool_turn("lookup", "tu_old", 1_000);
        self.p.turn("OLD-A-reply", 1_500);
        self.run(key, "OLD-Q-question").await;
        self.p.tool_turn("lookup", "tu_kept", prompt - 500);
        self.p.turn("KEPT-A-reply", prompt);
        self.run_traced(key, "KEPT-Q-question", trace)
            .await
            .conversation_id
            .unwrap()
    }

    async fn settle(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.l.wait_for_compactions())
            .await
            .expect("compactions finish");
    }

    /// Moves tokio time `secs` forward (the idle timer's clock), then lets
    /// a fired timer and the compaction it started finish.
    async fn advance(&self, conversation: ConversationId, secs: u64) {
        // A running blocking task keeps a paused clock from auto-advancing
        // to the next timer, so it moves exactly `secs`.
        let hold = tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(50)));
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(secs)).await;
        tokio::time::resume();
        hold.await.unwrap();
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        // A due timer finishes within a few milliseconds; wait no longer,
        // or the real time spent here would itself reach a pending timer.
        for _ in 0..50 {
            if !self.l.idle_compaction_pending(conversation) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        self.settle().await;
    }
}

async fn pool(h: &Harness) -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect(&format!("sqlite://{}", h.db_path().display()))
        .await
        .unwrap()
}

async fn newest(h: &Harness, c: ConversationId) -> Option<CompactionRecord> {
    h.store
        .test_agent_store(&h.agent.id)
        .await
        .latest_usable_compaction(c)
        .await
        .unwrap()
}

async fn count_compactions(h: &Harness) -> i64 {
    let p = pool(h).await;
    let n = sqlx::query_scalar("SELECT COUNT(*) FROM conversation_compactions")
        .fetch_one(&p)
        .await
        .unwrap();
    p.close().await;
    n
}

async fn triggers(h: &Harness) -> Vec<String> {
    let p = pool(h).await;
    let n = sqlx::query_scalar("SELECT \"trigger\" FROM conversation_compactions ORDER BY id")
        .fetch_all(&p)
        .await
        .unwrap();
    p.close().await;
    n
}

/// Moves every idle record's `prefix_read_at` (and `created_at`) back by
/// `mins` minutes: as if the user came back that much later.
async fn age_idle_records(h: &Harness, mins: i64) {
    let p = pool(h).await;
    let rows: Vec<(i64, Option<DateTime<Utc>>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT id, prefix_read_at, created_at FROM conversation_compactions
         WHERE \"trigger\" = 'idle'",
    )
    .fetch_all(&p)
    .await
    .unwrap();
    assert!(!rows.is_empty(), "an idle record to age");
    for (id, read, created) in rows {
        let d = chrono::Duration::minutes(mins);
        sqlx::query(
            "UPDATE conversation_compactions SET prefix_read_at = ?, created_at = ? WHERE id = ?",
        )
        .bind(read.expect("idle records keep prefix_read_at") - d)
        .bind(created - d)
        .bind(id)
        .execute(&p)
        .await
        .unwrap();
    }
    p.close().await;
}

fn js(v: &Value) -> String {
    serde_json::to_string(v).unwrap()
}

fn text_of(r: &MessagesRequest) -> String {
    js(&Value::Array(r.messages.clone()))
}

/// Summaries sent as `[先前對話摘要]\n…` user text: (message index, text).
fn summaries(r: &MessagesRequest) -> Vec<(usize, String)> {
    let mut out = vec![];
    for (i, m) in r.messages.iter().enumerate() {
        for b in m["content"].as_array().into_iter().flatten() {
            if let Some(s) = b["text"].as_str().and_then(|t| t.strip_prefix(PREFIX)) {
                out.push((i, s.to_owned()));
            }
        }
    }
    out
}

/// The first model request of the newest run (the one after `before`
/// turn requests).
fn first_turn_after(p: &Fake, before: usize) -> MessagesRequest {
    p.turns()
        .get(before)
        .cloned()
        .expect("the new run made a model call")
}

/// Asserts `summary` is `last` + the reply as an assistant turn + the
/// cached summary instructions, and that everything else on the wire
/// (tools, system, thinking, effort, context_management, cache_control)
/// is identical.
fn assert_repeats_last_request(
    kind: ProviderKind,
    summary: &MessagesRequest,
    last: &MessagesRequest,
    reply_text: &str,
) {
    assert!(
        is_cached_summary_request(summary),
        "a cached summary request"
    );
    assert_eq!(summary.model, last.model);
    assert_eq!(summary.system, last.system, "same system");
    assert_eq!(summary.tools, last.tools, "same tools");
    assert_eq!(summary.effort, last.effort, "same effort");
    assert_eq!(summary.context_editing, last.context_editing);
    assert_eq!(summary.compaction, last.compaction);
    assert_eq!(summary.cache_prompt, last.cache_prompt);
    assert!(summary.cache_prompt, "the summary request reads the cache");
    assert_eq!(summary.max_tokens, 8_192, "[compaction] max_tokens");

    let n = last.messages.len();
    assert_eq!(summary.messages.len(), n + 2, "two messages appended");
    assert_eq!(&summary.messages[..n], &last.messages[..], "same prefix");
    let reply = &summary.messages[n];
    assert_eq!(reply["role"], "assistant");
    let blocks = reply["content"].as_array().unwrap();
    assert!(
        blocks.iter().any(|b| b["type"] == "thinking"),
        "reply keeps its thinking: {reply}"
    );
    assert!(
        blocks
            .iter()
            .any(|b| b["type"] == "text" && b["text"] == reply_text),
        "{reply}"
    );
    let instr = &summary.messages[n + 1];
    assert_eq!(instr["role"], "user");
    assert_eq!(
        instr["content"].as_array().unwrap().last().unwrap()["text"],
        CACHED_SUMMARY_INSTRUCTIONS
    );

    // On the wire: everything but messages and max_tokens is byte-equal,
    // and the messages start with the last request's messages.
    let mut a = wire_body(kind, summary).unwrap();
    let mut b = wire_body(kind, last).unwrap();
    let am = a.as_object_mut().unwrap().remove("messages").unwrap();
    let bm = b.as_object_mut().unwrap().remove("messages").unwrap();
    a.as_object_mut().unwrap().remove("max_tokens");
    b.as_object_mut().unwrap().remove("max_tokens");
    assert_eq!(js(&a), js(&b), "same wire fields besides messages");
    assert!(a.get("cache_control").is_some(), "{a}");
    assert!(a.get("context_management").is_some(), "{a}");
    let (am, bm) = (am.as_array().unwrap(), bm.as_array().unwrap());
    assert_eq!(
        js(&Value::Array(am[..bm.len()].to_vec())),
        js(&Value::Array(bm.clone()))
    );
}

// ================================================================ 閒置時預先壓縮

#[tokio::test]
async fn idle_conversation_is_compacted_after_four_minutes_without_messages() {
    let x = Ctx::new(ProviderKind::Bedrock, Some(cfg())).await;
    let c = x.long("k-idle", 60_000).await;
    let turns_before = x.p.turns().len();
    let history_before = x.h.history(c).await;
    assert!(
        x.l.idle_compaction_pending(c),
        "an idle compaction is scheduled"
    );
    assert!(x.p.comps().is_empty(), "nothing yet");

    // Not yet at 235 s.
    x.advance(c, 235).await;
    assert!(
        x.p.comps().is_empty(),
        "the timer fires at 240 s, not before"
    );
    assert!(x.l.idle_compaction_pending(c));

    x.p.comp_text("IDLE-SUM-1");
    x.advance(c, 6).await;
    let comps = x.p.comps();
    assert_eq!(comps.len(), 1, "one idle summary request");
    let last_turn = x.p.turns().last().cloned().unwrap();
    assert_repeats_last_request(ProviderKind::Bedrock, &comps[0], &last_turn, "KEPT-A-reply");

    // The user gets nothing: no new turn, no new message in the history.
    assert_eq!(x.p.turns().len(), turns_before);
    assert_eq!(x.h.history(c).await, history_before);
    assert!(
        x.log.lock().unwrap().len() == 2,
        "only the runs' own tool calls"
    );

    let rec = newest(&x.h, c).await.expect("idle summary stored");
    assert_eq!(rec.trigger, CompactionTrigger::Idle);
    assert_eq!(rec.block, json!({"type": "text", "text": "IDLE-SUM-1"}));
    assert_eq!(rec.prompt_tokens_before, 60_000);
    assert!(!x.l.idle_compaction_pending(c));
}

#[tokio::test]
async fn new_message_before_idle_cancels_the_pre_compaction() {
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    let c = x.long("k-cancel", 60_000).await;
    assert!(x.l.idle_compaction_pending(c));
    x.advance(c, 120).await;
    assert!(x.p.comps().is_empty());

    let before = x.p.turns().len();
    x.p.turn("NEW-A-reply", 5_000);
    x.run("k-cancel", "NEW-Q-question").await;
    assert!(
        !x.l.idle_compaction_pending(c),
        "the new run cancelled the timer (and 5,000 tokens schedules none)"
    );
    let first = first_turn_after(&x.p, before);
    assert!(summaries(&first).is_empty(), "{}", text_of(&first));
    let t = text_of(&first);
    assert!(
        t.contains("OLD-Q-question") && t.contains("KEPT-A-reply"),
        "{t}"
    );

    x.p.comp_text("MUST-NOT-BE-USED");
    x.advance(c, 300).await;
    assert!(x.p.comps().is_empty(), "the cancelled timer never fires");
    assert_eq!(count_compactions(&x.h).await, 0);
}

#[tokio::test]
async fn small_conversation_is_not_pre_compacted() {
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    let c = x.long("k-small", 8_000).await;
    assert!(!x.l.idle_compaction_pending(c));
    x.p.comp_text("MUST-NOT-BE-USED");
    x.advance(c, 300).await;
    assert!(x.p.comps().is_empty());
    assert_eq!(count_compactions(&x.h).await, 0);
}

#[tokio::test]
async fn idle_minimum_is_inclusive_and_configurable() {
    // Exactly the minimum (spec: 達到 = reaches).
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    let c = x.long("k-min", 40_000).await;
    assert!(x.l.idle_compaction_pending(c), "40,000 reaches the minimum");

    // compaction-summary-size D4: 30,000 is below the default minimum.
    let z = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    let c = z.long("k-min3", 30_000).await;
    assert!(!z.l.idle_compaction_pending(c), "30,000 is below 40,000");

    // A raised minimum skips 60,000.
    let y = Ctx::new(
        ProviderKind::Anthropic,
        Some(CompactionConfig {
            idle_min_prompt_tokens: 70_000,
            ..cfg()
        }),
    )
    .await;
    let c = y.long("k-min2", 60_000).await;
    assert!(!y.l.idle_compaction_pending(c));
}

#[tokio::test]
async fn threshold_compaction_does_not_also_schedule_idle() {
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    x.p.comp_text("THRESHOLD-SUM");
    let c = x.long("k-thr", 120_000).await;
    x.settle().await;
    assert_eq!(x.p.comps().len(), 1, "the threshold compaction ran");
    assert!(
        !x.l.idle_compaction_pending(c),
        "no idle timer for this run"
    );
    x.p.comp_text("MUST-NOT-BE-USED");
    x.advance(c, 300).await;
    assert_eq!(x.p.comps().len(), 1, "no second (idle) summary");
    assert_eq!(triggers(&x.h).await, vec!["threshold".to_owned()]);
}

#[tokio::test]
async fn exhausted_quota_prevents_pre_compaction() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let guard = Arc::new(Switch::default());
    let l = lp(&h, &p, Some(cfg())).with_budget(guard.clone());
    let x = Ctx {
        h,
        p,
        l,
        log: CallLog::default(),
    };
    let c = x.long("k-quota", 60_000).await;
    guard.exhaust();
    x.p.comp_text("MUST-NOT-BE-USED");
    x.advance(c, 300).await;
    assert!(
        x.p.comps().is_empty(),
        "no summary call once the quota is used up"
    );
    assert_eq!(count_compactions(&x.h).await, 0);
}

#[tokio::test]
async fn idle_off_keeps_threshold_compaction() {
    let x = Ctx::new(
        ProviderKind::Anthropic,
        Some(CompactionConfig {
            idle_enabled: false,
            ..cfg()
        }),
    )
    .await;
    let c = x.long("k-off", 60_000).await;
    assert!(!x.l.idle_compaction_pending(c));
    x.p.comp_text("THRESHOLD-SUM");
    x.advance(c, 300).await;
    assert!(x.p.comps().is_empty(), "no idle compaction");

    // The threshold kind still works.
    x.p.turn("BIG-A-reply", 120_000);
    x.run("k-off", "BIG-Q-question").await;
    x.settle().await;
    assert_eq!(x.p.comps().len(), 1);
    assert_eq!(triggers(&x.h).await, vec!["threshold".to_owned()]);
}

#[tokio::test]
async fn late_timer_past_280_seconds_gives_up() {
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    let c = x.long("k-late", 60_000).await;
    x.p.comp_text("MUST-NOT-BE-USED");
    // The clock jumps past 280 s before the timer gets to run.
    x.advance(c, 290).await;
    assert!(
        x.p.comps().is_empty(),
        "the cache may have expired: no summary"
    );
    assert_eq!(count_compactions(&x.h).await, 0);
}

#[tokio::test]
async fn compaction_disabled_has_no_idle_either() {
    let x = Ctx::new(
        ProviderKind::Anthropic,
        Some(CompactionConfig {
            enabled: false,
            ..cfg()
        }),
    )
    .await;
    let c = x.long("k-disabled", 60_000).await;
    assert!(!x.l.idle_compaction_pending(c));
    x.advance(c, 300).await;
    assert!(x.p.comps().is_empty());
}

// ================================================================ 閒置摘要只在快取過期後使用

/// An idle summary `sum` of conversation `key` (run 2 at 60,000 tokens).
async fn idle_summarised(x: &Ctx, key: &str, sum: &str) -> ConversationId {
    let c = x.long(key, 60_000).await;
    x.p.comp_text(sum);
    x.advance(c, 241).await;
    assert_eq!(x.p.comps().len(), 1);
    assert_eq!(
        newest(&x.h, c).await.unwrap().trigger,
        CompactionTrigger::Idle
    );
    c
}

#[tokio::test]
async fn back_after_twenty_minutes_starts_from_the_idle_summary() {
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    let c = idle_summarised(&x, "k-20m", "IDLE-SUM-20").await;
    let before_turn = x.p.turns().last().cloned().unwrap();
    age_idle_records(&x.h, 20).await;

    let before = x.p.turns().len();
    x.p.turn("NEW-A-reply", 10_000);
    x.run("k-20m", "NEW-Q-question").await;
    let first = first_turn_after(&x.p, before);
    let s = summaries(&first);
    assert_eq!(
        s,
        vec![(0, "IDLE-SUM-20".to_owned())],
        "{}",
        text_of(&first)
    );
    let t = text_of(&first);
    assert!(
        !t.contains("OLD-Q-question") && !t.contains("OLD-A-reply"),
        "{t}"
    );
    let (a, b, cc, d) = (
        t.find("IDLE-SUM-20").unwrap(),
        t.find("KEPT-Q-question")
            .expect("the most recent run verbatim"),
        t.find("KEPT-A-reply").expect("its reply verbatim"),
        t.find("NEW-Q-question").expect("the new message"),
    );
    assert!(a < b && b < cc && cc < d, "{t}");
    assert!(
        first.messages.len() < before_turn.messages.len(),
        "smaller than the earlier history"
    );
    let _ = c;
}

#[tokio::test]
async fn back_soon_after_the_idle_summary_sends_the_same_history() {
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    idle_summarised(&x, "k-soon", "IDLE-SUM-SOON").await;
    let last = x.p.turns().last().cloned().unwrap();

    let before = x.p.turns().len();
    x.p.turn("NEW-A-reply", 61_000);
    x.run("k-soon", "NEW-Q-question").await;
    let first = first_turn_after(&x.p, before);
    assert!(summaries(&first).is_empty(), "{}", text_of(&first));
    assert!(!text_of(&first).contains("IDLE-SUM-SOON"));
    // The same history as before the summary, so the cache still hits.
    assert_eq!(first.system, last.system);
    assert_eq!(first.tools, last.tools);
    let n = last.messages.len();
    assert!(first.messages.len() > n);
    assert_eq!(&first.messages[..n], &last.messages[..], "same prefix");
    assert!(text_of(&first).contains("NEW-Q-question"));
}

#[tokio::test]
async fn threshold_summary_is_used_while_a_newer_idle_summary_waits() {
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    x.p.comp_text("THRESHOLD-SUM-T");
    let c = x.long("k-both", 120_000).await;
    x.settle().await;
    assert_eq!(x.p.comps().len(), 1);

    // Threshold summaries apply at once.
    let before = x.p.turns().len();
    x.p.turn("MID-A-reply", 45_000);
    x.run("k-both", "MID-Q-question").await;
    let mid = first_turn_after(&x.p, before);
    assert_eq!(summaries(&mid), vec![(0, "THRESHOLD-SUM-T".to_owned())]);

    // 45,000 tokens: an idle summary follows.
    assert!(x.l.idle_compaction_pending(c));
    x.p.comp_text("IDLE-SUM-I");
    x.advance(c, 241).await;
    assert_eq!(x.p.comps().len(), 2);
    assert_eq!(
        triggers(&x.h).await,
        vec!["threshold".to_owned(), "idle".to_owned()]
    );

    // Back before the cache expired: the threshold summary, not the idle one.
    let before = x.p.turns().len();
    x.p.turn("NEW-A-reply", 31_000);
    x.run("k-both", "NEW-Q-question").await;
    let first = first_turn_after(&x.p, before);
    assert_eq!(
        summaries(&first),
        vec![(0, "THRESHOLD-SUM-T".to_owned())],
        "{}",
        text_of(&first)
    );
    assert!(!text_of(&first).contains("IDLE-SUM-I"));
    assert!(text_of(&first).contains("MID-Q-question"));
}

// ================================================================ 壓縮沿用對話的快取

#[tokio::test]
async fn threshold_summary_repeats_the_last_request() {
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let x = Ctx::new(kind, Some(cfg())).await;
        x.p.comp_text("THRESHOLD-SUM");
        let c = x.long("k-cache", 120_000).await;
        x.settle().await;
        let comps = x.p.comps();
        assert_eq!(comps.len(), 1);
        let last = x.p.turns().last().cloned().unwrap();
        assert_repeats_last_request(kind, &comps[0], &last, "KEPT-A-reply");
        // The tools are offered (same prefix) but never run.
        assert_eq!(x.log.lock().unwrap().len(), 2, "only the runs' tool calls");
        let rec = newest(&x.h, c).await.unwrap();
        assert_eq!(rec.trigger, CompactionTrigger::Threshold);
        assert_eq!(rec.block, json!({"type": "text", "text": "THRESHOLD-SUM"}));
    }
}

#[tokio::test]
async fn same_summary_model_configured_explicitly_still_reads_the_cache() {
    let x = Ctx::new(
        ProviderKind::Anthropic,
        Some(CompactionConfig {
            model: Some(MODEL.into()),
            price: Some(PlatformPrice {
                input_per_mtok_micros: 4_000_000,
                output_per_mtok_micros: 20_000_000,
                cache_write_per_mtok_micros: 5_000_000,
                cache_read_per_mtok_micros: 200_000,
            }),
            ..cfg()
        }),
    )
    .await;
    x.p.comp_text("SAME-MODEL-SUM");
    x.long("k-same", 120_000).await;
    x.settle().await;
    let comps = x.p.comps();
    assert_eq!(comps.len(), 1);
    let last = x.p.turns().last().cloned().unwrap();
    assert_repeats_last_request(ProviderKind::Anthropic, &comps[0], &last, "KEPT-A-reply");
}

#[tokio::test]
async fn another_summary_model_uses_the_transcript() {
    let x = Ctx::new(
        ProviderKind::Anthropic,
        Some(CompactionConfig {
            model: Some(HAIKU.into()),
            price: Some(PlatformPrice {
                input_per_mtok_micros: 1_000_000,
                output_per_mtok_micros: 5_000_000,
                cache_write_per_mtok_micros: 1_250_000,
                cache_read_per_mtok_micros: 100_000,
            }),
            ..cfg()
        }),
    )
    .await;
    x.p.comp_text("HAIKU-SUM");
    let c = x.long("k-haiku", 120_000).await;
    x.settle().await;
    let comps = x.p.comps();
    assert_eq!(comps.len(), 1);
    assert!(!is_cached_summary_request(&comps[0]), "transcript path");
    assert_eq!(comps[0].model, HAIKU);
    assert_eq!(
        comps[0].system.first().and_then(|b| b["text"].as_str()),
        Some(COMPACTION_INSTRUCTIONS)
    );
    assert!(comps[0].tools.is_empty());
    // Stored and used as usual.
    let rec = newest(&x.h, c).await.unwrap();
    assert_eq!(rec.block, json!({"type": "text", "text": "HAIKU-SUM"}));
    let before = x.p.turns().len();
    x.p.turn("NEXT-A-reply", 5_000);
    x.run("k-haiku", "NEXT-Q-question").await;
    assert_eq!(
        summaries(&first_turn_after(&x.p, before)),
        vec![(0, "HAIKU-SUM".to_owned())]
    );
}

#[tokio::test]
async fn new_loop_after_restart_compacts_and_the_summary_is_used() {
    // A restart: a fresh loop on the same database. The old loop's kept
    // request is gone; the conversation still compacts and its summary is
    // stored and used as usual.
    let mut x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    let c = x.long("k-restart", 60_000).await;
    x.h.reopen().await;
    x.l = lp(&x.h, &x.p, Some(cfg()));
    assert!(x.l.kept_request(c).is_none());
    assert!(
        !x.l.idle_compaction_pending(c),
        "timers do not survive a restart"
    );
    x.p.comp_text("RESTART-SUM");
    x.p.turn("BIG-A-reply", 120_000);
    x.run("k-restart", "BIG-Q-question").await;
    x.settle().await;
    assert_eq!(x.p.comps().len(), 1);
    assert!(newest(&x.h, c).await.is_some());
    let before = x.p.turns().len();
    x.p.turn("NEXT-A-reply", 5_000);
    x.run("k-restart", "NEXT-Q-question").await;
    assert_eq!(
        summaries(&first_turn_after(&x.p, before)),
        vec![(0, "RESTART-SUM".to_owned())]
    );
}

async fn assert_tool_use_reply_is_no_summary(content: Vec<Value>, stop: StopReason, key: &str) {
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    x.p.comp(content, stop);
    let c = x.long(key, 120_000).await;
    x.settle().await;
    assert_eq!(x.p.comps().len(), 1, "{key}");
    assert_eq!(
        x.log.lock().unwrap().len(),
        2,
        "{key}: the summary's tool call is not executed"
    );
    assert_eq!(count_compactions(&x.h).await, 0, "{key}: no summary stored");
    assert!(newest(&x.h, c).await.is_none());
    // The conversation stays as it was: the next run sends the full history.
    let before = x.p.turns().len();
    x.p.turn("NEXT-A-reply", 5_000);
    x.run(key, "NEXT-Q-question").await;
    let first = first_turn_after(&x.p, before);
    assert!(summaries(&first).is_empty(), "{key}");
    assert!(text_of(&first).contains("OLD-Q-question"), "{key}");
    assert!(
        !text_of(&first).contains("tu_sum"),
        "{key}: the summary reply is not stored in the history"
    );
}

#[tokio::test]
async fn summary_reply_with_a_tool_call_stores_nothing() {
    assert_tool_use_reply_is_no_summary(
        vec![json!({"type": "tool_use", "id": "tu_sum", "name": "lookup", "input": {}})],
        StopReason::ToolUse,
        "k-tool-stop",
    )
    .await;
}

#[tokio::test]
async fn summary_text_next_to_a_tool_call_stores_nothing() {
    assert_tool_use_reply_is_no_summary(
        vec![
            json!({"type": "text", "text": "PARTIAL-SUM"}),
            json!({"type": "tool_use", "id": "tu_sum", "name": "lookup", "input": {}}),
        ],
        StopReason::EndTurn,
        "k-tool-text",
    )
    .await;
}

// ================================================================ 長對話壓縮的記錄

fn trace_events(path: &std::path::Path, ev: &str) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["ev"] == ev)
        .collect()
}

#[tokio::test]
async fn threshold_compaction_is_recorded_with_its_trigger() {
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    let path = x.h.dir.path().join("traces/thr.jsonl");
    x.p.comp_text("THR-SECRET-SUMMARY-TEXT");
    let c = x
        .long_traced("k-rec-thr", 120_000, Some(Arc::new(RunTrace::new(&path))))
        .await;
    x.settle().await;
    let rec = newest(&x.h, c).await.unwrap();
    assert_eq!(rec.trigger, CompactionTrigger::Threshold);
    assert_eq!(rec.prompt_tokens_before, 120_000);
    assert_eq!(rec.model, MODEL);
    assert_eq!(rec.conversation_id, c);
    let ev = trace_events(&path, "compaction");
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0]["trigger"], "threshold");
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("THR-SECRET-SUMMARY-TEXT"));
    assert!(!log_text().contains("THR-SECRET-SUMMARY-TEXT"));
}

#[tokio::test]
async fn idle_compaction_is_recorded_with_trigger_and_prefix_read_time() {
    let x = Ctx::new(ProviderKind::Anthropic, Some(cfg())).await;
    let path = x.h.dir.path().join("traces/idle.jsonl");
    let c = x
        .long_traced("k-rec-idle", 60_000, Some(Arc::new(RunTrace::new(&path))))
        .await;
    x.p.comp_text("IDLE-SECRET-SUMMARY-TEXT");
    let wall_before = Utc::now() - chrono::Duration::seconds(1);
    x.advance(c, 241).await;
    let wall_after = Utc::now() + chrono::Duration::seconds(1);
    let rec = newest(&x.h, c).await.expect("stored");
    assert_eq!(rec.trigger, CompactionTrigger::Idle);
    assert_eq!(rec.prompt_tokens_before, 60_000);
    assert_eq!(rec.model, MODEL);
    let read = rec
        .prefix_read_at
        .expect("idle records keep prefix_read_at");
    assert!(
        read >= wall_before && read <= wall_after,
        "the summary request's start time: {read} not in {wall_before}..{wall_after}"
    );
    assert!(read <= rec.created_at + chrono::Duration::seconds(1));
    // The idle compaction is traced in the run's trace (D6), after the
    // run's last model call.
    let raw = std::fs::read_to_string(&path).unwrap();
    let ev = trace_events(&path, "compaction");
    assert_eq!(ev.len(), 1, "{raw}");
    assert_eq!(ev[0]["trigger"], "idle");
    assert!(
        raw.rfind("\"model_call\"").unwrap() < raw.find("\"compaction\"").unwrap(),
        "{raw}"
    );
    assert!(!raw.contains("IDLE-SECRET-SUMMARY-TEXT"));
    assert!(!log_text().contains("IDLE-SECRET-SUMMARY-TEXT"));
}

// ================================================================ 長對話的上下文清理

async fn first_request_with(editing: ContextEditingConfig, kind: ProviderKind) -> MessagesRequest {
    let h = harness().await;
    let p = Fake::new(kind);
    let l = AgentLoop::new(Arc::new(p.clone()), h.store.clone(), pricing(), h.limits)
        .with_context_editing(context_editing_from_config(&editing));
    p.turn("A", 1_000);
    let out = l.run(h.input("k-ce", "Q", vec![])).await;
    assert!(out.result.is_success());
    p.turns().pop().unwrap()
}

#[tokio::test]
async fn default_context_editing_keeps_all_thinking() {
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let req = first_request_with(ContextEditingConfig::default(), kind).await;
        let body = wire_body(kind, &req).unwrap();
        let edits = body["context_management"]["edits"].as_array().unwrap();
        assert_eq!(
            edits[0],
            json!({"type": "clear_thinking_20251015", "keep": "all"}),
            "{kind:?}: listed first, keeps all"
        );
        assert_eq!(edits[1]["type"], "clear_tool_uses_20250919");
    }
}

#[tokio::test]
async fn configured_thinking_turns_are_sent() {
    let req = first_request_with(
        ContextEditingConfig {
            keep_thinking_turns: Some(2),
            ..Default::default()
        },
        ProviderKind::Bedrock,
    )
    .await;
    let body = wire_body(ProviderKind::Bedrock, &req).unwrap();
    assert_eq!(
        body["context_management"]["edits"][0],
        json!({"type": "clear_thinking_20251015",
               "keep": {"type": "thinking_turns", "value": 2}})
    );
}

#[tokio::test]
async fn disabled_context_editing_sends_nothing() {
    let req = first_request_with(
        ContextEditingConfig {
            enabled: false,
            ..Default::default()
        },
        ProviderKind::Anthropic,
    )
    .await;
    assert!(req.context_editing.is_none());
    assert!(!req.sends_context_management());
    let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
    assert!(body.get("context_management").is_none(), "{body}");
    assert!(
        !req.anthropic_beta()
            .is_some_and(|b| b.contains("context-management")),
        "no context management beta"
    );
}
