//! Blind acceptance tests (compaction-platform-summary), loop side, from the
//! spec deltas only:
//! - agent-runtime 「長對話壓縮」 (MODIFIED, every scenario)
//! - usage-metering 「每次模型呼叫都計量」 (MODIFIED, compaction scenarios +
//!   call kind of older records)
//! - model-provider 「更換模型家族後延續對話」 (MODIFIED, compaction scenarios)
//!
//! Focus: the summary model defaults to the run's model, which on platform
//! credentials is the platform model (not the agent's saved model); a
//! separately configured summary model is metered with its own price and
//! falls back to the run's model in the same compaction.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use agents_agent_loop::compaction::{is_cached_summary_request, is_summary_request};
use agents_agent_loop::{
    AgentLoop, BudgetGuard, InputImage, MessageContext, PlatformResolver, Pricing,
    ProviderResolver, ResolvedProvider, RunInput, RunOutcome, TenantKeyRef,
};
use agents_core::PlatformModel;
use agents_core::agent::Effort;
use agents_core::config::{CompactionConfig, PlatformPrice, PricingEntry, ProviderKind as PK};
use agents_core::sandbox::ToolSandbox;
use agents_core::{AgentSpec, RunId, TenantId};
use agents_model::{
    CreateOutcome, MessagesRequest, MessagesResponse, ModelProvider, OpenAiProvider, ProviderError,
    ProviderKind, ProviderSet, StopReason, Usage,
};
use agents_store::{
    CompactionKind, CompactionRecord, ConversationId, CredentialSource, KeyProvider, NewCompaction,
    StoreError,
};
use async_trait::async_trait;
use common::openai::{FakeOpenAi, PLATFORM_OPENAI_KEY, input_items};
use common::{Harness, thread};
use serde_json::{Value, json};

/// What the agent saved (never used on platform credentials).
const SAVED: &str = "claude-opus-5-5";
/// The platform model.
const PLATFORM: &str = "claude-sonnet-5";
/// A separately configured summary model.
const HAIKU: &str = "claude-haiku-4-5";
const GPT: &str = "gpt-6.1-terra";
const PREFIX: &str = "[先前對話摘要]\n";
const SUM: &str = "PS-SUMMARY-9x7: user likes oolong; drive file PS-DRV-77";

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

struct Comp {
    gate: Option<Arc<tokio::sync::Semaphore>>,
    outcome: CreateOutcome,
}

#[derive(Default)]
struct St {
    turns: VecDeque<CreateOutcome>,
    comps: VecDeque<Comp>,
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
    fn turn(&self, text: &str, u: Usage) {
        self.s.lock().unwrap().turns.push_back(CreateOutcome {
            result: Ok(resp(text, StopReason::EndTurn, u)),
            attempts: vec![u],
        });
    }
    fn comp(&self, o: CreateOutcome) {
        self.s.lock().unwrap().comps.push_back(Comp {
            gate: None,
            outcome: o,
        });
    }
    fn comp_gated(&self, o: CreateOutcome) -> Arc<tokio::sync::Semaphore> {
        let g = Arc::new(tokio::sync::Semaphore::new(0));
        self.s.lock().unwrap().comps.push_back(Comp {
            gate: Some(g.clone()),
            outcome: o,
        });
        g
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
    async fn wait_comp_requests(&self, n: usize) {
        for _ in 0..500 {
            if self.comps().len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("expected {n} summary requests, got {}", self.comps().len());
    }
}

#[async_trait]
impl ModelProvider for Fake {
    fn kind(&self) -> ProviderKind {
        self.kind
    }
    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        let comp = is_summary_request(req);
        let (c, t) = {
            let mut s = self.s.lock().unwrap();
            s.reqs.push(req.clone());
            if comp {
                (s.comps.pop_front(), None)
            } else {
                (None, s.turns.pop_front())
            }
        };
        let none = || CreateOutcome {
            result: Err(ProviderError::Other("fake: nothing scripted".into())),
            attempts: vec![],
        };
        if comp {
            match c {
                Some(c) => {
                    if let Some(g) = c.gate {
                        let _p = g.acquire().await.unwrap();
                    }
                    c.outcome
                }
                None => none(),
            }
        } else {
            t.unwrap_or_else(none)
        }
    }
}

// ================================================================ helpers

fn usage(i: u64, o: u64) -> Usage {
    Usage {
        input_tokens: i,
        output_tokens: o,
        ..Usage::default()
    }
}

fn resp(text: &str, stop: StopReason, u: Usage) -> MessagesResponse {
    MessagesResponse {
        id: "msg_ps".into(),
        model: PLATFORM.into(),
        content: if text.is_empty() {
            vec![]
        } else {
            vec![json!({"type": "text", "text": text})]
        },
        stop_reason: stop,
        usage: u,
        applied_edits: Vec::new(),
    }
}

/// A summary answer, 80,000 in / 3,000 out.
fn summary_ok(text: &str) -> CreateOutcome {
    let u = usage(80_000, 3_000);
    CreateOutcome {
        result: Ok(resp(text, StopReason::EndTurn, u)),
        attempts: vec![u],
    }
}

/// A refusal, 80,000 in / 10 out.
fn summary_refused() -> CreateOutcome {
    let u = usage(80_000, 10);
    CreateOutcome {
        result: Ok(resp("", StopReason::Refusal, u)),
        attempts: vec![u],
    }
}

/// The provider rejects the request: the prompt does not fit the model.
fn summary_too_long(attempts: Vec<Usage>) -> CreateOutcome {
    CreateOutcome {
        result: Err(ProviderError::ContextTooLong(
            "prompt is too long: 260000 tokens > 200000 maximum".into(),
        )),
        attempts,
    }
}

fn entry(kind: PK, model: &str, i: u64, o: u64) -> PricingEntry {
    PricingEntry {
        provider: kind,
        model: model.into(),
        input_per_mtok_micros: i,
        output_per_mtok_micros: o,
        cache_write_per_mtok_micros: 0,
        cache_read_per_mtok_micros: 0,
    }
}

/// Platform table: only the platform model, $3 / $15 per Mtok.
fn platform_pricing() -> Pricing {
    Pricing::new(vec![
        entry(PK::Anthropic, PLATFORM, 3_000_000, 15_000_000),
        entry(PK::Bedrock, PLATFORM, 3_000_000, 15_000_000),
    ])
}

/// sonnet 80,000 x $3 + 3,000 x $15 = $0.285
const SONNET_SUMMARY_COST: i64 = 285_000;

fn cfg() -> CompactionConfig {
    CompactionConfig {
        enabled: true,
        trigger_prompt_tokens: 60_000,
        keep_recent_runs: 1,
        max_tokens: 8_192,
        // Not about the benefit gate (compaction-summary-size D2).
        min_summarized_tokens: 0,
        ..Default::default()
    }
}

/// `[model_provider.compaction] model = "claude-haiku-4-5"` with its price
/// ($1 / $5 per Mtok).
fn cfg_haiku() -> CompactionConfig {
    CompactionConfig {
        model: Some(HAIKU.into()),
        price: Some(PlatformPrice {
            input_per_mtok_micros: 1_000_000,
            output_per_mtok_micros: 5_000_000,
            cache_write_per_mtok_micros: 1_250_000,
            cache_read_per_mtok_micros: 100_000,
        }),
        ..cfg()
    }
}

async fn harness() -> Harness {
    let _ = logs();
    let mut h = Harness::new().await;
    h.agent.model = SAVED.into();
    h
}

/// The daemon's shape: platform provider + platform model + compaction.
fn platform_loop(h: &Harness, p: &Fake, c: Option<CompactionConfig>) -> AgentLoop {
    AgentLoop::new(
        Arc::new(p.clone()),
        h.store.clone(),
        platform_pricing(),
        h.limits,
    )
    .with_platform_model(PlatformModel {
        model: PLATFORM.into(),
        effort: Effort::Medium,
    })
    .with_compaction(c)
}

fn input<'a>(h: &'a Harness, agent: &'a AgentSpec, key: &str, text: &str) -> RunInput<'a> {
    input_img(h, agent, RunId::new(), key, text, vec![])
}

fn input_img<'a>(
    h: &'a Harness,
    agent: &'a AgentSpec,
    run_id: RunId,
    key: &str,
    text: &str,
    images: Vec<InputImage>,
) -> RunInput<'a> {
    RunInput {
        agent,
        run_id,
        conversation: thread(key),
        user_text: text.into(),
        context: MessageContext {
            sent_at: None,
            user_name: Some("tester".into()),
            images,
            skill_edits: None,
            timezone: None,
        },
        tools: vec![],
        observer: None,
        skills: Vec::new(),
        trace: None,
        sandbox: Arc::new(h.sandbox.clone()) as Arc<dyn ToolSandbox>,
    }
}

