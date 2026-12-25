//! Blind acceptance tests (conversation-compaction), agent loop side, from
//! the spec deltas only:
//! - agent-runtime 「對話 session 延續」 (MODIFIED, 已壓縮的對話)
//! - agent-runtime 「長對話壓縮」 (ADDED, every scenario)
//! - agent-runtime 「長對話的壓縮記錄」 (ADDED, loop part)
//! - usage-metering 「每次模型呼叫都計量」 (MODIFIED, 壓縮呼叫 / 壓縮計入額度 /
//!   call kind of ordinary turns)
//! - model-provider 「更換模型家族後延續對話」 (MODIFIED, loop part: compacted
//!   conversation switched to OpenAI, image covered by the summary)
//!
//! A routing fake provider answers ordinary turns and compaction calls from
//! separate scripts, so the background compaction can be held open (gated)
//! while the next run proceeds.
//!
//! Updated for compaction-platform-summary: the summary is plain text
//! written by an ordinary summary request and sent back as the leading
//! user text `[先前對話摘要]\n…`; a provider never rejects it, so the
//! "rejected summary" scenarios became "another Claude model reads it".

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use agents_agent_loop::compaction::is_summary_request;
use agents_agent_loop::{
    AgentLoop, BudgetGuard, InputImage, MessageContext, PlatformResolver, Pricing,
    ProviderResolver, ResolvedProvider, RunInput, RunOutcome, TenantKeyRef,
};
use agents_core::config::{CompactionConfig, PricingEntry, ProviderKind as PriceKind};
use agents_core::sandbox::ToolSandbox;
use agents_core::tool::{Tool, ToolOutput};
use agents_core::{AgentSpec, RunId, TenantId};
use agents_model::{
    CreateOutcome, MessagesRequest, MessagesResponse, ModelProvider, OpenAiProvider, ProviderError,
    ProviderKind, ProviderSet, StopReason, Usage,
};
use agents_store::{CompactionRecord, ConversationId, CredentialSource, KeyProvider, StoreError};
use async_trait::async_trait;
use common::openai::{FakeOpenAi, PLATFORM_OPENAI_KEY, input_items};
use common::{Harness, thread};
use serde_json::{Value, json};

const CLAUDE: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6.1-terra";
const SUMMARY: &str = "SUMMARY-TEXT-c0mp4ct-the user prefers tea; file id DRV-42";
const SIGNATURE: &str = "SIG-ABCDEF-0123456789-signature";
const SUMMARY_PREFIX: &str = "[先前對話摘要]\n";

// ================================================================ logs

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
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
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("global subscriber");
        tracing::callsite::rebuild_interest_cache();
        buf
    })
}

fn log_text() -> String {
    String::from_utf8_lossy(&logs().0.lock().unwrap()).into_owned()
}

// ================================================================ routing fake

enum Turn {
    Outcome(CreateOutcome),
}

struct Comp {
    gate: Option<Arc<tokio::sync::Semaphore>>,
    outcome: CreateOutcome,
}

#[derive(Default)]
struct RState {
    turns: VecDeque<Turn>,
    comps: VecDeque<Comp>,
    requests: Vec<MessagesRequest>,
}

/// Answers summary requests from the compaction script and every other
/// request from the turn script; records all requests.
#[derive(Clone)]
struct Route {
    kind: ProviderKind,
    s: Arc<Mutex<RState>>,
}

impl Route {
    fn new(kind: ProviderKind) -> Self {
        Self {
            kind,
            s: Arc::default(),
        }
    }

    fn turn(&self, r: MessagesResponse) {
        let u = r.usage;
        self.s
            .lock()
            .unwrap()
            .turns
            .push_back(Turn::Outcome(CreateOutcome {
                result: Ok(r),
                attempts: vec![u],
            }));
    }

    fn comp(&self, outcome: CreateOutcome) {
        self.s.lock().unwrap().comps.push_back(Comp {
            gate: None,
            outcome,
        });
    }

    fn comp_gated(&self, outcome: CreateOutcome) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.s.lock().unwrap().comps.push_back(Comp {
            gate: Some(gate.clone()),
            outcome,
        });
        gate
    }

    fn requests(&self) -> Vec<MessagesRequest> {
        self.s.lock().unwrap().requests.clone()
    }

    fn turn_requests(&self) -> Vec<MessagesRequest> {
        self.requests()
            .into_iter()
            .filter(|r| !is_summary_request(r))
            .collect()
    }

    fn comp_requests(&self) -> Vec<MessagesRequest> {
        self.requests()
            .into_iter()
            .filter(is_summary_request)
            .collect()
    }
}

#[async_trait]
impl ModelProvider for Route {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        let is_comp = is_summary_request(req);
        let next_comp;
        let next_turn;
        {
            let mut s = self.s.lock().unwrap();
            s.requests.push(req.clone());
            if is_comp {
                next_comp = s.comps.pop_front();
                next_turn = None;
            } else {
                next_turn = s.turns.pop_front();
                next_comp = None;
            }
        }
        let none = || CreateOutcome {
            result: Err(ProviderError::Other("route: nothing scripted".into())),
            attempts: vec![],
        };
        if is_comp {
            match next_comp {
                Some(c) => {
                    if let Some(g) = c.gate {
                        let _p = g.acquire().await.unwrap();
                    }
                    c.outcome
                }
                None => none(),
            }
        } else {
            match next_turn {
                Some(Turn::Outcome(o)) => o,
                None => none(),
            }
        }
    }
}

