//! conversation-compaction tasks 4.1-4.5 and compaction-platform-summary
//! tasks 3.2-3.3: compacted history assembly (the summary as leading user
//! text), the trigger conditions, the background summary call (single
//! flight, never waited for, an ordinary request with the transcript), the
//! summary model and its fallback, failures and their suspension, and the
//! metering of summary calls.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use agents_agent_loop::compaction::{
    COMPACTION_INSTRUCTIONS, is_cached_summary_request, is_summary_request,
};
use agents_agent_loop::testing::{FakeProvider, response, text_response, usage};
use agents_agent_loop::{
    AgentLoop, BudgetGuard, Pricing, ProviderResolver, ResolvedProvider, RunOutcome,
};
use agents_core::config::{
    CompactionConfig, PlatformPrice, PricingEntry, ProviderKind as ConfigKind,
};
use agents_core::{AgentSpec, RunId, TenantId};
use agents_model::{
    ContextEditing, CreateOutcome, MessagesRequest, ModelFamily, ModelProvider, ProviderError,
    ProviderKind, StopReason,
};
use agents_store::{AgentStore, CompactionKind, CredentialSource, NewCompaction, StoreError};
use async_trait::async_trait;
use common::Harness;
use serde_json::{Value, json};

const EDITING: ContextEditing = ContextEditing {
    trigger_input_tokens: 60_000,
    keep_tool_uses: 5,
    clear_at_least_input_tokens: 20_000,
    clear_tool_inputs: true,
    keep_thinking_turns: Some(2),
};

const HAIKU: &str = "claude-haiku-4-5";

/// The fake responses report 100 input tokens, so a trigger of 100 fires
/// after every run and 101 never does.
fn config(trigger: u64, keep: u64) -> CompactionConfig {
    CompactionConfig {
        enabled: true,
        trigger_prompt_tokens: trigger,
        keep_recent_runs: keep,
        max_tokens: 4096,
        // Not about the benefit gate (compaction-summary-size D2).
        min_summarized_tokens: 0,
        ..Default::default()
    }
}

/// `config` with `HAIKU` as the separately configured summary model
/// ($1 / $5 per Mtok).
fn haiku_config(trigger: u64, keep: u64) -> CompactionConfig {
    CompactionConfig {
        model: Some(HAIKU.into()),
        price: Some(PlatformPrice {
            input_per_mtok_micros: 1_000_000,
            output_per_mtok_micros: 5_000_000,
            cache_write_per_mtok_micros: 1_250_000,
            cache_read_per_mtok_micros: 100_000,
        }),
        ..config(trigger, keep)
    }
}

fn price(provider: ConfigKind, model: &str) -> PricingEntry {
    PricingEntry {
        provider,
        model: model.into(),
        input_per_mtok_micros: 3_000_000,
        output_per_mtok_micros: 15_000_000,
        cache_write_per_mtok_micros: 3_750_000,
        cache_read_per_mtok_micros: 300_000,
    }
}

fn pricing() -> Pricing {
    Pricing::new(vec![
        price(ConfigKind::Anthropic, common::MODEL),
        price(ConfigKind::Bedrock, common::MODEL),
        price(ConfigKind::OpenAi, "gpt-6.1-sol"),
    ])
}

fn loop_with(
    h: &Harness,
    provider: Arc<dyn ModelProvider>,
    compaction: Option<CompactionConfig>,
) -> AgentLoop {
    AgentLoop::new(provider, h.store.clone(), pricing(), h.limits)
        .with_context_editing(Some(EDITING))
        .with_compaction(compaction)
}

/// A summary answer: one text block, `end_turn`.
fn summary_reply(summary: &str, input: u64, output: u64) -> agents_model::MessagesResponse {
    let mut r = text_response(summary);
    r.usage = usage(input, output);
    r
}

/// A stored platform summary.
fn summary_block(summary: &str) -> Value {
    json!({"type": "text", "text": summary})
}

async fn run(lp: &AgentLoop, h: &Harness, run_id: RunId, key: &str, text: &str) -> RunOutcome {
    let out = lp
        .run(h.input_with(run_id, common::thread(key), text, vec![]))
        .await;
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

/// The text blocks of each request message, in order (`<S>` for the
/// summary text `[先前對話摘要]\nS`), without the dynamic `[context]` line
/// of user messages.
fn texts(req: &MessagesRequest) -> Vec<String> {
    req.messages
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|b| match b["type"].as_str() {
            Some("text") => {
                let t = b["text"].as_str().unwrap();
                if let Some(summary) = t.strip_prefix("[先前對話摘要]\n") {
                    return Some(format!("<{summary}>"));
                }
                (!t.starts_with("[context]")).then(|| t.to_owned())
            }
            _ => None,
        })
        .collect()
}