async fn go(l: &AgentLoop, i: RunInput<'_>) -> RunOutcome {
    let out = tokio::time::timeout(Duration::from_secs(10), l.run(i))
        .await
        .expect("a run never waits for a background compaction");
    assert!(out.result.is_success(), "{:?}", out.result);
    out
}

async fn run(h: &Harness, l: &AgentLoop, key: &str, text: &str) -> RunOutcome {
    go(l, input(h, &h.agent, key, text)).await
}

async fn settle(l: &AgentLoop) {
    tokio::time::timeout(Duration::from_secs(10), l.wait_for_compactions())
        .await
        .expect("compactions finish");
}

/// Run 1 small (OLD-Q / OLD-A), run 2 ends at 90,000 prompt tokens
/// (KEPT-Q / KEPT-A). Returns run 2's outcome and id.
async fn long_conversation(h: &Harness, p: &Fake, l: &AgentLoop, key: &str) -> (RunOutcome, RunId) {
    p.turn("OLD-A-reply", usage(1_000, 10));
    run(h, l, key, "OLD-Q-question").await;
    p.turn("KEPT-A-reply", usage(90_000, 10));
    let id = RunId::new();
    let out = go(
        l,
        input_img(h, &h.agent, id, key, "KEPT-Q-question", vec![]),
    )
    .await;
    (out, id)
}

fn js(v: &Value) -> String {
    serde_json::to_string(v).unwrap()
}

fn text_of(r: &MessagesRequest) -> String {
    js(&Value::Array(r.messages.clone()))
}

/// Summaries sent as `[先前對話摘要]\n…` user text: (message index, summary).
/// Also checks no provider compaction block / beta is sent.
fn summaries(r: &MessagesRequest) -> Vec<(usize, String)> {
    let t = text_of(r);
    assert!(!t.contains("\"type\":\"compaction\""), "{t}");
    assert!(r.compaction.is_none(), "no provider compaction parameter");
    assert!(
        !r.anthropic_beta()
            .is_some_and(|b| b.contains("compact-2026-09-04")),
        "no compaction beta"
    );
    let mut out = vec![];
    for (i, m) in r.messages.iter().enumerate() {
        for b in m["content"].as_array().into_iter().flatten() {
            if let Some(s) = b["text"].as_str().and_then(|t| t.strip_prefix(PREFIX)) {
                assert_eq!(m["role"], "user", "the summary is user text");
                out.push((i, s.to_owned()));
            }
        }
    }
    out
}

/// Asserts `r` starts with exactly one summary `want`, the most recent run
/// verbatim after it, and none of the summarised run.
fn assert_compacted(r: &MessagesRequest, want: &str) {
    let s = summaries(r);
    assert_eq!(s.len(), 1, "exactly one summary: {}", text_of(r));
    assert_eq!(s[0].0, 0, "summary first: {}", text_of(r));
    assert_eq!(s[0].1, want);
    let t = text_of(r);
    assert!(
        !t.contains("OLD-Q-question") && !t.contains("OLD-A-reply"),
        "{t}"
    );
    let (a, b, c) = (
        t.find(want).unwrap(),
        t.find("KEPT-Q-question").expect("kept run sent"),
        t.find("KEPT-A-reply").expect("kept reply sent"),
    );
    assert!(a < b && b < c, "summary, then the kept run: {t}");
    let roles: Vec<&str> = r
        .messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    for w in roles.windows(2) {
        assert_ne!(w[0], w[1], "roles alternate: {roles:?}");
    }
    assert_eq!(roles[0], "user");
}

async fn latest(h: &Harness, c: ConversationId) -> Option<CompactionRecord> {
    h.store
        .test_agent_store(&h.agent.id)
        .await
        .latest_usable_compaction(c)
        .await
        .unwrap()
}

async fn pool(h: &Harness) -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect(&format!("sqlite://{}", h.db_path().display()))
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

#[derive(Debug, sqlx::FromRow)]
struct Row {
    run_id: String,
    conversation_id: Option<String>,
    provider: String,
    model: String,
    call_kind: String,
    credential_source: String,
    input_tokens: i64,
    output_tokens: i64,
    cost_micros: i64,
}

async fn rows(h: &Harness) -> Vec<Row> {
    let p = pool(h).await;
    let r = sqlx::query_as(
        "SELECT run_id, conversation_id, provider, model, call_kind, credential_source,
                input_tokens, output_tokens, cost_micros FROM model_usage ORDER BY id",
    )
    .fetch_all(&p)
    .await
    .unwrap();
    p.close().await;
    r
}