// ================================================================ helpers

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        ..Usage::default()
    }
}

fn reply(text: &str, u: Usage) -> MessagesResponse {
    MessagesResponse {
        id: "msg_fake".into(),
        model: CLAUDE.into(),
        content: vec![json!({"type": "text", "text": text})],
        stop_reason: StopReason::EndTurn,
        usage: u,
        applied_edits: Vec::new(),
    }
}

fn tool_call(id: &str, name: &str, u: Usage) -> MessagesResponse {
    MessagesResponse {
        id: "msg_fake".into(),
        model: CLAUDE.into(),
        content: vec![json!({"type": "tool_use", "id": id, "name": name, "input": {}})],
        stop_reason: StopReason::ToolUse,
        usage: u,
        applied_edits: Vec::new(),
    }
}

/// A successful summary answer (plain text; `_sig` is a leftover of
/// provider compaction and is not part of it) with usage 80,000 in /
/// 3,000 out.
fn comp_ok(summary: &str, _sig: &str) -> CreateOutcome {
    let u = usage(80_000, 3_000);
    CreateOutcome {
        result: Ok(MessagesResponse {
            id: "msg_comp".into(),
            model: CLAUDE.into(),
            content: vec![json!({"type": "text", "text": summary})],
            stop_reason: StopReason::EndTurn,
            usage: u,
            applied_edits: Vec::new(),
        }),
        attempts: vec![u],
    }
}

fn comp_refused() -> CreateOutcome {
    let u = usage(80_000, 10);
    CreateOutcome {
        result: Ok(MessagesResponse {
            id: "msg_comp".into(),
            model: CLAUDE.into(),
            content: vec![],
            stop_reason: StopReason::Refusal,
            usage: u,
            applied_edits: Vec::new(),
        }),
        attempts: vec![u],
    }
}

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

fn entry(provider: PriceKind, model: &str) -> PricingEntry {
    PricingEntry {
        provider,
        model: model.into(),
        input_per_mtok_micros: 4_000_000,
        output_per_mtok_micros: 20_000_000,
        cache_write_per_mtok_micros: 5_000_000,
        cache_read_per_mtok_micros: 200_000,
    }
}

fn pricing() -> Pricing {
    Pricing::new(vec![
        entry(PriceKind::Anthropic, CLAUDE),
        entry(PriceKind::Bedrock, CLAUDE),
        entry(PriceKind::Anthropic, "claude-sonnet-5"),
        entry(PriceKind::OpenAi, GPT),
    ])
}

async fn harness() -> Harness {
    let _ = logs();
    let mut h = Harness::new().await;
    h.agent.model = CLAUDE.into();
    h
}

fn lp(h: &Harness, p: &Route, c: Option<CompactionConfig>) -> AgentLoop {
    AgentLoop::new(Arc::new(p.clone()), h.store.clone(), pricing(), h.limits).with_compaction(c)
}

fn input<'a>(
    agent: &'a AgentSpec,
    h: &'a Harness,
    run_id: RunId,
    key: &str,
    text: &str,
    images: Vec<InputImage>,
    tools: Vec<Arc<dyn Tool>>,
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
        tools,
        observer: None,
        skills: Vec::new(),
        trace: None,
        sandbox: Arc::new(h.sandbox.clone()) as Arc<dyn ToolSandbox>,
    }
}

async fn run(h: &Harness, l: &AgentLoop, key: &str, text: &str) -> RunOutcome {
    run_id(h, l, RunId::new(), key, text).await
}

async fn run_id(h: &Harness, l: &AgentLoop, id: RunId, key: &str, text: &str) -> RunOutcome {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        l.run(input(&h.agent, h, id, key, text, vec![], vec![])),
    )
    .await
    .expect("run must not wait for a background compaction");
    assert!(out.result.is_success(), "{:?}", out.result);
    out
}

async fn settle(l: &AgentLoop) {
    tokio::time::timeout(Duration::from_secs(10), l.wait_for_compactions())
        .await
        .expect("compactions finish");
}

fn s(v: &Value) -> String {
    serde_json::to_string(v).unwrap()
}

fn req_text(r: &MessagesRequest) -> String {
    s(&Value::Array(r.messages.clone()))
}

/// Every summary text block (`[先前對話摘要]\n<summary>`) in the request's
/// messages, with the index of the message it is in and the summary. Also
/// asserts that no provider compaction block or beta is sent.
fn comp_blocks(r: &MessagesRequest) -> Vec<(usize, String)> {
    assert!(
        !req_text(r).contains("\"type\":\"compaction\""),
        "{}",
        req_text(r)
    );
    assert!(r.compaction.is_none());
    assert!(
        !r.anthropic_beta()
            .is_some_and(|b| b.contains("compact-2026-09-04"))
    );
    let mut out = vec![];
    for (i, m) in r.messages.iter().enumerate() {
        for b in m["content"].as_array().into_iter().flatten() {
            if let Some(summary) = b["text"]
                .as_str()
                .and_then(|t| t.strip_prefix(SUMMARY_PREFIX))
            {
                assert_eq!(m["role"], "user", "the summary is user text");
                out.push((i, summary.to_owned()));
            }
        }
    }
    out
}