/// The transcript a summary request sends.
fn transcript(req: &MessagesRequest) -> String {
    assert_eq!(req.messages.len(), 1, "{:?}", req.messages);
    assert_eq!(req.messages[0]["role"], "user");
    let content = req.messages[0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    content[0]["text"].as_str().unwrap().to_owned()
}

fn mentions_compaction(req: &MessagesRequest) -> bool {
    serde_json::to_string(&req.messages)
        .unwrap()
        .contains("\"type\":\"compaction\"")
        || req.compaction.is_some()
        || req
            .anthropic_beta()
            .is_some_and(|b| b.contains("compact-2026-09-04"))
}

/// agent-runtime「長對話被壓縮」「再次壓縮」 (tasks 3.2, 3.3), with the
/// transcript summary request: a separately configured summary model
/// cannot read the run model's cache (idle-warm-compaction D1), so it gets
/// the transcript. The cached summary request is covered by
/// tests/cached_summary.rs.
#[tokio::test]
async fn long_conversation_is_compacted_and_later_runs_send_the_summary() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, Arc::new(p.clone()), Some(haiku_config(100, 1)));

    // Run 1: over the trigger, but with one run kept there is nothing to
    // summarize yet.
    p.push_response(text_response("a1"));
    run(&lp, &h, RunId::new(), "c", "u1").await;
    lp.wait_for_compactions().await;
    assert_eq!(p.request_count(), 1);

    // Run 2: run 1 is summarized in the background.
    p.push_response(text_response("a2"));
    p.push_response(summary_reply("S1", 500, 50));
    let out = run(&lp, &h, RunId::new(), "c", "u2").await;
    lp.wait_for_compactions().await;
    let reqs = p.requests();
    assert_eq!(reqs.len(), 3);
    let turn = &reqs[1];
    let compact = &reqs[2];
    assert!(is_summary_request(compact));
    assert_eq!(
        compact.system,
        vec![json!({"type": "text", "text": COMPACTION_INSTRUCTIONS})]
    );
    assert!(compact.tools.is_empty());
    assert_eq!(compact.context_editing, None);
    assert_eq!(compact.compaction, None);
    assert_eq!(compact.anthropic_beta(), None);
    assert_eq!(compact.max_tokens, 4096);
    assert_eq!(compact.model, HAIKU);
    assert_eq!(compact.effort, turn.effort);
    // The summary request's prefix is never read again: no prompt caching
    // (3.6); ordinary turns keep it.
    assert!(!compact.cache_prompt);
    assert!(turn.cache_prompt);
    let t = transcript(compact);
    assert!(t.contains("[使用者] u1"), "{t}");
    assert!(t.contains("[助理] a1"), "{t}");
    assert!(!t.contains("u2"), "{t}");
    assert!(!t.contains("[先前摘要]"), "{t}");

    let conversation = out.conversation_id.unwrap();
    let record = agent_store(&h)
        .await
        .latest_usable_compaction(conversation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.kind, CompactionKind::Platform);
    assert_eq!(record.through_seq, 2);
    assert_eq!(record.block, summary_block("S1"));
    assert_eq!(record.model, HAIKU);
    assert_eq!(record.prompt_tokens_before, 100);

    // Run 3: the summary as leading user text, merged with the first kept
    // user message, then the stored messages after it.
    p.push_response(text_response("a3"));
    p.push_response(summary_reply("S2", 500, 50));
    run(&lp, &h, RunId::new(), "c", "u3").await;
    lp.wait_for_compactions().await;
    let reqs = p.requests();
    let turn = &reqs[3];
    assert_eq!(texts(turn), vec!["<S1>", "u2", "a2", "u3"]);
    assert_eq!(turn.messages[0]["role"], "user");
    assert_eq!(
        turn.messages[0]["content"][0],
        json!({"type": "text", "text": "[先前對話摘要]\nS1"})
    );
    let roles: Vec<&str> = turn
        .messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "user"]);
    assert!(!mentions_compaction(turn));
    assert_eq!(turn.context_editing, Some(EDITING));
    assert_eq!(
        turn.anthropic_beta().as_deref(),
        Some("context-management-2025-06-27")
    );

    // Re-compaction (「再次壓縮」): the old summary first, then the messages
    // after it.
    let again = &reqs[4];
    assert!(is_summary_request(again));
    let t = transcript(again);
    assert!(t.starts_with("[先前摘要]\nS1\n\n"), "{t}");
    assert!(t.contains("[使用者] u2") && t.contains("[助理] a2"), "{t}");
    assert!(!t.contains("u1"), "{t}");

    // Run 4 sends only the newest summary.
    p.push_response(text_response("a4"));
    let lp_off = loop_with(&h, Arc::new(p.clone()), Some(config(1_000_000, 1)));
    run(&lp_off, &h, RunId::new(), "c", "u4").await;
    let turn = &p.requests()[5];
    assert_eq!(texts(turn), vec!["<S2>", "u3", "a3", "u4"]);

    // The stored history is complete and unchanged.
    let stored = h.history(conversation).await;
    assert_eq!(stored.len(), 8);
    for m in &stored {
        assert!(!m.content.to_string().contains("先前對話摘要"), "{m:?}");
    }
}

/// Bedrock (and therefore every Claude provider) is compacted too.
#[tokio::test]
async fn bedrock_runs_are_compacted() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::with_kind(ProviderKind::Bedrock);
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(100, 0)));
    p.push_response(text_response("a1"));
    p.push_response(summary_reply("S", 10, 1));
    run(&lp, &h, RunId::new(), "b", "u1").await;
    lp.wait_for_compactions().await;
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    assert!(is_summary_request(&reqs[1]));
}

/// agent-runtime「營運者關閉」: with compaction off, stored summaries are
/// ignored and no new ones are made.
#[tokio::test]
async fn disabled_compaction_sends_the_full_history() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    p.push_response(text_response("a1"));
    let first = loop_with(&h, Arc::new(p.clone()), None);
    let out = run(&first, &h, RunId::new(), "off", "u1").await;
    agent_store(&h)
        .await
        .insert_compaction(&NewCompaction {
            conversation_id: out.conversation_id.unwrap(),
            through_seq: 2,
            kind: CompactionKind::Platform,
            block: summary_block("OLD"),
            model: common::MODEL.into(),
            prompt_tokens_before: 90_000,
            trigger: agents_store::CompactionTrigger::Threshold,
            prefix_read_at: None,
            kept_tool_results: None,
        })
        .await
        .unwrap();

    for off in [
        None,
        Some(CompactionConfig {
            enabled: false,
            ..config(1, 0)
        }),
    ] {
        p.push_response(text_response("a"));
        let lp = loop_with(&h, Arc::new(p.clone()), off);
        run(&lp, &h, RunId::new(), "off", "next").await;
        lp.wait_for_compactions().await;
        let reqs = p.requests();
        let last = reqs.last().unwrap();
        assert!(!is_summary_request(last));
        assert_eq!(texts(last)[0], "u1");
    }
    assert_eq!(p.request_count(), 3);

    // Turned back on, the stored summary is used.
    p.push_response(text_response("a"));
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(1_000_000, 1)));
    run(&lp, &h, RunId::new(), "off", "on again").await;
    let last = p.requests().pop().unwrap();
    assert_eq!(texts(&last)[0], "<OLD>");
}