async fn comp_rows(h: &Harness) -> Vec<Row> {
    rows(h)
        .await
        .into_iter()
        .filter(|r| r.call_kind == "compaction")
        .collect()
}

// ================================================================ 長對話被壓縮 (platform model default)

#[tokio::test]
async fn long_conversation_is_compacted_with_the_platform_model_by_default() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    p.comp(summary_ok(SUM));
    let (second, _) = long_conversation(&h, &p, &l, "k-default").await;
    // The reply was sent before the compaction finished (go() has a
    // timeout and the run returned); now let the background work finish.
    settle(&l).await;

    let comps = p.comps();
    assert_eq!(comps.len(), 1, "one summary request");
    assert_eq!(
        comps[0].model, PLATFORM,
        "default summary model = the run's model = the platform model (not the saved {SAVED})"
    );
    assert!(text_of(&comps[0]).contains("OLD-Q-question"));
    assert!(comps[0].tools.is_empty(), "summary request offers no tools");
    // The run's turns used the platform model too.
    assert!(p.turns().iter().all(|r| r.model == PLATFORM));

    p.turn("NEXT-A-reply", usage(10_000, 10));
    let third = run(&h, &l, "k-default", "NEXT-Q-question").await;
    assert_eq!(third.conversation_id, second.conversation_id);
    let last = p.turns().pop().unwrap();
    assert_compacted(&last, SUM);
    assert!(text_of(&last).contains("NEXT-Q-question"));

    let rec = latest(&h, second.conversation_id.unwrap()).await.unwrap();
    assert_eq!(rec.kind, CompactionKind::Platform);
    assert_eq!(rec.block, json!({"type": "text", "text": SUM}));
    assert_eq!(rec.model, PLATFORM);
    assert_eq!(rec.prompt_tokens_before, 90_000);
}

#[tokio::test]
async fn bedrock_platform_runs_summarise_with_the_platform_model() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Bedrock);
    let l = platform_loop(&h, &p, Some(cfg()));
    p.comp(summary_ok(SUM));
    long_conversation(&h, &p, &l, "k-bedrock").await;
    settle(&l).await;
    let comps = p.comps();
    assert_eq!(comps.len(), 1);
    assert_eq!(comps[0].model, PLATFORM);
    let c = comp_rows(&h).await;
    assert_eq!(c.len(), 1, "{c:#?}");
    assert_eq!(c[0].provider, "bedrock");
    assert_eq!(c[0].model, PLATFORM);
    assert_eq!(c[0].cost_micros, SONNET_SUMMARY_COST);
}

// ================================================================ 未達門檻

#[tokio::test]
async fn below_threshold_sends_full_history() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    p.turn("OLD-A-reply", usage(1_000, 10));
    run(&h, &l, "k-below", "OLD-Q-question").await;
    p.turn("KEPT-A-reply", usage(59_999, 10));
    run(&h, &l, "k-below", "KEPT-Q-question").await;
    settle(&l).await;
    assert!(p.comps().is_empty());
    p.turn("NEXT-A-reply", usage(1_000, 10));
    run(&h, &l, "k-below", "NEXT-Q-question").await;
    let last = p.turns().pop().unwrap();
    assert!(summaries(&last).is_empty());
    assert!(text_of(&last).contains("OLD-Q-question"));
    assert_eq!(count_compactions(&h).await, 0);
    assert!(comp_rows(&h).await.is_empty());
}

// ================================================================ 再次壓縮

#[tokio::test]
async fn recompaction_folds_the_old_summary_and_only_the_newest_is_sent() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    p.comp(summary_ok("PS-SUM-A-first"));
    long_conversation(&h, &p, &l, "k-re").await;
    settle(&l).await;

    p.comp(summary_ok("PS-SUM-B-second"));
    p.turn("THIRD-A-reply", usage(95_000, 10));
    run(&h, &l, "k-re", "THIRD-Q-question").await;
    settle(&l).await;
    let comps = p.comps();
    assert_eq!(comps.len(), 2);
    assert_eq!(comps[1].model, PLATFORM);
    let t = text_of(&comps[1]);
    assert!(t.contains("PS-SUM-A-first"), "old summary folded in: {t}");
    assert!(t.contains("KEPT-Q-question"), "messages after it: {t}");

    p.turn("FOURTH-A-reply", usage(1_000, 10));
    run(&h, &l, "k-re", "FOURTH-Q-question").await;
    let last = p.turns().pop().unwrap();
    let s = summaries(&last);
    assert_eq!(s.len(), 1, "{}", text_of(&last));
    assert_eq!(s[0], (0, "PS-SUM-B-second".to_owned()));
    let t = text_of(&last);
    assert!(!t.contains("PS-SUM-A-first"));
    assert!(t.contains("THIRD-Q-question") && t.contains("FOURTH-Q-question"));
    assert!(!t.contains("KEPT-Q-question"), "now covered: {t}");
}

// ================================================================ 壓縮進行中收到新訊息

#[tokio::test]
async fn new_message_during_compaction_does_not_wait() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    let gate = p.comp_gated(summary_ok(SUM));
    long_conversation(&h, &p, &l, "k-during").await;
    p.wait_comp_requests(1).await;

    // The compaction is held open; the next run proceeds immediately.
    p.turn("DURING-A-reply", usage(5_000, 10));
    run(&h, &l, "k-during", "DURING-Q-question").await;
    let during = p.turns().pop().unwrap();
    assert!(
        summaries(&during).is_empty(),
        "uses the history available now"
    );
    assert!(text_of(&during).contains("OLD-Q-question"));

    gate.add_permits(1);
    settle(&l).await;
    p.turn("AFTER-A-reply", usage(5_000, 10));
    run(&h, &l, "k-during", "AFTER-Q-question").await;
    let after = p.turns().pop().unwrap();
    assert_compacted(&after, SUM);
    let t = text_of(&after);
    let (a, b, c) = (
        t.find("KEPT-Q-question").unwrap(),
        t.find("DURING-Q-question")
            .expect("saved after start stays verbatim"),
        t.find("AFTER-Q-question").unwrap(),
    );
    assert!(a < b && b < c, "{t}");
    assert!(t.contains("DURING-A-reply"));
}

// ================================================================ 壓縮失敗

async fn assert_unchanged_after_failure(h: &Harness, p: &Fake, l: &AgentLoop, key: &str) {
    p.turn("NEXT-A-reply", usage(1_000, 10));
    let out = run(h, l, key, "NEXT-Q-question").await;
    let reply = format!("{:?}", out.result);
    assert!(
        reply.contains("NEXT-A-reply"),
        "user gets the normal reply: {reply}"
    );
    let last = p.turns().pop().unwrap();
    assert!(summaries(&last).is_empty());
    assert!(text_of(&last).contains("OLD-Q-question"), "full history");
    assert_eq!(count_compactions(h).await, 0);
}