/// Character position of `needle` in the request's messages.
fn at(r: &MessagesRequest, needle: &str) -> usize {
    req_text(r)
        .find(needle)
        .unwrap_or_else(|| panic!("{needle} not sent: {}", req_text(r)))
}

/// Index of the first message whose JSON contains `needle`.
fn pos(r: &MessagesRequest, needle: &str) -> Option<usize> {
    r.messages.iter().position(|m| s(m).contains(needle))
}

async fn latest(h: &Harness, conv: ConversationId) -> Option<CompactionRecord> {
    h.store
        .test_agent_store(&h.agent.id)
        .await
        .latest_usable_compaction(conv)
        .await
        .unwrap()
}

async fn count_compactions(h: &Harness) -> i64 {
    let url = format!("sqlite://{}", h.db_path().display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM conversation_compactions")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    n
}

#[derive(Debug, sqlx::FromRow)]
struct KindRow {
    run_id: String,
    conversation_id: Option<String>,
    provider: String,
    model: String,
    call_kind: String,
    input_tokens: i64,
    output_tokens: i64,
    cost_micros: i64,
}

async fn kind_rows(h: &Harness) -> Vec<KindRow> {
    let url = format!("sqlite://{}", h.db_path().display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let rows = sqlx::query_as(
        "SELECT run_id, conversation_id, provider, model, call_kind, input_tokens,
                output_tokens, cost_micros FROM model_usage ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    rows
}

/// Two runs: the first small, the second ending at 90,000 prompt tokens.
/// Returns the second run's outcome and run id.
async fn two_runs_then_long(
    h: &Harness,
    p: &Route,
    l: &AgentLoop,
    key: &str,
) -> (RunOutcome, RunId) {
    p.turn(reply("REPLY-ONE", usage(1_000, 10)));
    run(h, l, key, "FIRST-MSG-alpha").await;
    p.turn(reply("REPLY-TWO", usage(90_000, 10)));
    let id = RunId::new();
    let out = run_id(h, l, id, key, "SECOND-MSG-beta").await;
    (out, id)
}

// ================================================================ 長對話被壓縮 / 已壓縮的對話

#[tokio::test]
async fn long_conversation_is_compacted_in_background_and_next_run_sends_summary_first() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    let (second, _) = two_runs_then_long(&h, &p, &l, "k-main").await;
    settle(&l).await;

    let comps = p.comp_requests();
    assert_eq!(comps.len(), 1, "one compaction call after the long run");
    assert!(
        req_text(&comps[0]).contains("FIRST-MSG-alpha"),
        "older messages are summarised: {}",
        req_text(&comps[0])
    );

    p.turn(reply("REPLY-THREE", usage(20_000, 10)));
    let third = run(&h, &l, "k-main", "THIRD-MSG-gamma").await;
    assert_eq!(third.conversation_id, second.conversation_id);

    let turns = p.turn_requests();
    let last = turns.last().unwrap();
    let blocks = comp_blocks(last);
    assert_eq!(blocks.len(), 1, "exactly one summary: {}", req_text(last));
    assert_eq!(blocks[0].0, 0, "the summary comes first");
    assert_eq!(blocks[0].1, SUMMARY);
    assert!(!req_text(last).contains(SIGNATURE));
    assert!(
        !req_text(last).contains("FIRST-MSG-alpha") && !req_text(last).contains("REPLY-ONE"),
        "summarised messages are no longer sent: {}",
        req_text(last)
    );
    // The summary is merged into the first kept user turn.
    assert_eq!(
        pos(last, "SECOND-MSG-beta"),
        Some(0),
        "most recent run kept verbatim"
    );
    let s0 = at(last, SUMMARY);
    let p2 = at(last, "SECOND-MSG-beta");
    let r2 = at(last, "REPLY-TWO");
    let p3 = at(last, "THIRD-MSG-gamma");
    assert!(s0 < p2 && p2 < r2 && r2 < p3, "order: summary, kept, new");
    let roles: Vec<&str> = last
        .messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "user"], "roles alternate");
    assert!(last.messages.len() < turns[1].messages.len() + 2);

    // The stored history is still complete.
    let hist = h.history(third.conversation_id.unwrap()).await;
    let all = s(&Value::Array(
        hist.iter().map(|m| m.content.clone()).collect(),
    ));
    for t in [
        "FIRST-MSG-alpha",
        "REPLY-ONE",
        "SECOND-MSG-beta",
        "REPLY-TWO",
        "THIRD-MSG-gamma",
    ] {
        assert!(all.contains(t), "stored history keeps {t}");
    }
    assert_eq!(hist.len(), 6);
}