/// agent-runtime「摘要無法再使用」: a provider summary from before platform
/// summaries is sent as text (never its signature or a compaction block),
/// and the next compaction builds on it.
#[tokio::test]
async fn provider_summaries_are_used_as_text() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    p.push_response(text_response("a1"));
    let first = loop_with(&h, Arc::new(p.clone()), None);
    let out = run(&first, &h, RunId::new(), "old", "u1").await;
    let conversation = out.conversation_id.unwrap();
    agent_store(&h)
        .await
        .insert_compaction(&NewCompaction {
            conversation_id: conversation,
            through_seq: 2,
            kind: CompactionKind::Provider,
            block: json!({"type": "compaction", "content": "OLD", "signature": "sig"}),
            model: common::MODEL.into(),
            prompt_tokens_before: 90_000,
            trigger: agents_store::CompactionTrigger::Threshold,
            prefix_read_at: None,
            kept_tool_results: None,
        })
        .await
        .unwrap();

    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(100, 1)));
    // Run 2: the provider summary's text leads; nothing new to summarize yet
    // (the summary covers run 1 and run 2 is kept verbatim).
    p.push_response(text_response("a2"));
    run(&lp, &h, RunId::new(), "old", "u2").await;
    lp.wait_for_compactions().await;
    // Run 3: run 2 is summarized on top of the provider summary (by the
    // configured summary model, so with the transcript).
    let lp = loop_with(&h, Arc::new(p.clone()), Some(haiku_config(100, 1)));
    p.push_response(text_response("a3"));
    p.push_response(summary_reply("NEW", 10, 1));
    run(&lp, &h, RunId::new(), "old", "u3").await;
    lp.wait_for_compactions().await;
    let reqs = p.requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(texts(&reqs[1]), vec!["<OLD>", "u2"]);
    assert_eq!(texts(&reqs[2]), vec!["<OLD>", "u2", "a2", "u3"]);
    for r in &reqs[1..3] {
        assert!(!mentions_compaction(r));
        assert!(
            !serde_json::to_string(&r.messages)
                .unwrap()
                .contains("\"signature\"")
        );
    }
    let t = transcript(&reqs[3]);
    assert!(t.contains("[先前摘要]") && t.contains("OLD"), "{t}");
    assert!(t.contains("[使用者] u2"), "{t}");
    assert!(!t.contains("[使用者] u1"), "{t}");
    let record = agent_store(&h)
        .await
        .latest_usable_compaction(conversation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.block, summary_block("NEW"));
}

/// agent-runtime「未達門檻」.
#[tokio::test]
async fn below_the_trigger_nothing_is_compacted() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(101, 0)));
    for text in ["u1", "u2"] {
        p.push_response(text_response("a"));
        run(&lp, &h, RunId::new(), "small", text).await;
        lp.wait_for_compactions().await;
    }
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    assert!(!reqs.iter().any(is_summary_request));
}

/// The trigger counts cache reads and writes too (the prompt after context
/// editing).
#[tokio::test]
async fn the_trigger_counts_cached_prompt_tokens() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(1_000, 0)));
    let mut reply = text_response("a");
    reply.usage = agents_model::Usage {
        input_tokens: 10,
        output_tokens: 5,
        cache_creation_input_tokens: 400,
        cache_read_input_tokens: 590,
    };
    p.push_response(reply);
    p.push_response(summary_reply("S", 10, 1));
    let out = run(&lp, &h, RunId::new(), "cached", "u1").await;
    lp.wait_for_compactions().await;
    assert_eq!(p.request_count(), 2);
    let record = agent_store(&h)
        .await
        .latest_usable_compaction(out.conversation_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.prompt_tokens_before, 1_000);
}

/// agent-runtime「OpenAI provider」.
#[tokio::test]
async fn openai_runs_are_never_compacted() {
    logs();
    let mut h = Harness::new().await;
    h.agent.model = "gpt-6.1-sol".into();
    let p = FakeProvider::with_kind(ProviderKind::OpenAi);
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(1, 0)));
    p.push_response(text_response("a"));
    run(&lp, &h, RunId::new(), "oa", "u1").await;
    lp.wait_for_compactions().await;
    assert_eq!(p.request_count(), 1);
}

/// A failed run is not compacted.
#[tokio::test]
async fn failed_runs_are_not_compacted() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(1, 0)));
    p.push_response(text_response("a"));
    run(&lp, &h, RunId::new(), "f", "u1").await;
    lp.wait_for_compactions().await;
    // The compaction after run 1 found no scripted response (it failed);
    // run 2 then fails outright.
    assert_eq!(p.request_count(), 2);
    p.push_error(ProviderError::Other("down".into()), vec![]);
    let out = lp
        .run(h.input_with(RunId::new(), common::thread("f"), "u2", vec![]))
        .await;
    assert!(!out.result.is_success());
    lp.wait_for_compactions().await;
    assert_eq!(p.request_count(), 3);
}

/// A plain-text summary is never the reason for a rejected request, so an
/// invalid request of a compacted conversation is an ordinary provider
/// error: no retry with the full history (task 3.3).
#[tokio::test]
async fn an_invalid_request_with_a_summary_is_a_provider_error() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    p.push_response(text_response("a1"));
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(1_000_000, 1)));
    let out = run(&lp, &h, RunId::new(), "rej", "u1").await;
    let conversation = out.conversation_id.unwrap();
    agent_store(&h)
        .await
        .insert_compaction(&NewCompaction {
            conversation_id: conversation,
            through_seq: 2,
            kind: CompactionKind::Platform,
            block: summary_block("S"),
            model: common::MODEL.into(),
            prompt_tokens_before: 1,
            trigger: agents_store::CompactionTrigger::Threshold,
            prefix_read_at: None,
            kept_tool_results: None,
        })
        .await
        .unwrap();
    p.push_error(
        ProviderError::InvalidRequest("messages.0: something about compaction".into()),
        vec![],
    );
    let out = lp
        .run(h.input_with(RunId::new(), common::thread("rej"), "u2", vec![]))
        .await;
    assert!(
        matches!(
            out.result,
            agents_agent_loop::RunResult::ProviderError(ProviderError::InvalidRequest(_))
        ),
        "{:?}",
        out.result
    );
    assert_eq!(out.model_calls, 1);
    assert_eq!(p.request_count(), 2);
    // The summary stays in use.
    let record = agent_store(&h)
        .await
        .latest_usable_compaction(conversation)
        .await
        .unwrap()
        .unwrap();
    assert!(record.unusable_at.is_none());
}