#[tokio::test]
async fn failed_default_summary_leaves_conversation_unchanged() {
    for (key, outcome) in [
        ("k-fail-refuse", summary_refused()),
        (
            "k-fail-error",
            CreateOutcome {
                result: Err(ProviderError::Transient {
                    retry_after: None,
                    message: "timeout".into(),
                }),
                attempts: vec![],
            },
        ),
    ] {
        let h = harness().await;
        let p = Fake::new(ProviderKind::Anthropic);
        let l = platform_loop(&h, &p, Some(cfg()));
        p.comp(outcome);
        long_conversation(&h, &p, &l, key).await;
        settle(&l).await;
        assert_eq!(p.comps().len(), 1, "{key}: no configured fallback to try");
        assert_unchanged_after_failure(&h, &p, &l, key).await;
    }
}

#[tokio::test]
async fn failed_configured_and_fallback_summary_leaves_conversation_unchanged() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg_haiku()));
    p.comp(summary_refused());
    p.comp(summary_refused());
    long_conversation(&h, &p, &l, "k-fail-both").await;
    settle(&l).await;
    let models: Vec<String> = p.comps().into_iter().map(|r| r.model).collect();
    assert_eq!(models, vec![HAIKU.to_owned(), PLATFORM.to_owned()]);
    assert_unchanged_after_failure(&h, &p, &l, "k-fail-both").await;
    // Both refusals reported usage: both are metered.
    let c = comp_rows(&h).await;
    assert_eq!(c.len(), 2, "{c:#?}");
}

// ================================================================ 另外指定的摘要模型 / 壓縮改用執行模型

#[tokio::test]
async fn configured_summary_model_is_used_and_metered_with_its_price() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg_haiku()));
    p.comp(summary_ok(SUM));
    let (second, run2) = long_conversation(&h, &p, &l, "k-haiku").await;
    settle(&l).await;
    let comps = p.comps();
    assert_eq!(comps.len(), 1);
    assert_eq!(comps[0].model, HAIKU);

    let c = comp_rows(&h).await;
    assert_eq!(c.len(), 1, "{c:#?}");
    assert_eq!(c[0].model, HAIKU);
    assert_eq!(c[0].run_id, run2.to_string());
    assert_eq!(
        c[0].conversation_id.as_deref(),
        Some(second.conversation_id.unwrap().to_string().as_str())
    );
    // 80,000 x $1 + 3,000 x $5 = $0.095
    assert_eq!(c[0].cost_micros, 95_000);
    // Haiku is not a platform model: ordinary turns stay on the platform model.
    assert!(
        rows(&h)
            .await
            .iter()
            .filter(|r| r.call_kind == "turn")
            .all(|r| r.model == PLATFORM)
    );

    p.turn("NEXT-A-reply", usage(1_000, 10));
    run(&h, &l, "k-haiku", "NEXT-Q-question").await;
    let last = p.turns().pop().unwrap();
    assert_eq!(last.model, PLATFORM);
    assert_compacted(&last, SUM);
}

#[tokio::test]
async fn configured_model_context_too_long_falls_back_to_run_model_in_same_compaction() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg_haiku()));
    // The rejected call still reported some usage (metered).
    p.comp(summary_too_long(vec![usage(1_200, 0)]));
    p.comp(summary_ok(SUM));
    let (second, run2) = long_conversation(&h, &p, &l, "k-ctx").await;
    settle(&l).await;
    let models: Vec<String> = p.comps().into_iter().map(|r| r.model).collect();
    assert_eq!(models, vec![HAIKU.to_owned(), PLATFORM.to_owned()]);
    // Haiku got the transcript; the run's model retries with the run's
    // last request, which its cache holds (idle-warm-compaction D1).
    let comps = p.comps();
    assert!(!is_cached_summary_request(&comps[0]));
    assert!(is_cached_summary_request(&comps[1]));
    let last_turn = p.turns().pop().unwrap();
    assert_eq!(
        comps[1].messages[..last_turn.messages.len()],
        last_turn.messages[..],
        "the retry repeats the run's last request"
    );

    let c = comp_rows(&h).await;
    assert_eq!(c.len(), 2, "both calls metered: {c:#?}");
    assert_eq!(c[0].model, HAIKU);
    assert_eq!(c[0].input_tokens, 1_200);
    assert_eq!(c[0].cost_micros, 1_200, "1,200 x $1/Mtok");
    assert_eq!(c[1].model, PLATFORM);
    assert_eq!(c[1].cost_micros, SONNET_SUMMARY_COST, "platform price");
    assert!(c.iter().all(|r| r.run_id == run2.to_string()));

    let rec = latest(&h, second.conversation_id.unwrap()).await.unwrap();
    assert_eq!(rec.model, PLATFORM);
    p.turn("NEXT-A-reply", usage(1_000, 10));
    run(&h, &l, "k-ctx", "NEXT-Q-question").await;
    assert_compacted(&p.turns().pop().unwrap(), SUM);
}

#[tokio::test]
async fn configured_model_rejection_without_usage_still_falls_back() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg_haiku()));
    p.comp(summary_too_long(vec![]));
    p.comp(summary_ok(SUM));
    let (second, _) = long_conversation(&h, &p, &l, "k-ctx0").await;
    settle(&l).await;
    let models: Vec<String> = p.comps().into_iter().map(|r| r.model).collect();
    assert_eq!(models, vec![HAIKU.to_owned(), PLATFORM.to_owned()]);
    assert!(latest(&h, second.conversation_id.unwrap()).await.is_some());
    let c = comp_rows(&h).await;
    assert!(
        c.iter()
            .any(|r| r.model == PLATFORM && r.cost_micros == SONNET_SUMMARY_COST)
    );
}

#[tokio::test]
async fn configured_model_refusal_falls_back_and_both_calls_have_records() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg_haiku()));
    p.comp(summary_refused());
    p.comp(summary_ok(SUM));
    long_conversation(&h, &p, &l, "k-refuse-fb").await;
    settle(&l).await;
    let c = comp_rows(&h).await;
    assert_eq!(c.len(), 2, "{c:#?}");
    assert_eq!(
        (c[0].model.as_str(), c[1].model.as_str()),
        (HAIKU, PLATFORM)
    );
    // 80,000 x $1 + 10 x $5 = 80,050
    assert_eq!(c[0].cost_micros, 80_050);
    assert_eq!(c[1].cost_micros, SONNET_SUMMARY_COST);
    assert!(c.iter().all(|r| r.credential_source == "platform"));
}