#[tokio::test]
async fn compaction_is_recorded_without_summary_in_logs() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    let before = chrono::Utc::now() - chrono::Duration::seconds(2);
    let (second, _) = two_runs_then_long(&h, &p, &l, "k-rec").await;
    settle(&l).await;
    let conv = second.conversation_id.unwrap();
    let rec = latest(&h, conv).await.expect("compaction stored");
    assert_eq!(rec.conversation_id, conv);
    assert_eq!(rec.prompt_tokens_before, 90_000);
    assert!(
        rec.model.contains("claude"),
        "model recorded: {}",
        rec.model
    );
    assert!(rec.created_at >= before);
    assert!(rec.unusable_at.is_none());
    assert_eq!(rec.block, json!({"type": "text", "text": SUMMARY}));
    // Covers the first run only (the most recent run is kept verbatim).
    let hist = h.history(conv).await;
    let second_start = hist
        .iter()
        .find(|m| s(&m.content).contains("SECOND-MSG-beta"))
        .unwrap()
        .seq;
    assert_eq!(rec.through_seq, second_start - 1);
    assert!(
        !log_text().contains("SUMMARY-TEXT-c0mp4ct"),
        "logs must not contain the summary"
    );
}

#[tokio::test]
async fn bedrock_runs_are_compacted_too() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Bedrock);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    two_runs_then_long(&h, &p, &l, "k-bedrock").await;
    settle(&l).await;
    assert_eq!(p.comp_requests().len(), 1);
}

/// A resolver handing out a tenant (BYOK) Claude provider.
struct TenantClaude(Arc<dyn ModelProvider>);

#[async_trait]
impl ProviderResolver for TenantClaude {
    async fn resolve(
        &self,
        _tenant: TenantId,
        _model: &str,
    ) -> Result<Option<ResolvedProvider>, StoreError> {
        Ok(Some(ResolvedProvider {
            provider: self.0.clone(),
            source: CredentialSource::Tenant,
            key: Some(TenantKeyRef {
                provider: KeyProvider::Anthropic,
                version: 1,
                marked_invalid: false,
            }),
        }))
    }

    async fn planned_source(
        &self,
        _tenant: TenantId,
        _model: &str,
    ) -> Result<Option<CredentialSource>, StoreError> {
        Ok(Some(CredentialSource::Tenant))
    }

    fn platform_kind(&self, _family: agents_model::ModelFamily) -> Option<ProviderKind> {
        None
    }

    fn platform(&self, _family: agents_model::ModelFamily) -> Option<ResolvedProvider> {
        None
    }
}

#[tokio::test]
async fn tenant_key_claude_runs_are_compacted_too() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = AgentLoop::with_resolver(
        Arc::new(TenantClaude(Arc::new(p.clone()))),
        h.store.clone(),
        pricing(),
        h.limits,
    )
    .with_compaction(Some(cfg()));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    two_runs_then_long(&h, &p, &l, "k-byok").await;
    settle(&l).await;
    assert_eq!(p.comp_requests().len(), 1);
}

#[tokio::test]
async fn prompt_size_counts_cache_tokens() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    p.turn(reply("REPLY-ONE", usage(1_000, 10)));
    run(&h, &l, "k-cache", "FIRST-MSG-alpha").await;
    p.turn(reply(
        "REPLY-TWO",
        Usage {
            input_tokens: 5_000,
            output_tokens: 10,
            cache_creation_input_tokens: 10_000,
            cache_read_input_tokens: 50_000,
        },
    ));
    run(&h, &l, "k-cache", "SECOND-MSG-beta").await;
    settle(&l).await;
    assert_eq!(
        p.comp_requests().len(),
        1,
        "65,000 prompt tokens (incl. cache) reach the 60,000 threshold"
    );
}

#[tokio::test]
async fn prompt_exactly_at_threshold_is_compacted() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    p.turn(reply("REPLY-ONE", usage(1_000, 10)));
    run(&h, &l, "k-eq", "FIRST-MSG-alpha").await;
    p.turn(reply("REPLY-TWO", usage(60_000, 10)));
    run(&h, &l, "k-eq", "SECOND-MSG-beta").await;
    settle(&l).await;
    assert_eq!(p.comp_requests().len(), 1);
}

// ================================================================ 未達門檻

#[tokio::test]
async fn below_threshold_no_compaction_and_full_history_sent() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.turn(reply("REPLY-ONE", usage(1_000, 10)));
    run(&h, &l, "k-below", "FIRST-MSG-alpha").await;
    p.turn(reply("REPLY-TWO", usage(59_999, 10)));
    run(&h, &l, "k-below", "SECOND-MSG-beta").await;
    settle(&l).await;
    assert!(p.comp_requests().is_empty());
    p.turn(reply("REPLY-THREE", usage(1_000, 10)));
    run(&h, &l, "k-below", "THIRD-MSG-gamma").await;
    let last = p.turn_requests().pop().unwrap();
    assert!(comp_blocks(&last).is_empty());
    assert!(req_text(&last).contains("FIRST-MSG-alpha"));
    assert!(req_text(&last).contains("SECOND-MSG-beta"));
    assert_eq!(count_compactions(&h).await, 0);
}

#[tokio::test]
async fn only_the_last_model_call_of_the_run_decides() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    let log: common::CallLog = Default::default();
    let probe = common::RecordingTool::new("probe", &log, |_| ToolOutput::ok("ok")).arc();
    p.turn(reply("REPLY-ONE", usage(1_000, 10)));
    run(&h, &l, "k-lastcall", "FIRST-MSG-alpha").await;
    // A big first call, then a small last call.
    p.turn(tool_call("t1", "probe", usage(90_000, 10)));
    p.turn(reply("REPLY-TWO", usage(30_000, 10)));
    let out = l
        .run(input(
            &h.agent,
            &h,
            RunId::new(),
            "k-lastcall",
            "SECOND-MSG-beta",
            vec![],
            vec![probe],
        ))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    settle(&l).await;
    assert!(p.comp_requests().is_empty(), "last call 30,000 < 60,000");
}