/// agent-runtime「換模型後的已壓縮對話」: another Claude model reads the
/// same summary text; nothing is retried.
#[tokio::test]
async fn another_claude_model_reads_the_same_summary() {
    logs();
    let mut h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = AgentLoop::new(
        Arc::new(p.clone()),
        h.store.clone(),
        Pricing::new(vec![
            price(ConfigKind::Anthropic, common::MODEL),
            price(ConfigKind::Anthropic, "claude-sonnet-5"),
        ]),
        h.limits,
    )
    .with_compaction(Some(config(100, 1)));
    p.push_response(text_response("a1"));
    run(&lp, &h, RunId::new(), "switch", "u1").await;
    lp.wait_for_compactions().await;
    p.push_response(text_response("a2"));
    p.push_response(summary_reply("S1", 10, 1));
    run(&lp, &h, RunId::new(), "switch", "u2").await;
    lp.wait_for_compactions().await;

    h.agent.model = "claude-sonnet-5".into();
    p.push_response(text_response("a3"));
    let lp = AgentLoop::new(
        Arc::new(p.clone()),
        h.store.clone(),
        Pricing::new(vec![price(ConfigKind::Anthropic, "claude-sonnet-5")]),
        h.limits,
    )
    .with_compaction(Some(config(1_000_000, 1)));
    let out = run(&lp, &h, RunId::new(), "switch", "u3").await;
    assert_eq!(out.model_calls, 1);
    let last = p.requests().pop().unwrap();
    assert_eq!(last.model, "claude-sonnet-5");
    assert_eq!(texts(&last), vec!["<S1>", "u2", "a2", "u3"]);
}

/// agent-runtime「額度用盡不壓縮」.
#[tokio::test]
async fn exhausted_quota_makes_no_compaction_call() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let guard = Arc::new(Guard::new(1));
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(1, 0))).with_budget(guard.clone());
    p.push_response(text_response("a"));
    run(&lp, &h, RunId::new(), "q", "u1").await;
    lp.wait_for_compactions().await;
    assert_eq!(guard.checks.load(Ordering::SeqCst), 2);
    assert_eq!(p.request_count(), 1);
}

/// agent-runtime「被取代的對話」.
#[tokio::test]
async fn superseded_conversations_are_not_compacted() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let notify = Arc::new(tokio::sync::Notify::new());
    let guard = Arc::new(Guard {
        // The compaction's quota check (the second one) waits until the
        // conversation was superseded.
        gate: Some((1, notify.clone())),
        ..Guard::new(usize::MAX)
    });
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(1, 0))).with_budget(guard);
    p.push_response(text_response("a"));
    p.push_response(summary_reply("S", 1, 1));
    let out = run(&lp, &h, RunId::new(), "sup", "u1").await;
    let conversation = out.conversation_id.unwrap();
    assert!(
        agent_store(&h)
            .await
            .supersede_conversation(conversation)
            .await
            .unwrap()
    );
    notify.notify_one();
    lp.wait_for_compactions().await;
    assert_eq!(p.request_count(), 1);
    assert!(
        agent_store(&h)
            .await
            .latest_usable_compaction(conversation)
            .await
            .unwrap()
            .is_none()
    );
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

async fn until(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..500 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

/// agent-runtime「壓縮進行中收到新訊息」: the reply is returned before the
/// compaction finishes, the next run does not wait, and messages stored
/// after the compaction started follow the summary.
#[tokio::test]
async fn runs_never_wait_for_a_compaction_in_progress() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let gated = Gated {
        inner: p.clone(),
        started: Arc::default(),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let lp = loop_with(&h, Arc::new(gated.clone()), Some(config(100, 0)));

    p.push_response(text_response("a1"));
    let out = run(&lp, &h, RunId::new(), "busy", "u1").await;
    // run() returned although the compaction is held.
    let started = gated.started.clone();
    until("the compaction to start", || {
        started.load(Ordering::SeqCst) == 1
    })
    .await;

    // A new run goes ahead with the history it has; its own compaction is
    // skipped (one per conversation at a time).
    p.push_response(text_response("a2"));
    run(&lp, &h, RunId::new(), "busy", "u2").await;
    assert_eq!(gated.started.load(Ordering::SeqCst), 1);
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(texts(&reqs[1]), vec!["u1", "a1", "u2"]);

    p.push_response(summary_reply("S1", 1, 1));
    gated.release.add_permits(1);
    lp.wait_for_compactions().await;
    let record = agent_store(&h)
        .await
        .latest_usable_compaction(out.conversation_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.through_seq, 2);

    // Messages stored after the compaction started follow the summary.
    p.push_response(text_response("a3"));
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(1_000_000, 0)));
    run(&lp, &h, RunId::new(), "busy", "u3").await;
    let last = p.requests().pop().unwrap();
    assert_eq!(texts(&last), vec!["<S1>", "u2", "a2", "u3"]);
}

/// Queues one scripted summary outcome.
type Script = Box<dyn Fn(&FakeProvider)>;

/// The WARN lines of `run_id` about the compaction.
fn compaction_warnings(run_id: RunId) -> Vec<String> {
    run_lines(run_id)
        .into_iter()
        .filter(|l| l.contains("WARN") && l.contains("conversation compaction"))
        .collect()
}

fn assert_field(line: &str, field: &str, value: &str) {
    let at = line
        .find(field)
        .unwrap_or_else(|| panic!("{field} missing: {line}"));
    assert!(
        line[at..].starts_with(&format!("{field}{value}"))
            || line[at..].starts_with(&format!("{field}\"{value}\"")),
        "{line} / {field}{value}"
    );
}