// ================================================================ 壓縮呼叫 (metering) / 壓縮計入額度

#[derive(Default)]
struct Guard {
    armed: AtomicBool,
    exhausted: AtomicBool,
    costs: Mutex<Vec<u64>>,
}

#[async_trait]
impl BudgetGuard for Guard {
    async fn allows(&self, _a: &AgentSpec) -> bool {
        !self.exhausted.load(Ordering::SeqCst)
    }
    async fn recorded(&self, _a: &AgentSpec, cost: u64) {
        self.costs.lock().unwrap().push(cost);
        if self.armed.load(Ordering::SeqCst) {
            self.exhausted.store(true, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn compaction_call_metered_with_platform_model_and_platform_price() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let g = Arc::new(Guard::default());
    let l = platform_loop(&h, &p, Some(cfg())).with_budget(g.clone());
    p.comp(summary_ok(SUM));
    let (second, run2) = long_conversation(&h, &p, &l, "k-meter").await;
    settle(&l).await;

    let all = rows(&h).await;
    assert_eq!(all.len(), 3, "{all:#?}");
    let c: Vec<&Row> = all.iter().filter(|r| r.call_kind == "compaction").collect();
    assert_eq!(c.len(), 1, "{all:#?}");
    let c = c[0];
    assert_eq!(c.run_id, run2.to_string());
    assert_eq!(
        c.conversation_id.as_deref(),
        Some(second.conversation_id.unwrap().to_string().as_str())
    );
    assert_eq!(c.provider, "anthropic");
    assert_eq!(c.model, PLATFORM, "the platform model, not {SAVED}");
    assert_eq!(c.credential_source, "platform");
    assert_eq!((c.input_tokens, c.output_tokens), (80_000, 3_000));
    assert_eq!(c.cost_micros, SONNET_SUMMARY_COST);

    // 壓縮計入額度
    assert!(
        g.costs
            .lock()
            .unwrap()
            .contains(&(SONNET_SUMMARY_COST as u64))
    );
    let month = h
        .store
        .tenant(h.agent.tenant_id)
        .month_usage(chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(month.calls, 3);
    assert_eq!(
        month.cost_micros,
        all.iter().map(|r| r.cost_micros as u64).sum::<u64>()
    );
    // The agent row id must match the tenant/agent of the run.
    let p2 = pool(&h).await;
    let slug: String = sqlx::query_scalar(
        "SELECT a.slug FROM model_usage u JOIN agents a ON a.agent_key = u.agent_key
         WHERE u.call_kind = 'compaction'",
    )
    .fetch_one(&p2)
    .await
    .unwrap();
    p2.close().await;
    assert_eq!(slug, h.agent.id.as_str());
}

#[tokio::test]
async fn configured_summary_model_cost_counts_towards_quota() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let g = Arc::new(Guard::default());
    let l = platform_loop(&h, &p, Some(cfg_haiku())).with_budget(g.clone());
    p.comp(summary_ok(SUM));
    long_conversation(&h, &p, &l, "k-quota-haiku").await;
    settle(&l).await;
    assert!(g.costs.lock().unwrap().contains(&95_000), "{:?}", g.costs);
}

// ================================================================ 額度用盡不壓縮

#[tokio::test]
async fn exhausted_quota_means_no_compaction_call() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let g = Arc::new(Guard::default());
    let l = platform_loop(&h, &p, Some(cfg_haiku())).with_budget(g.clone());
    p.comp(summary_ok(SUM));
    p.turn("OLD-A-reply", usage(1_000, 10));
    run(&h, &l, "k-quota", "OLD-Q-question").await;
    g.armed.store(true, Ordering::SeqCst);
    p.turn("KEPT-A-reply", usage(90_000, 10));
    run(&h, &l, "k-quota", "KEPT-Q-question").await;
    settle(&l).await;
    assert!(g.exhausted.load(Ordering::SeqCst));
    assert!(
        p.comps().is_empty(),
        "no compaction call when quota is used up"
    );
    assert!(comp_rows(&h).await.is_empty());
}

// ================================================================ 摘要含少數亂碼

#[tokio::test]
async fn summary_with_replacement_chars_is_kept_and_only_counted_in_logs() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    let garbled =
        "PS-GARBLED-q3z 使用者喜歡\u{FFFD}\u{FFFD}茶 \u{FFFD}a\u{FFFD}b\u{FFFD}c\u{FFFD}d\u{FFFD}";
    assert_eq!(garbled.matches('\u{FFFD}').count(), 7);
    p.comp(summary_ok(garbled));
    let (second, _) = long_conversation(&h, &p, &l, "k-fffd").await;
    settle(&l).await;
    let rec = latest(&h, second.conversation_id.unwrap())
        .await
        .expect("saved despite U+FFFD");
    assert_eq!(rec.block, json!({"type": "text", "text": garbled}));

    p.turn("NEXT-A-reply", usage(1_000, 10));
    run(&h, &l, "k-fffd", "NEXT-Q-question").await;
    assert_compacted(&p.turns().pop().unwrap(), garbled);

    let logs = log_text();
    assert!(
        !logs.contains("PS-GARBLED-q3z"),
        "no summary content in logs"
    );
    assert!(!logs.contains("使用者喜歡"), "no summary content in logs");
    let counted = logs.lines().any(|line| {
        let lower = line.to_lowercase();
        (lower.contains("fffd") || lower.contains("replacement") || lower.contains("亂碼"))
            && (line.contains("=7 ") || line.ends_with("=7") || line.contains(": 7"))
    });
    assert!(
        counted,
        "a log line reports the 7 replacement characters; logs:\n{}",
        logs.lines()
            .filter(|l| l.to_lowercase().contains("compact") || l.to_lowercase().contains("summar"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

// ================================================================ 摘要無法再使用

/// agent-runtime「摘要無法再使用」: a provider summary from before platform
/// summaries is sent as text (no signature) until a platform summary
/// replaces it.
#[tokio::test]
async fn provider_summary_from_before_is_used_as_text_until_next_platform_summary() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    p.turn("OLD-A-reply", usage(1_000, 10));
    let first = run(&h, &l, "k-legacy", "OLD-Q-question").await;
    p.turn("KEPT-A-reply", usage(1_000, 10));
    run(&h, &l, "k-legacy", "KEPT-Q-question").await;
    let conv = first.conversation_id.unwrap();
    let hist = h.history(conv).await;
    let kept_seq = hist
        .iter()
        .find(|m| js(&m.content).contains("KEPT-Q-question"))
        .unwrap()
        .seq;
    // A provider compaction block stored before platform summaries.
    let a = h.store.test_agent_store(&h.agent.id).await;
    a.insert_compaction(&NewCompaction {
        conversation_id: conv,
        through_seq: kept_seq - 1,
        kind: CompactionKind::Provider,
        block: json!({"type": "compaction", "content": "LEGACY-PROVIDER-SUMMARY",
                      "signature": "LEGACY-SIG"}),
        model: SAVED.into(),
        prompt_tokens_before: 70_000,
        trigger: agents_store::CompactionTrigger::Threshold,
        prefix_read_at: None,
        kept_tool_results: None,
    })
    .await
    .unwrap();
    assert!(
        latest(&h, conv).await.is_some(),
        "provider record is usable"
    );

    // Below threshold: the legacy summary text leads, without its signature.
    p.turn("THIRD-A-reply", usage(1_000, 10));
    run(&h, &l, "k-legacy", "THIRD-Q-question").await;
    let r = p.turns().pop().unwrap();
    assert_eq!(
        summaries(&r),
        vec![(0, "LEGACY-PROVIDER-SUMMARY".to_owned())],
        "{}",
        text_of(&r)
    );
    let t = text_of(&r);
    assert!(!t.contains("LEGACY-SIG"), "{t}");
    assert!(
        !t.contains("OLD-Q-question"),
        "summarized message not sent: {t}"
    );
    assert!(t.contains("KEPT-Q-question"), "kept tail: {t}");

    // Reaches the threshold: a new platform summary is used from then on.
    p.comp(summary_ok(SUM));
    p.turn("FOURTH-A-reply", usage(90_000, 10));
    run(&h, &l, "k-legacy", "FOURTH-Q-question").await;
    settle(&l).await;
    assert_eq!(p.comps().len(), 1);
    let rec = latest(&h, conv).await.expect("new platform summary");
    assert_eq!(rec.kind, CompactionKind::Platform);
    p.turn("FIFTH-A-reply", usage(1_000, 10));
    run(&h, &l, "k-legacy", "FIFTH-Q-question").await;
    let r = p.turns().pop().unwrap();
    let s = summaries(&r);
    assert_eq!(s, vec![(0, SUM.to_owned())], "{}", text_of(&r));
    let t = text_of(&r);
    assert!(!t.contains("LEGACY-PROVIDER-SUMMARY") && !t.contains("OLD-Q-question"));
    assert!(t.contains("FOURTH-Q-question"));
}

/// agent-runtime「損壞的 provider 摘要」: a provider summary marked unusable
/// or with U+FFFD is not used; with nothing else, the full history is sent.
#[tokio::test]
async fn broken_provider_summaries_are_not_used() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    p.turn("OLD-A-reply", usage(1_000, 10));
    let first = run(&h, &l, "k-broken", "OLD-Q-question").await;
    p.turn("KEPT-A-reply", usage(1_000, 10));
    run(&h, &l, "k-broken", "KEPT-Q-question").await;
    let conv = first.conversation_id.unwrap();
    let hist = h.history(conv).await;
    let kept_seq = hist
        .iter()
        .find(|m| js(&m.content).contains("KEPT-Q-question"))
        .unwrap()
        .seq;
    let a = h.store.test_agent_store(&h.agent.id).await;
    let insert = |content: &str| NewCompaction {
        conversation_id: conv,
        through_seq: kept_seq - 1,
        kind: CompactionKind::Provider,
        block: json!({"type": "compaction", "content": content, "signature": "S"}),
        model: SAVED.into(),
        prompt_tokens_before: 70_000,
        trigger: agents_store::CompactionTrigger::Threshold,
        prefix_read_at: None,
        kept_tool_results: None,
    };
    let marked = a
        .insert_compaction(&insert("MARKED-SUMMARY"))
        .await
        .unwrap();
    a.mark_compaction_unusable(marked).await.unwrap();
    a.insert_compaction(&insert("GARBLED-\u{FFFD}-SUMMARY"))
        .await
        .unwrap();
    assert!(latest(&h, conv).await.is_none());

    p.turn("THIRD-A-reply", usage(1_000, 10));
    run(&h, &l, "k-broken", "THIRD-Q-question").await;
    let r = p.turns().pop().unwrap();
    assert!(summaries(&r).is_empty());
    let t = text_of(&r);
    assert!(
        !t.contains("MARKED-SUMMARY") && !t.contains("GARBLED"),
        "{t}"
    );
    assert!(t.contains("OLD-Q-question"), "full history: {t}");
}

// ================================================================ 換模型後的已壓縮對話

fn multi_pricing() -> Pricing {
    Pricing::new(vec![
        entry(PK::Anthropic, SAVED, 5_000_000, 25_000_000),
        entry(PK::Anthropic, PLATFORM, 3_000_000, 15_000_000),
        entry(PK::Anthropic, "claude-haiku-5-5", 1_000_000, 5_000_000),
        entry(PK::OpenAi, GPT, 2_000_000, 8_000_000),
    ])
}

#[tokio::test]
async fn compacted_conversation_answered_by_another_claude_model() {
    let mut h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    // No platform model: the agent's own model decides (switch it).
    let l = AgentLoop::new(
        Arc::new(p.clone()),
        h.store.clone(),
        multi_pricing(),
        h.limits,
    )
    .with_compaction(Some(cfg()));
    p.comp(summary_ok(SUM));
    let (second, _) = long_conversation(&h, &p, &l, "k-switch-claude").await;
    settle(&l).await;
    assert_eq!(p.comps()[0].model, SAVED, "default = the run's model");

    h.agent.model = "claude-haiku-5-5".into();
    p.turn("SWITCHED-A-reply", usage(1_000, 10));
    let third = run(&h, &l, "k-switch-claude", "SWITCHED-Q-question").await;
    assert_eq!(third.conversation_id, second.conversation_id);
    let turns = p.turns();
    let last = turns.last().unwrap();
    assert_eq!(last.model, "claude-haiku-5-5");
    assert_compacted(last, SUM);
    // Exactly one turn request for this run: no retry with the full history.
    let after_switch: Vec<_> = turns
        .iter()
        .filter(|r| text_of(r).contains("SWITCHED-Q-question"))
        .collect();
    assert_eq!(after_switch.len(), 1);
}

#[tokio::test]
async fn compacted_conversation_after_platform_model_change() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    p.comp(summary_ok(SUM));
    long_conversation(&h, &p, &l, "k-switch-platform").await;
    settle(&l).await;
    drop(l);
    // "Restart" with another platform model.
    let l2 = AgentLoop::new(
        Arc::new(p.clone()),
        h.store.clone(),
        multi_pricing(),
        h.limits,
    )
    .with_platform_model(PlatformModel {
        model: "claude-haiku-5-5".into(),
        effort: Effort::Low,
    })
    .with_compaction(Some(cfg()));
    p.turn("NEXT-A-reply", usage(1_000, 10));
    run(&h, &l2, "k-switch-platform", "NEXT-Q-question").await;
    let last = p.turns().pop().unwrap();
    assert_eq!(last.model, "claude-haiku-5-5");
    assert_compacted(&last, SUM);
}

// ================================================================ 營運者關閉

#[tokio::test]
async fn operator_disables_compaction_after_restart() {
    let mut h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let on = platform_loop(&h, &p, Some(cfg()));
    p.comp(summary_ok(SUM));
    let (second, _) = long_conversation(&h, &p, &on, "k-off").await;
    settle(&on).await;
    assert!(latest(&h, second.conversation_id.unwrap()).await.is_some());
    drop(on);
    h.reopen().await;
    let off = platform_loop(
        &h,
        &p,
        Some(CompactionConfig {
            enabled: false,
            ..cfg_haiku()
        }),
    );
    p.comp(summary_ok("PS-SHOULD-NOT-HAPPEN"));
    p.turn("NEXT-A-reply", usage(95_000, 10));
    run(&h, &off, "k-off", "NEXT-Q-question").await;
    settle(&off).await;
    assert_eq!(p.comps().len(), 1, "no new summary");
    let last = p.turns().pop().unwrap();
    assert!(summaries(&last).is_empty(), "stored summary not used");
    assert!(text_of(&last).contains("OLD-Q-question"), "full history");
    assert_eq!(count_compactions(&h).await, 1);
}

// ================================================================ OpenAI provider / tenant keys

/// A resolver handing out one provider on tenant credentials.
struct TenantResolver {
    provider: Arc<dyn ModelProvider>,
    key: KeyProvider,
}

#[async_trait]
impl ProviderResolver for TenantResolver {
    async fn resolve(
        &self,
        _t: TenantId,
        _m: &str,
    ) -> Result<Option<ResolvedProvider>, StoreError> {
        Ok(Some(ResolvedProvider {
            provider: self.provider.clone(),
            source: CredentialSource::Tenant,
            key: Some(TenantKeyRef {
                provider: self.key,
                version: 1,
                marked_invalid: false,
            }),
        }))
    }
    async fn planned_source(
        &self,
        _t: TenantId,
        _m: &str,
    ) -> Result<Option<CredentialSource>, StoreError> {
        Ok(Some(CredentialSource::Tenant))
    }
    fn platform_kind(&self, _f: agents_model::ModelFamily) -> Option<ProviderKind> {
        None
    }
    fn platform(&self, _f: agents_model::ModelFamily) -> Option<ResolvedProvider> {
        None
    }
}

#[tokio::test]
async fn tenant_openai_key_runs_are_never_compacted() {
    let mut h = harness().await;
    h.agent.model = GPT.into();
    let p = Fake::new(ProviderKind::OpenAi);
    let l = AgentLoop::with_resolver(
        Arc::new(TenantResolver {
            provider: Arc::new(p.clone()),
            key: KeyProvider::OpenAi,
        }),
        h.store.clone(),
        multi_pricing(),
        h.limits,
    )
    .with_platform_model(PlatformModel {
        model: PLATFORM.into(),
        effort: Effort::Medium,
    })
    .with_compaction(Some(cfg_haiku()));
    p.comp(summary_ok(SUM));
    long_conversation(&h, &p, &l, "k-openai").await;
    settle(&l).await;
    assert!(p.comps().is_empty(), "no compaction call on OpenAI");
    assert_eq!(count_compactions(&h).await, 0);
    assert!(comp_rows(&h).await.is_empty());
}

#[tokio::test]
async fn tenant_anthropic_key_summarises_with_the_run_model_at_zero_cost() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = AgentLoop::with_resolver(
        Arc::new(TenantResolver {
            provider: Arc::new(p.clone()),
            key: KeyProvider::Anthropic,
        }),
        h.store.clone(),
        platform_pricing(),
        h.limits,
    )
    .with_platform_model(PlatformModel {
        model: PLATFORM.into(),
        effort: Effort::Medium,
    })
    .with_compaction(Some(cfg()));
    p.comp(summary_ok(SUM));
    long_conversation(&h, &p, &l, "k-byok-default").await;
    settle(&l).await;
    let comps = p.comps();
    assert_eq!(comps.len(), 1);
    assert_eq!(
        comps[0].model, SAVED,
        "tenant key: the run's model is the agent's own"
    );
    let c = comp_rows(&h).await;
    assert_eq!(c.len(), 1, "{c:#?}");
    assert_eq!(c[0].model, SAVED);
    assert_eq!(c[0].credential_source, "tenant");
    assert_eq!(c[0].cost_micros, 0);
}

#[tokio::test]
async fn tenant_anthropic_key_uses_configured_model_then_falls_back_at_zero_cost() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = AgentLoop::with_resolver(
        Arc::new(TenantResolver {
            provider: Arc::new(p.clone()),
            key: KeyProvider::Anthropic,
        }),
        h.store.clone(),
        platform_pricing(),
        h.limits,
    )
    .with_platform_model(PlatformModel {
        model: PLATFORM.into(),
        effort: Effort::Medium,
    })
    .with_compaction(Some(cfg_haiku()));
    p.comp(summary_refused());
    p.comp(summary_ok(SUM));
    let (second, _) = long_conversation(&h, &p, &l, "k-byok-haiku").await;
    settle(&l).await;
    let models: Vec<String> = p.comps().into_iter().map(|r| r.model).collect();
    assert_eq!(models, vec![HAIKU.to_owned(), SAVED.to_owned()]);
    let c = comp_rows(&h).await;
    assert_eq!(c.len(), 2, "{c:#?}");
    assert!(
        c.iter()
            .all(|r| r.cost_micros == 0 && r.credential_source == "tenant")
    );
    assert!(latest(&h, second.conversation_id.unwrap()).await.is_some());
}