// ================================================================ 再次壓縮

#[tokio::test]
async fn recompaction_covers_old_summary_and_later_messages() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(comp_ok("SUMMARY-A-old", "SIG-A"));
    let (second, _) = two_runs_then_long(&h, &p, &l, "k-re").await;
    settle(&l).await;

    p.comp(comp_ok("SUMMARY-B-new", "SIG-B"));
    p.turn(reply("REPLY-THREE", usage(95_000, 10)));
    run(&h, &l, "k-re", "THIRD-MSG-gamma").await;
    settle(&l).await;

    let comps = p.comp_requests();
    assert_eq!(comps.len(), 2, "a second compaction");
    let c2 = &comps[1];
    assert!(
        req_text(c2).contains("SUMMARY-A-old"),
        "old summary included: {}",
        req_text(c2)
    );
    assert!(
        req_text(c2).contains("SECOND-MSG-beta"),
        "messages after old summary"
    );
    assert!(
        !req_text(c2).contains("FIRST-MSG-alpha"),
        "already summarised"
    );

    let rec = latest(&h, second.conversation_id.unwrap()).await.unwrap();
    assert_eq!(rec.block["text"], "SUMMARY-B-new");

    p.turn(reply("REPLY-FOUR", usage(1_000, 10)));
    run(&h, &l, "k-re", "FOURTH-MSG-delta").await;
    let last = p.turn_requests().pop().unwrap();
    let blocks = comp_blocks(&last);
    assert_eq!(
        blocks.len(),
        1,
        "only the newest summary: {}",
        req_text(&last)
    );
    assert_eq!(blocks[0].0, 0);
    assert_eq!(blocks[0].1, "SUMMARY-B-new");
    let t = req_text(&last);
    assert!(!t.contains("SUMMARY-A-old"));
    assert!(!t.contains("SECOND-MSG-beta"));
    assert!(t.contains("THIRD-MSG-gamma"));
    assert!(t.contains("FOURTH-MSG-delta"));
}

// ================================================================ keep_recent_runs

#[tokio::test]
async fn keep_recent_runs_is_configurable() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let c = CompactionConfig {
        keep_recent_runs: 2,
        ..cfg()
    };
    let l = lp(&h, &p, Some(c));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    p.turn(reply("REPLY-ONE", usage(1_000, 10)));
    run(&h, &l, "k-keep2", "FIRST-MSG-alpha").await;
    p.turn(reply("REPLY-TWO", usage(1_000, 10)));
    run(&h, &l, "k-keep2", "SECOND-MSG-beta").await;
    p.turn(reply("REPLY-THREE", usage(90_000, 10)));
    run(&h, &l, "k-keep2", "THIRD-MSG-gamma").await;
    settle(&l).await;
    assert_eq!(p.comp_requests().len(), 1);
    p.turn(reply("REPLY-FOUR", usage(1_000, 10)));
    run(&h, &l, "k-keep2", "FOURTH-MSG-delta").await;
    let last = p.turn_requests().pop().unwrap();
    let t = req_text(&last);
    assert_eq!(comp_blocks(&last).len(), 1);
    assert!(!t.contains("FIRST-MSG-alpha"));
    assert!(t.contains("SECOND-MSG-beta"), "two recent runs kept");
    assert!(t.contains("THIRD-MSG-gamma"));
}

#[tokio::test]
async fn threshold_is_configurable() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let c = CompactionConfig {
        trigger_prompt_tokens: 5_000,
        ..cfg()
    };
    let l = lp(&h, &p, Some(c));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    p.turn(reply("REPLY-ONE", usage(1_000, 10)));
    run(&h, &l, "k-thr", "FIRST-MSG-alpha").await;
    p.turn(reply("REPLY-TWO", usage(6_000, 10)));
    run(&h, &l, "k-thr", "SECOND-MSG-beta").await;
    settle(&l).await;
    assert_eq!(p.comp_requests().len(), 1);
}

// ================================================================ 壓縮進行中收到新訊息

#[tokio::test]
async fn new_message_during_compaction_does_not_wait_and_is_kept_after_summary() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    let gate = p.comp_gated(comp_ok(SUMMARY, SIGNATURE));
    // The long run returns although the compaction is held open.
    let (second, _) = two_runs_then_long(&h, &p, &l, "k-race").await;
    // Make sure the compaction call is in flight.
    for _ in 0..200 {
        if !p.comp_requests().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(p.comp_requests().len(), 1, "compaction started");

    p.turn(reply("REPLY-THREE", usage(1_000, 10)));
    let third = run(&h, &l, "k-race", "THIRD-MSG-gamma").await;
    assert_eq!(third.conversation_id, second.conversation_id);
    let t3 = p.turn_requests().pop().unwrap();
    assert!(comp_blocks(&t3).is_empty(), "no summary yet");
    assert!(
        req_text(&t3).contains("FIRST-MSG-alpha"),
        "current full history"
    );

    gate.add_permits(1);
    settle(&l).await;

    p.turn(reply("REPLY-FOUR", usage(1_000, 10)));
    run(&h, &l, "k-race", "FOURTH-MSG-delta").await;
    let last = p.turn_requests().pop().unwrap();
    let blocks = comp_blocks(&last);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].0, 0);
    let t = req_text(&last);
    assert!(!t.contains("FIRST-MSG-alpha"));
    let p2 = pos(&last, "SECOND-MSG-beta").expect("kept run");
    let p3 = pos(&last, "THIRD-MSG-gamma").expect("message saved after compaction started");
    let r3 = pos(&last, "REPLY-THREE").expect("its reply too");
    let p4 = pos(&last, "FOURTH-MSG-delta").unwrap();
    assert!(p2 < p3 && p3 < r3 && r3 < p4);
}