/// agent-runtime「壓縮失敗」: nothing is stored, one warning names the stop
/// reason or error class only, and the next run sends the history as
/// before. A summary cut off at `max_tokens` is no summary.
#[tokio::test]
async fn failed_compactions_store_nothing() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(100, 0)));

    let mut empty = response(vec![], StopReason::EndTurn);
    empty.usage = usage(70, 0);
    let mut cut = text_response("SECRET-PARTIAL summary");
    cut.stop_reason = StopReason::MaxTokens;
    let refused = response(
        vec![json!({"type": "text", "text": "SECRET-REFUSAL"})],
        StopReason::Refusal,
    );
    let blank = summary_reply("  \n", 1, 1);
    let failures: Vec<(Script, (&str, &str))> = vec![
        (
            Box::new(move |p| p.push_response(empty.clone())),
            ("stop_reason=", "end_turn"),
        ),
        (
            Box::new(move |p| p.push_response(cut.clone())),
            ("stop_reason=", "max_tokens"),
        ),
        (
            Box::new(move |p| p.push_response(refused.clone())),
            ("stop_reason=", "refusal"),
        ),
        (
            Box::new(move |p| p.push_response(blank.clone())),
            ("stop_reason=", "end_turn"),
        ),
        (
            Box::new(|p| {
                p.push_error(
                    ProviderError::Transient {
                        retry_after: None,
                        message: "SECRET-DETAIL overloaded".into(),
                    },
                    vec![usage(1, 0)],
                )
            }),
            ("error_class=", "transient"),
        ),
    ];
    for (i, (script, (field, value))) in failures.iter().enumerate() {
        // One conversation per failure: two in a row would suspend it.
        let key = format!("fail-{i}");
        p.push_response(text_response("a"));
        script(&p);
        let run_id = RunId::new();
        let out = run(&lp, &h, run_id, &key, "u0").await;
        lp.wait_for_compactions().await;
        let warn = compaction_warnings(run_id);
        assert_eq!(warn.len(), 1, "{warn:?}");
        assert!(
            warn[0].contains("conversation compaction failed"),
            "{warn:?}"
        );
        assert_field(&warn[0], field, value);
        assert_field(&warn[0], "consecutive=", "1");
        assert!(!warn[0].contains("SECRET"), "{}", warn[0]);
        assert!(
            agent_store(&h)
                .await
                .latest_usable_compaction(out.conversation_id.unwrap())
                .await
                .unwrap()
                .is_none()
        );
        // The next run sends the full history, starting with the first
        // message.
        p.push_response(text_response("b"));
        let off = loop_with(&h, Arc::new(p.clone()), None);
        run(&off, &h, RunId::new(), &key, "next").await;
        assert_eq!(texts(&p.requests().pop().unwrap())[0], "u0");
    }
}

/// Two failed compactions in a row suspend compaction of the conversation
/// until restart (D4); the summary already in use stays in use.
#[tokio::test]
async fn consecutive_failures_suspend_compaction_until_restart() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(100, 0)));

    // A good summary, then two failures.
    p.push_response(text_response("a1"));
    p.push_response(summary_reply("S1", 500, 50));
    let out = run(&lp, &h, RunId::new(), "bad", "u1").await;
    lp.wait_for_compactions().await;
    let conversation = out.conversation_id.unwrap();
    for i in 2..=3 {
        p.push_response(text_response("a"));
        p.push_error(ProviderError::Other("down".into()), vec![]);
        let run_id = RunId::new();
        run(&lp, &h, run_id, "bad", &format!("u{i}")).await;
        lp.wait_for_compactions().await;
        let warn = compaction_warnings(run_id);
        assert!(
            warn.iter()
                .any(|l| l.contains("conversation compaction failed")
                    && l.contains(&format!("consecutive={}", i - 1))),
            "{warn:?}"
        );
        assert_eq!(
            warn.iter()
                .any(|l| l.contains("suspended for this conversation until restart")),
            i == 3,
            "{warn:?}"
        );
        let rec = agent_store(&h)
            .await
            .latest_usable_compaction(conversation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec.block, summary_block("S1"));
    }
    let calls = p.request_count();
    // Suspended: the next run makes no summary call, and still sends S1.
    p.push_response(text_response("a4"));
    run(&lp, &h, RunId::new(), "bad", "u4").await;
    lp.wait_for_compactions().await;
    assert_eq!(
        p.request_count(),
        calls + 1,
        "no compaction call while suspended"
    );
    let last = p.requests().pop().unwrap();
    assert_eq!(texts(&last)[0], "<S1>");

    // After a restart (a new loop) the conversation is compacted again.
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(100, 0)));
    p.push_response(text_response("a5"));
    p.push_response(summary_reply("S2", 1, 1));
    run(&lp, &h, RunId::new(), "bad", "u5").await;
    lp.wait_for_compactions().await;
    let rec = agent_store(&h)
        .await
        .latest_usable_compaction(conversation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.block, summary_block("S2"));
}

/// agent-runtime「摘要含少數亂碼」: a summary with U+FFFD is stored and
/// used; only the count is logged.
#[tokio::test]
async fn summaries_with_replacement_characters_are_kept() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(100, 0)));
    let garbled = "單位\u{FFFD}\u{FFFD}(SECRET-GARBLED";
    p.push_response(text_response("a1"));
    p.push_response(summary_reply(garbled, 500, 50));
    let run_id = RunId::new();
    let out = run(&lp, &h, run_id, "fffd", "u1").await;
    lp.wait_for_compactions().await;
    let rec = agent_store(&h)
        .await
        .latest_usable_compaction(out.conversation_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.block, summary_block(garbled));
    let lines = run_lines(run_id);
    let done: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("conversation compacted"))
        .collect();
    assert_eq!(done.len(), 1, "{lines:?}");
    assert!(done[0].contains("replacement_chars=2"), "{}", done[0]);
    assert!(compaction_warnings(run_id).is_empty(), "{lines:?}");
    for l in &lines {
        assert!(!l.contains("SECRET") && !l.contains("單位"), "{l}");
    }

    p.push_response(text_response("a2"));
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(1_000_000, 0)));
    run(&lp, &h, RunId::new(), "fffd", "u2").await;
    let last = p.requests().pop().unwrap();
    assert_eq!(texts(&last)[0], format!("<{garbled}>"));
}