// ================================================================ 被取代的對話

#[tokio::test]
async fn superseded_conversation_is_not_compacted() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    p.turn("OLD-A-reply", usage(1_000, 10));
    let first = run(&h, &l, "k-sup", "OLD-Q-question").await;
    let conv = first.conversation_id.unwrap();
    // Superseded before the long run ends (e.g. context lost, restarted)
    // — the long run below lands in a new conversation, and the old one
    // must never get a compaction.
    let a = h.store.test_agent_store(&h.agent.id).await;
    assert!(a.supersede_conversation(conv).await.unwrap());
    p.comp(summary_ok(SUM));
    p.turn("NEW-A-reply", usage(1_000, 10));
    let next = run(&h, &l, "k-sup", "NEW-Q-question").await;
    assert_ne!(next.conversation_id, Some(conv));
    settle(&l).await;
    assert!(p.comps().is_empty());
    assert!(latest(&h, conv).await.is_none());
    assert_eq!(count_compactions(&h).await, 0);
}

#[tokio::test]
async fn conversation_superseded_during_compaction_is_not_used() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    let gate = p.comp_gated(summary_ok(SUM));
    let (second, _) = long_conversation(&h, &p, &l, "k-sup2").await;
    p.wait_comp_requests(1).await;
    let conv = second.conversation_id.unwrap();
    let a = h.store.test_agent_store(&h.agent.id).await;
    assert!(a.supersede_conversation(conv).await.unwrap());
    gate.add_permits(1);
    settle(&l).await;
    p.turn("NEW-A-reply", usage(1_000, 10));
    let next = run(&h, &l, "k-sup2", "NEW-Q-question").await;
    assert_ne!(next.conversation_id, Some(conv));
    let last = p.turns().pop().unwrap();
    assert!(summaries(&last).is_empty(), "{}", text_of(&last));
    assert!(!text_of(&last).contains(SUM));
}