// ================================================================ 壓縮失敗

#[tokio::test]
async fn failed_compaction_leaves_conversation_unchanged() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(comp_refused());
    let (second, _) = two_runs_then_long(&h, &p, &l, "k-fail").await;
    settle(&l).await;
    assert_eq!(p.comp_requests().len(), 1);
    assert!(latest(&h, second.conversation_id.unwrap()).await.is_none());
    assert_eq!(count_compactions(&h).await, 0, "no summary stored");

    p.turn(reply("REPLY-THREE", usage(1_000, 10)));
    let third = run(&h, &l, "k-fail", "THIRD-MSG-gamma").await;
    assert!(!third.context_lost);
    let last = p.turn_requests().pop().unwrap();
    assert!(comp_blocks(&last).is_empty());
    assert!(req_text(&last).contains("FIRST-MSG-alpha"));

    // The failure reason is logged, without conversation content.
    let logs = log_text();
    let lines: Vec<&str> = logs
        .lines()
        .filter(|l| l.to_lowercase().contains("compact"))
        .collect();
    assert!(
        lines.iter().any(|l| l.to_lowercase().contains("refusal")),
        "failure reason logged: {lines:#?}"
    );
    for l in &lines {
        for secret in [
            "FIRST-MSG-alpha",
            "SECOND-MSG-beta",
            "REPLY-ONE",
            "REPLY-TWO",
        ] {
            assert!(!l.contains(secret), "log leaks content: {l}");
        }
    }
}

#[tokio::test]
async fn compaction_provider_error_leaves_conversation_unchanged() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(CreateOutcome {
        result: Err(ProviderError::Transient {
            message: "overloaded".into(),
            retry_after: None,
        }),
        attempts: vec![],
    });
    let (second, _) = two_runs_then_long(&h, &p, &l, "k-fail2").await;
    settle(&l).await;
    assert!(latest(&h, second.conversation_id.unwrap()).await.is_none());
    p.turn(reply("REPLY-THREE", usage(1_000, 10)));
    run(&h, &l, "k-fail2", "THIRD-MSG-gamma").await;
    let last = p.turn_requests().pop().unwrap();
    assert!(comp_blocks(&last).is_empty());
    assert!(req_text(&last).contains("FIRST-MSG-alpha"));
}

// ================================================================ 換模型後的已壓縮對話

async fn another_model_reads_the_summary(model_after: &str) {
    let mut h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    let (second, _) = two_runs_then_long(&h, &p, &l, "k-switch-claude").await;
    settle(&l).await;
    let conv = second.conversation_id.unwrap();
    assert!(latest(&h, conv).await.is_some());

    h.agent.model = model_after.into();
    p.turn(reply("REPLY-THREE", usage(1_000, 10)));
    let third = run(&h, &l, "k-switch-claude", "THIRD-MSG-gamma").await;
    assert_eq!(third.conversation_id, Some(conv), "same conversation");
    assert!(!third.context_lost);
    assert_eq!(third.model_calls, 1, "no retry with the full history");
    let last = p.turn_requests().pop().unwrap();
    assert_eq!(last.model, model_after);
    let blocks = comp_blocks(&last);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0], (0, SUMMARY.to_owned()));
    assert!(!req_text(&last).contains("FIRST-MSG-alpha"));
    assert!(latest(&h, conv).await.is_some(), "the summary stays in use");
}

#[tokio::test]
async fn same_model_reads_the_summary_text() {
    another_model_reads_the_summary(CLAUDE).await;
}

#[tokio::test]
async fn another_claude_model_reads_the_same_summary_text() {
    another_model_reads_the_summary("claude-sonnet-5").await;
}

// ================================================================ 額度用盡不壓縮 / 壓縮計入額度

/// Refuses once `arm`ed and a cost was recorded; records every cost.
#[derive(Default)]
struct Guard {
    armed: AtomicBool,
    exhausted: AtomicBool,
    costs: Mutex<Vec<u64>>,
}