/// agent-runtime「壓縮被記錄」: one info line with counts and the model,
/// never the summary text.
#[tokio::test]
async fn a_compaction_is_logged_without_content() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(100, 0)));
    p.push_response(text_response("a1"));
    p.push_response(summary_reply("SECRET-SUMMARY 摘要", 1, 1));
    let run_id = RunId::new();
    let out = run(&lp, &h, run_id, "log", "u1").await;
    lp.wait_for_compactions().await;
    let lines = run_lines(run_id);
    let done: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("conversation compacted"))
        .collect();
    assert_eq!(done.len(), 1, "{lines:?}");
    let line = done[0];
    assert!(line.contains("INFO"), "{line}");
    assert!(
        line.contains(&out.conversation_id.unwrap().to_string()),
        "{line}"
    );
    assert!(line.contains("through_seq=2"), "{line}");
    assert!(line.contains("prompt_tokens_before=100"), "{line}");
    assert!(line.contains("summary_chars=17"), "{line}");
    assert!(line.contains("replacement_chars=0"), "{line}");
    assert!(line.contains(&format!("model={}", common::MODEL)), "{line}");
    for l in &lines {
        assert!(!l.contains("SECRET"), "{l}");
    }
}

#[derive(Debug, sqlx::FromRow)]
struct KindRow {
    run_id: String,
    conversation_id: Option<String>,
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
        "SELECT run_id, conversation_id, model, call_kind, input_tokens, output_tokens,
                cost_micros
         FROM model_usage ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    rows
}

/// usage-metering「壓縮呼叫」「壓縮計入額度」.
#[tokio::test]
async fn compaction_calls_are_metered_and_count_to_the_quota() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let guard = Arc::new(Guard::new(usize::MAX));
    let lp = loop_with(&h, Arc::new(p.clone()), Some(config(100, 0))).with_budget(guard.clone());
    p.push_response(text_response("a1"));
    p.push_response(summary_reply("S", 80_000, 3_000));
    let run_id = RunId::new();
    let out = run(&lp, &h, run_id, "meter", "u1").await;
    lp.wait_for_compactions().await;

    let rows = kind_rows(&h).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let conversation = out.conversation_id.unwrap().to_string();
    assert_eq!(rows[0].call_kind, "turn");
    let c = &rows[1];
    assert_eq!(c.call_kind, "compaction");
    assert_eq!(c.run_id, run_id.to_string());
    assert_eq!(c.conversation_id.as_deref(), Some(conversation.as_str()));
    assert_eq!(c.model, common::MODEL);
    assert_eq!((c.input_tokens, c.output_tokens), (80_000, 3_000));
    // 80k * $3/M + 3k * $15/M = $0.24 + $0.045.
    assert_eq!(c.cost_micros, 285_000);
    // Platform costs of both calls reach the quota.
    let recorded = guard.recorded.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1], 285_000);
}

/// usage-metering「另外指定的摘要模型」: the configured summary model writes
/// the summary and is metered with its own price; the run's effort is
/// passed on (the wire body drops it for models without adaptive
/// thinking).
#[tokio::test]
async fn a_configured_summary_model_is_used_and_metered_with_its_price() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let guard = Arc::new(Guard::new(usize::MAX));
    let lp =
        loop_with(&h, Arc::new(p.clone()), Some(haiku_config(100, 0))).with_budget(guard.clone());
    p.push_response(text_response("a1"));
    p.push_response(summary_reply("S", 80_000, 3_000));
    let run_id = RunId::new();
    let out = run(&lp, &h, run_id, "haiku", "u1").await;
    lp.wait_for_compactions().await;

    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].model, common::MODEL);
    assert!(is_summary_request(&reqs[1]));
    assert_eq!(reqs[1].model, HAIKU);
    assert_eq!(reqs[1].effort, reqs[0].effort);
    let rec = agent_store(&h)
        .await
        .latest_usable_compaction(out.conversation_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.model, HAIKU);
    assert_eq!(rec.block, summary_block("S"));

    let rows = kind_rows(&h).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[1].call_kind, "compaction");
    assert_eq!(rows[1].model, HAIKU);
    // 80k * $1/M + 3k * $5/M = $0.08 + $0.015.
    assert_eq!(rows[1].cost_micros, 95_000);
    assert_eq!(guard.recorded.lock().unwrap()[1], 95_000);
    let lines = run_lines(run_id);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("conversation compacted") && l.contains("model=claude-haiku-4-5")),
        "{lines:?}"
    );
}