// ================================================================ model-provider: OpenAI switch / images

fn png(tag: &str) -> InputImage {
    let mut data = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    data.extend_from_slice(format!("PS-IMAGE-PAYLOAD-{tag}").as_bytes());
    data.extend((0..256u32).map(|i| i as u8));
    let mut sha: String = tag.bytes().map(|b| format!("{b:02x}")).collect();
    while sha.len() < 64 {
        sha.push('0');
    }
    sha.truncate(64);
    InputImage {
        media_type: "image/png".into(),
        data,
        sha256: sha,
        width: 64,
        height: 64,
        name: format!("{tag}.png"),
        path: format!("/workspace/inbox/m-{tag}/{tag}.png"),
    }
}

fn has_image(r: &MessagesRequest) -> bool {
    r.messages
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .any(|b| b["type"] == "image" || b["type"] == "platform_image")
}

#[tokio::test]
async fn compacted_claude_sonnet_conversation_switched_to_openai() {
    let mut h = harness().await;
    h.agent.model = PLATFORM.into(); // claude-sonnet-5
    let claude = Fake::new(ProviderKind::Anthropic);
    let api = FakeOpenAi::start().await;
    let openai =
        Arc::new(OpenAiProvider::new(PLATFORM_OPENAI_KEY.into()).with_base_url(api.base.clone()));
    let set = ProviderSet::single(Arc::new(claude.clone())).with(openai);
    let l = AgentLoop::with_resolver(
        Arc::new(PlatformResolver::new(set)),
        h.store.clone(),
        multi_pricing(),
        h.limits,
    )
    .with_compaction(Some(cfg()));
    claude.comp(summary_ok(SUM));
    let (second, _) = long_conversation(&h, &claude, &l, "k-to-openai").await;
    settle(&l).await;
    assert_eq!(claude.comps()[0].model, PLATFORM);
    assert!(latest(&h, second.conversation_id.unwrap()).await.is_some());

    h.agent.model = GPT.into();
    api.push_text("You like oolong.");
    let third = run(&h, &l, "k-to-openai", "what tea do I like?").await;
    assert_eq!(third.conversation_id, second.conversation_id);
    let reqs = api.requests();
    assert_eq!(reqs.len(), 1, "one successful call");
    let items = js(&Value::Array(input_items(&reqs[0])));
    assert!(items.contains("PS-SUMMARY-9x7"), "summary as text: {items}");
    assert!(items.contains("[先前對話摘要]"), "{items}");
    assert!(
        !items.contains("OLD-Q-question"),
        "covered message not sent"
    );
    assert!(items.contains("KEPT-Q-question"));
    assert!(items.find("PS-SUMMARY-9x7").unwrap() < items.find("KEPT-Q-question").unwrap());
    assert!(
        format!("{:?}", third.result).contains("oolong"),
        "{:?}",
        third.result
    );
}