#[async_trait]
impl BudgetGuard for Guard {
    async fn allows(&self, _agent: &AgentSpec) -> bool {
        !self.exhausted.load(Ordering::SeqCst)
    }
    async fn recorded(&self, _agent: &AgentSpec, cost: u64) {
        self.costs.lock().unwrap().push(cost);
        if self.armed.load(Ordering::SeqCst) {
            self.exhausted.store(true, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn exhausted_quota_prevents_compaction() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let g = Arc::new(Guard::default());
    let l = lp(&h, &p, Some(cfg())).with_budget(g.clone());
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    p.turn(reply("REPLY-ONE", usage(1_000, 10)));
    run(&h, &l, "k-quota", "FIRST-MSG-alpha").await;
    g.armed.store(true, Ordering::SeqCst);
    p.turn(reply("REPLY-TWO", usage(90_000, 10)));
    run(&h, &l, "k-quota", "SECOND-MSG-beta").await;
    settle(&l).await;
    assert!(g.exhausted.load(Ordering::SeqCst));
    assert!(
        p.comp_requests().is_empty(),
        "no compaction call when quota is used up"
    );
}

#[tokio::test]
async fn compaction_call_is_metered_and_counts_towards_quota() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let g = Arc::new(Guard::default());
    let l = lp(&h, &p, Some(cfg())).with_budget(g.clone());
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    let (second, run2) = two_runs_then_long(&h, &p, &l, "k-meter").await;
    settle(&l).await;

    let rows = kind_rows(&h).await;
    assert_eq!(rows.len(), 3, "{rows:#?}");
    assert!(rows[..2].iter().all(|r| r.call_kind == "turn"), "{rows:#?}");
    let c = rows
        .iter()
        .find(|r| r.call_kind == "compaction")
        .unwrap_or_else(|| panic!("no compaction row: {rows:#?}"));
    assert_eq!(
        c.run_id,
        run2.to_string(),
        "belongs to the run that triggered it"
    );
    assert_eq!(
        c.conversation_id.as_deref(),
        Some(second.conversation_id.unwrap().to_string().as_str())
    );
    assert_eq!(c.provider, "anthropic");
    assert_eq!(c.model, CLAUDE);
    assert_eq!(c.input_tokens, 80_000);
    assert_eq!(c.output_tokens, 3_000);
    // 80,000 x $4/Mtok + 3,000 x $20/Mtok = $0.38
    assert_eq!(c.cost_micros, 380_000);
    assert!(
        g.costs.lock().unwrap().contains(&380_000),
        "the compaction cost reaches the quota guard"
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
        rows.iter().map(|r| r.cost_micros as u64).sum::<u64>()
    );
}

#[tokio::test]
async fn ordinary_tool_loop_calls_are_metered_as_turns() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    let log: common::CallLog = Default::default();
    let probe = common::RecordingTool::new("probe", &log, |_| ToolOutput::ok("ok")).arc();
    p.turn(tool_call("t1", "probe", usage(100, 10)));
    p.turn(tool_call("t2", "probe", usage(100, 10)));
    p.turn(reply("done", usage(100, 10)));
    let id = RunId::new();
    let out = l
        .run(input(
            &h.agent,
            &h,
            id,
            "k-turns",
            "hi",
            vec![],
            vec![probe],
        ))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let rows = kind_rows(&h).await;
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter()
            .all(|r| r.call_kind == "turn" && r.run_id == id.to_string())
    );
}

// ================================================================ 營運者關閉

#[tokio::test]
async fn disabled_compaction_creates_none_and_ignores_stored_summary() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let on = lp(&h, &p, Some(cfg()));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    let (second, _) = two_runs_then_long(&h, &p, &on, "k-off").await;
    settle(&on).await;
    assert!(latest(&h, second.conversation_id.unwrap()).await.is_some());

    // "Restart" with compaction switched off.
    let off = lp(
        &h,
        &p,
        Some(CompactionConfig {
            enabled: false,
            ..cfg()
        }),
    );
    p.turn(reply("REPLY-THREE", usage(95_000, 10)));
    run(&h, &off, "k-off", "THIRD-MSG-gamma").await;
    settle(&off).await;
    assert_eq!(p.comp_requests().len(), 1, "no new compaction");
    let last = p.turn_requests().pop().unwrap();
    assert!(comp_blocks(&last).is_empty(), "stored summary not used");
    assert!(req_text(&last).contains("FIRST-MSG-alpha"), "full history");
    assert_eq!(count_compactions(&h).await, 1);
}

#[tokio::test]
async fn loop_without_compaction_config_never_compacts() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, None);
    two_runs_then_long(&h, &p, &l, "k-none").await;
    settle(&l).await;
    assert!(p.comp_requests().is_empty());
}

// ================================================================ OpenAI provider

#[tokio::test]
async fn openai_runs_are_not_compacted() {
    let mut h = harness().await;
    h.agent.model = GPT.into();
    let p = Route::new(ProviderKind::OpenAi);
    let l = lp(&h, &p, Some(cfg()));
    two_runs_then_long(&h, &p, &l, "k-openai").await;
    settle(&l).await;
    assert!(p.comp_requests().is_empty());
    assert_eq!(count_compactions(&h).await, 0);
}

// ================================================================ 被取代的對話