/// agent-runtime「另外指定的摘要模型 context 不足」, usage-metering「壓縮改用
/// 執行模型」: a rejected (or summary-less) call of the configured model is
/// retried once with the run's model in the same compaction; both calls
/// are metered with their own price.
#[tokio::test]
async fn a_rejected_summary_model_falls_back_to_the_run_model() {
    let rejections: Vec<(Script, (&str, &str))> = vec![
        (
            Box::new(|p| {
                p.push_error(
                    ProviderError::ContextTooLong("prompt is too long: 356700 tokens".into()),
                    vec![],
                )
            }),
            ("error_class=", "context_too_long"),
        ),
        (
            Box::new(|p| {
                p.push_error(
                    ProviderError::InvalidRequest("model not supported".into()),
                    vec![usage(10, 0)],
                )
            }),
            ("error_class=", "invalid_request"),
        ),
        (
            Box::new(|p| {
                p.push_response(response(vec![], StopReason::Refusal));
            }),
            ("stop_reason=", "refusal"),
        ),
    ];
    for (script, (field, value)) in rejections {
        let logged = format!("{field}{value}");
        logs();
        let h = Harness::new().await;
        let p = FakeProvider::new();
        let lp = loop_with(&h, Arc::new(p.clone()), Some(haiku_config(100, 0)));
        p.push_response(text_response("a1"));
        script(&p);
        p.push_response(summary_reply("FROM-RUN-MODEL", 80_000, 3_000));
        let run_id = RunId::new();
        let out = run(&lp, &h, run_id, "fallback", "u1").await;
        lp.wait_for_compactions().await;

        let reqs = p.requests();
        assert_eq!(reqs.len(), 3, "{logged}");
        assert_eq!(reqs[1].model, HAIKU);
        assert_eq!(reqs[2].model, common::MODEL);
        // The configured model got the transcript (another model cannot
        // read the run's cache); the retry with the run's model repeats
        // the run's last request (idle-warm-compaction D1).
        assert!(is_summary_request(&reqs[1]) && !is_cached_summary_request(&reqs[1]));
        assert!(reqs[1].tools.is_empty());
        assert!(is_cached_summary_request(&reqs[2]));
        assert_eq!(reqs[2].tools, reqs[0].tools);
        assert_eq!(
            reqs[2].messages[..reqs[0].messages.len()],
            reqs[0].messages[..]
        );

        let rec = agent_store(&h)
            .await
            .latest_usable_compaction(out.conversation_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec.model, common::MODEL, "{logged}");
        assert_eq!(rec.block, summary_block("FROM-RUN-MODEL"));

        let rows = kind_rows(&h).await;
        let compactions: Vec<&KindRow> = rows
            .iter()
            .filter(|r| r.call_kind == "compaction")
            .collect();
        let last = compactions.last().unwrap();
        assert_eq!(last.model, common::MODEL);
        // The run's model at the platform price: $0.24 + $0.045.
        assert_eq!(last.cost_micros, 285_000);
        if value != "context_too_long" {
            // The rejected call had usage: metered with the Haiku price.
            assert_eq!(compactions.len(), 2, "{rows:?}");
            assert_eq!(compactions[0].model, HAIKU);
            assert_eq!(compactions[0].run_id, run_id.to_string());
        }
        let warn = compaction_warnings(run_id);
        assert!(warn.is_empty(), "the compaction succeeded: {warn:?}");
        let lines = run_lines(run_id);
        let retry: Vec<&String> = lines
            .iter()
            .filter(|l| l.contains("WARN") && l.contains("retrying with the run's model"))
            .collect();
        assert_eq!(retry.len(), 1, "{lines:?}");
        assert_field(retry[0], field, value);
        assert_field(retry[0], "summary_model=", HAIKU);
    }
}

/// Other errors of the configured model (e.g. overloaded) are not retried
/// with the run's model; when both attempts fail it is one failed
/// compaction.
#[tokio::test]
async fn summary_model_failures_count_once() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let lp = loop_with(&h, Arc::new(p.clone()), Some(haiku_config(100, 0)));

    // Transient: no fallback.
    p.push_response(text_response("a1"));
    p.push_error(
        ProviderError::Transient {
            retry_after: None,
            message: "overloaded".into(),
        },
        vec![],
    );
    let run_id = RunId::new();
    run(&lp, &h, run_id, "both", "u1").await;
    lp.wait_for_compactions().await;
    assert_eq!(p.request_count(), 2);
    let warn = compaction_warnings(run_id);
    assert_eq!(warn.len(), 1, "{warn:?}");
    assert_field(&warn[0], "consecutive=", "1");
    assert_field(&warn[0], "model=", HAIKU);

    // Both attempts fail: one more failure (2 in a row: suspended).
    p.push_response(text_response("a2"));
    p.push_error(ProviderError::ContextTooLong("too long".into()), vec![]);
    p.push_error(ProviderError::ContextTooLong("too long".into()), vec![]);
    let run_id = RunId::new();
    let out = run(&lp, &h, run_id, "both", "u2").await;
    lp.wait_for_compactions().await;
    assert_eq!(p.request_count(), 5);
    let warn = compaction_warnings(run_id);
    let failed: Vec<&String> = warn
        .iter()
        .filter(|l| l.contains("conversation compaction failed"))
        .collect();
    assert_eq!(failed.len(), 1, "{warn:?}");
    assert_field(failed[0], "consecutive=", "2");
    assert_field(failed[0], "model=", common::MODEL);
    assert!(
        agent_store(&h)
            .await
            .latest_usable_compaction(out.conversation_id.unwrap())
            .await
            .unwrap()
            .is_none()
    );
}

/// A configured summary model equal to the run's model is the run's model:
/// one attempt, the platform price.
#[tokio::test]
async fn a_summary_model_equal_to_the_run_model_has_no_fallback() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let cfg = CompactionConfig {
        model: Some(common::MODEL.into()),
        ..haiku_config(100, 0)
    };
    let lp = loop_with(&h, Arc::new(p.clone()), Some(cfg));
    p.push_response(text_response("a1"));
    p.push_error(ProviderError::ContextTooLong("too long".into()), vec![]);
    run(&lp, &h, RunId::new(), "same", "u1").await;
    lp.wait_for_compactions().await;
    assert_eq!(p.request_count(), 2);

    p.push_response(text_response("a2"));
    p.push_response(summary_reply("S", 80_000, 3_000));
    run(&lp, &h, RunId::new(), "same", "u2").await;
    lp.wait_for_compactions().await;
    let rows = kind_rows(&h).await;
    let last = rows.last().unwrap();
    assert_eq!(last.call_kind, "compaction");
    assert_eq!(last.model, common::MODEL);
    assert_eq!(last.cost_micros, 285_000);
}

/// Allows the first `allowed` checks, refuses the rest; sums recorded
/// costs. With `gate`, check number `gate.0` waits for `gate.1`.
struct Guard {
    allowed: usize,
    checks: AtomicUsize,
    recorded: Mutex<Vec<u64>>,
    gate: Option<(usize, Arc<tokio::sync::Notify>)>,
}