#[tokio::test]
async fn image_covered_by_summary_is_no_longer_sent() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    p.comp(summary_ok(
        "PS-SUM: the user sent a photo of a green kettle",
    ));
    p.turn("A green kettle.", usage(2_000, 10));
    go(
        &l,
        input_img(
            &h,
            &h.agent,
            RunId::new(),
            "k-img",
            "OLD-Q-photo",
            vec![png("kettle")],
        ),
    )
    .await;
    assert!(has_image(&p.turns()[0]));
    p.turn("KEPT-A-reply", usage(90_000, 10));
    run(&h, &l, "k-img", "KEPT-Q-question").await;
    assert!(
        has_image(&p.turns()[1]),
        "still in history before compaction"
    );
    settle(&l).await;
    let comps = p.comps();
    assert_eq!(comps.len(), 1);
    // The summary request repeats the run's last request, image included,
    // so that it is read from the cache (idle-warm-compaction D1).
    assert!(is_cached_summary_request(&comps[0]));
    let last_turn = &p.turns()[1];
    assert_eq!(
        comps[0].messages[..last_turn.messages.len()],
        last_turn.messages[..]
    );

    p.turn("It was green.", usage(1_000, 10));
    run(&h, &l, "k-img", "what colour was it?").await;
    let last = p.turns().pop().unwrap();
    assert!(!has_image(&last), "{}", text_of(&last));
    assert!(!text_of(&last).contains("PS-IMAGE-PAYLOAD"));
    assert!(text_of(&last).contains("green kettle"));
}

// ================================================================ 既有紀錄的呼叫種類

#[tokio::test]
async fn usage_rows_without_call_kind_default_to_turn() {
    let h = harness().await;
    let p = Fake::new(ProviderKind::Anthropic);
    let l = platform_loop(&h, &p, Some(cfg()));
    p.turn("OLD-A-reply", usage(1_000, 10));
    run(&h, &l, "k-kind", "OLD-Q-question").await;
    // Copy the row the way a pre-feature insert would: without call_kind.
    let pl = pool(&h).await;
    let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('model_usage')")
        .fetch_all(&pl)
        .await
        .unwrap();
    let cols: Vec<String> = cols
        .into_iter()
        .filter(|c| c != "id" && c != "call_kind")
        .collect();
    let list = cols.join(", ");
    // Column names come from the schema itself (test-only SQL).
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO model_usage ({list}) SELECT {list} FROM model_usage ORDER BY id LIMIT 1"
    )))
    .execute(&pl)
    .await
    .unwrap();
    let kinds: Vec<String> = sqlx::query_scalar("SELECT call_kind FROM model_usage ORDER BY id")
        .fetch_all(&pl)
        .await
        .unwrap();
    pl.close().await;
    assert_eq!(kinds, vec!["turn", "turn"]);
}