/// The conversation is superseded (a new conversation replaces it) while
/// its compaction is still in flight: the summary is never used, the new
/// conversation starts empty and is not compacted from the old one.
#[tokio::test]
async fn superseded_conversation_is_not_compacted() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    let gate = p.comp_gated(comp_ok(SUMMARY, SIGNATURE));
    let (second, _) = two_runs_then_long(&h, &p, &l, "k-sup").await;
    for _ in 0..200 {
        if !p.comp_requests().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let conv = second.conversation_id.unwrap();
    let a = h.store.test_agent_store(&h.agent.id).await;
    assert!(a.supersede_conversation(conv).await.unwrap());
    gate.add_permits(1);
    settle(&l).await;

    p.turn(reply("REPLY-NEW", usage(1_000, 10)));
    let next = run(&h, &l, "k-sup", "NEW-CONV-MSG").await;
    assert_ne!(next.conversation_id, Some(conv), "a new conversation");
    let last = p.turn_requests().pop().unwrap();
    assert!(comp_blocks(&last).is_empty(), "{}", req_text(&last));
    assert!(!req_text(&last).contains("SECOND-MSG-beta"));
    settle(&l).await;
    assert_eq!(p.comp_requests().len(), 1, "no further compaction");
    assert!(latest(&h, next.conversation_id.unwrap()).await.is_none());
}

// ================================================================ restart

#[tokio::test]
async fn compacted_conversation_continues_after_restart() {
    let mut h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(comp_ok(SUMMARY, SIGNATURE));
    let (second, _) = two_runs_then_long(&h, &p, &l, "k-restart").await;
    settle(&l).await;
    drop(l);
    h.reopen().await;
    let l2 = lp(&h, &p, Some(cfg()));
    p.turn(reply("REPLY-THREE", usage(1_000, 10)));
    let third = run(&h, &l2, "k-restart", "THIRD-MSG-gamma").await;
    assert_eq!(third.conversation_id, second.conversation_id);
    let last = p.turn_requests().pop().unwrap();
    assert_eq!(comp_blocks(&last).len(), 1);
    assert!(req_text(&last).contains("SECOND-MSG-beta"));
}

// ================================================================ model-provider: images / OpenAI switch

fn png(tag: &str) -> InputImage {
    let mut data = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    data.extend_from_slice(format!("IMAGE-PAYLOAD-{tag}").as_bytes());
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
async fn image_covered_by_summary_is_no_longer_sent() {
    let h = harness().await;
    let p = Route::new(ProviderKind::Anthropic);
    let l = lp(&h, &p, Some(cfg()));
    p.comp(comp_ok(
        "SUMMARY: user sent a photo of a red bicycle",
        SIGNATURE,
    ));
    p.turn(reply("A red bicycle.", usage(2_000, 10)));
    let out = l
        .run(input(
            &h.agent,
            &h,
            RunId::new(),
            "k-img",
            "FIRST-MSG-photo",
            vec![png("bike")],
            vec![],
        ))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert!(has_image(&p.turn_requests()[0]));
    p.turn(reply("REPLY-TWO", usage(90_000, 10)));
    run(&h, &l, "k-img", "SECOND-MSG-beta").await;
    // Before compaction the image is still part of the history.
    assert!(has_image(&p.turn_requests()[1]));
    settle(&l).await;
    assert_eq!(p.comp_requests().len(), 1);

    p.turn(reply("It was red.", usage(1_000, 10)));
    run(&h, &l, "k-img", "what colour was it?").await;
    let last = p.turn_requests().pop().unwrap();
    assert!(
        !has_image(&last),
        "image under the summary is gone: {}",
        req_text(&last)
    );
    assert!(!req_text(&last).contains("IMAGE-PAYLOAD"));
    assert!(
        req_text(&last).contains("red bicycle"),
        "summary describes it"
    );
}

#[tokio::test]
async fn compacted_conversation_switched_to_openai_gets_summary_as_text() {
    let mut h = harness().await;
    h.agent.model = "claude-sonnet-5".into();
    let claude = Route::new(ProviderKind::Anthropic);
    let api = FakeOpenAi::start().await;
    let openai =
        Arc::new(OpenAiProvider::new(PLATFORM_OPENAI_KEY.into()).with_base_url(api.base.clone()));
    let set = ProviderSet::single(Arc::new(claude.clone())).with(openai);
    let l = AgentLoop::with_resolver(
        Arc::new(PlatformResolver::new(set)),
        h.store.clone(),
        pricing(),
        h.limits,
    )
    .with_compaction(Some(cfg()));
    claude.comp(comp_ok(SUMMARY, SIGNATURE));
    let (second, _) = two_runs_then_long(&h, &claude, &l, "k-switch").await;
    settle(&l).await;
    assert!(latest(&h, second.conversation_id.unwrap()).await.is_some());

    h.agent.model = GPT.into();
    api.push_text("You prefer tea.");
    let third = run(&h, &l, "k-switch", "what do I prefer?").await;
    assert_eq!(third.conversation_id, second.conversation_id);
    let reqs = api.requests();
    assert_eq!(reqs.len(), 1);
    let items = s(&Value::Array(input_items(&reqs[0])));
    assert!(
        items.contains("SUMMARY-TEXT-c0mp4ct"),
        "summary as text: {items}"
    );
    assert!(!items.contains(SIGNATURE), "no signature: {items}");
    assert!(
        !items.contains("FIRST-MSG-alpha"),
        "summarised message not sent"
    );
    assert!(items.contains("SECOND-MSG-beta"));
    assert!(items.find("SUMMARY-TEXT").unwrap() < items.find("SECOND-MSG-beta").unwrap());
}