impl Guard {
    fn new(allowed: usize) -> Self {
        Self {
            allowed,
            checks: AtomicUsize::new(0),
            recorded: Mutex::default(),
            gate: None,
        }
    }
}

#[async_trait]
impl BudgetGuard for Guard {
    async fn allows(&self, _agent: &AgentSpec) -> bool {
        let n = self.checks.fetch_add(1, Ordering::SeqCst);
        if let Some((at, notify)) = &self.gate
            && *at == n
        {
            notify.notified().await;
        }
        n < self.allowed
    }

    async fn recorded(&self, _agent: &AgentSpec, cost_micros: u64) {
        self.recorded.lock().unwrap().push(cost_micros);
    }
}

/// A tenant's own Anthropic key (BYOK): compacted too, metered as a tenant
/// call, and the platform quota is not consulted.
struct TenantResolver(FakeProvider);

#[async_trait]
impl ProviderResolver for TenantResolver {
    async fn resolve(
        &self,
        _tenant: TenantId,
        _model: &str,
    ) -> Result<Option<ResolvedProvider>, StoreError> {
        Ok(Some(ResolvedProvider {
            provider: Arc::new(self.0.clone()) as Arc<dyn ModelProvider>,
            source: CredentialSource::Tenant,
            key: None,
        }))
    }

    async fn planned_source(
        &self,
        _tenant: TenantId,
        _model: &str,
    ) -> Result<Option<CredentialSource>, StoreError> {
        Ok(Some(CredentialSource::Tenant))
    }

    fn platform_kind(&self, _family: ModelFamily) -> Option<ProviderKind> {
        None
    }

    fn platform(&self, _family: ModelFamily) -> Option<ResolvedProvider> {
        None
    }
}

#[tokio::test]
async fn tenant_key_runs_are_compacted_without_the_platform_quota() {
    logs();
    for cfg in [config(100, 0), haiku_config(100, 0)] {
        let h = Harness::new().await;
        let p = FakeProvider::new();
        let guard = Arc::new(Guard::new(0));
        let summary_model = cfg.model.clone().unwrap_or_else(|| common::MODEL.into());
        let lp = AgentLoop::with_resolver(
            Arc::new(TenantResolver(p.clone())),
            h.store.clone(),
            Pricing::new(vec![]),
            h.limits,
        )
        .with_compaction(Some(cfg))
        .with_budget(guard.clone());
        p.push_response(text_response("a1"));
        p.push_response(summary_reply("S", 10, 1));
        run(&lp, &h, RunId::new(), "byok", "u1").await;
        lp.wait_for_compactions().await;
        let reqs = p.requests();
        assert_eq!(reqs.len(), 2);
        // The configured summary model goes through the tenant's key too.
        assert_eq!(reqs[1].model, summary_model);
        assert_eq!(guard.checks.load(Ordering::SeqCst), 0);
        let rows = kind_rows(&h).await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].call_kind, "compaction");
        assert_eq!(rows[1].model, summary_model);
        assert_eq!(rows[1].cost_micros, 0);
    }
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One process-wide log sink (see tests/context_editing.rs).
static LOGS: OnceLock<Capture> = OnceLock::new();

fn logs() -> &'static Capture {
    LOGS.get_or_init(|| {
        let capture = Capture::default();
        let sink = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();
        capture
    })
}

/// The captured log lines of `run_id`.
fn run_lines(run_id: RunId) -> Vec<String> {
    let id = run_id.to_string();
    String::from_utf8(logs().0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .filter(|l| l.contains(&id))
        .map(str::to_owned)
        .collect()
}

/// agent-runtime「壓縮的效益門檻」(compaction-summary-size D2): a threshold
/// compaction whose messages to summarize are a small run (estimated from
/// the prompt's real size by bytes) makes no summary call; with the
/// minimum at 0 the same conversation is compacted as before.
#[tokio::test]
async fn a_threshold_compaction_with_too_little_new_is_skipped_unless_off() {
    logs();
    for (min, compacted) in [(10_000, false), (0, true)] {
        let h = Harness::new().await;
        let p = FakeProvider::new();
        let cfg = CompactionConfig {
            min_summarized_tokens: min,
            ..config(1_000, 0)
        };
        let lp = loop_with(&h, Arc::new(p.clone()), Some(cfg));
        let mut reply = text_response("a1");
        reply.usage = usage(20_000, 5);
        p.push_response(reply);
        p.push_response(summary_reply("S", 10, 1));
        let out = run(&lp, &h, RunId::new(), "gate", "u1").await;
        lp.wait_for_compactions().await;
        let reqs = p.requests();
        assert_eq!(reqs.iter().any(is_summary_request), compacted, "min {min}");
        let record = agent_store(&h)
            .await
            .latest_usable_compaction(out.conversation_id.unwrap())
            .await
            .unwrap();
        assert_eq!(record.is_some(), compacted, "min {min}");
        let rows = h.usage_rows().await.len();
        assert_eq!(rows, if compacted { 2 } else { 1 }, "min {min}");
    }
}

/// agent-runtime「新內容足夠照常壓縮」: a threshold compaction whose run to
/// summarize is most of the prompt is compacted with the default minimum.
#[tokio::test]
async fn a_threshold_compaction_with_enough_new_is_compacted() {
    logs();
    let h = Harness::new().await;
    let p = FakeProvider::new();
    let cfg = CompactionConfig {
        min_summarized_tokens: CompactionConfig::default().min_summarized_tokens,
        ..config(1_000, 0)
    };
    let lp = loop_with(&h, Arc::new(p.clone()), Some(cfg));
    let mut reply = text_response("a1");
    reply.usage = usage(50_000, 5);
    p.push_response(reply);
    p.push_response(summary_reply("S", 10, 1));
    let big = format!("u1 {}", "x".repeat(30_000));
    run(&lp, &h, RunId::new(), "gate-big", &big).await;
    lp.wait_for_compactions().await;
    assert!(p.requests().iter().any(is_summary_request));
}
