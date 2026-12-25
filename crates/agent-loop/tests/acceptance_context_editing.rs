//! Blind acceptance tests (context-editing), agent loop side, from the spec
//! deltas only:
//! - agent-runtime 「長對話的上下文清理」: every model call of a run on a
//!   Claude-family provider (Anthropic, Bedrock, also with a tenant key)
//!   carries the configured context editing; OpenAI runs and a disabled
//!   config carry none; the stored history stays complete and append-only;
//!   tools still work after clearing.
//! - agent-runtime 「上下文清理的記錄」: applied edits are logged with agent,
//!   run, kind, count and tokens and no content; calls without edits log
//!   nothing.
//! - agent-skills 「告知模型發話者能否修改技能」 (loop part): the sender's
//!   skill-change note lives in the stored user message; no note without
//!   one; alternating senders give identical system prompt and tools.
//!
//! All log assertions share one process-wide subscriber (installed once) and
//! filter by run id, so several tests can run in this binary.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

use agents_agent_loop::testing::{FakeProvider, response, text_response, tool_use_response};
use agents_agent_loop::{
    AgentLoop, MessageContext, Pricing, ProviderResolver, ResolvedProvider, RunInput, RunOutcome,
    SkillEdits, TenantKeyRef, context_editing_from_config, prompt::user_content,
};
use agents_core::config::{ContextEditingConfig, PricingEntry, ProviderKind as PriceKind};
use agents_core::sandbox::ToolSandbox;
use agents_core::tool::{Tool, ToolOutput};
use agents_core::{RunId, TenantId};
use agents_model::{
    AppliedEdit, ContextEditing, MessagesRequest, MessagesResponse, ModelProvider, ProviderKind,
    StopReason,
};
use agents_store::{CredentialSource, KeyProvider, StoreError};
use async_trait::async_trait;
use common::{CallLog, Harness, RecordingTool, thread};
use serde_json::{Value, json};

// ---------------------------------------------------------------- logs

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

/// Installs the process-wide capturing subscriber (once) and returns it.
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

fn log_lines() -> Vec<String> {
    let bytes = logs().0.lock().unwrap().clone();
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Log lines about applied context edits (`context edited`) for `run`.
fn edit_lines(run: RunId) -> Vec<String> {
    let id = run.to_string();
    log_lines()
        .into_iter()
        .filter(|l| l.contains("context edited") && l.contains(&id))
        .collect()
}

/// Any log line mentioning context edits at all (for "no record" checks).
fn any_edit_lines(run: RunId) -> Vec<String> {
    let id = run.to_string();
    log_lines()
        .into_iter()
        .filter(|l| {
            l.contains(&id)
                && (l.contains("context edited")
                    || l.contains("clear_tool_uses")
                    || l.contains("clear_thinking")
                    || l.contains("cleared_input_tokens"))
        })
        .collect()
}

// ---------------------------------------------------------------- helpers

const GPT: &str = "gpt-6.1-sol";
const CLAUDE: &str = "claude-opus-5-5";
const SECRET_TOOL: &str = "SECRET-TOOL-OUTPUT-7f3a";
const SECRET_ARG: &str = "SECRET-TOOL-ARG-91bc";
const SECRET_USER: &str = "SECRET-USER-TEXT-55e1";

fn editing() -> ContextEditing {
    ContextEditing {
        trigger_input_tokens: 1000,
        keep_tool_uses: 2,
        clear_at_least_input_tokens: 500,
        clear_tool_inputs: true,
        keep_thinking_turns: Some(1),
    }
}

fn all_pricing() -> Pricing {
    let e = |provider, model: &str| PricingEntry {
        provider,
        model: model.into(),
        input_per_mtok_micros: 1,
        output_per_mtok_micros: 1,
        cache_write_per_mtok_micros: 1,
        cache_read_per_mtok_micros: 1,
    };
    Pricing::new(vec![
        e(PriceKind::Anthropic, CLAUDE),
        e(PriceKind::Bedrock, CLAUDE),
        e(PriceKind::OpenAi, GPT),
    ])
}

fn secret_tool(log: &CallLog) -> Arc<dyn Tool> {
    RecordingTool::new("probe", log, |_| ToolOutput::ok(SECRET_TOOL)).arc()
}

fn with_edits(mut r: MessagesResponse, edits: Vec<AppliedEdit>) -> MessagesResponse {
    r.applied_edits = edits;
    r
}

fn edit(kind: &str, count: u64, tokens: u64) -> AppliedEdit {
    AppliedEdit {
        kind: kind.into(),
        cleared_count: count,
        cleared_input_tokens: tokens,
    }
}

fn loop_for(h: &Harness, provider: &FakeProvider, ce: Option<ContextEditing>) -> AgentLoop {
    AgentLoop::new(
        Arc::new(provider.clone()),
        h.store.clone(),
        all_pricing(),
        h.limits,
    )
    .with_context_editing(ce)
}

fn input<'a>(
    h: &'a Harness,
    run_id: RunId,
    key: &str,
    text: &str,
    ctx: MessageContext,
    tools: Vec<Arc<dyn Tool>>,
) -> RunInput<'a> {
    RunInput {
        agent: &h.agent,
        run_id,
        conversation: thread(key),
        user_text: text.into(),
        context: ctx,
        tools,
        observer: None,
        skills: Vec::new(),
        trace: None,
        sandbox: Arc::new(h.sandbox.clone()) as Arc<dyn ToolSandbox>,
    }
}

fn ctx(name: &str, edits: Option<SkillEdits>) -> MessageContext {
    MessageContext {
        user_name: Some(name.into()),
        skill_edits: edits,
        ..Default::default()
    }
}

/// Removes `cache_control` everywhere (the loop may mark cache breakpoints
/// on what it sends; that is not a change of the conversation).
fn strip_cache(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(k, _)| k.as_str() != "cache_control")
                .map(|(k, v)| (k.clone(), strip_cache(v)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(strip_cache).collect()),
        other => other.clone(),
    }
}

fn first_text(msg: &Value) -> String {
    msg["content"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|b| b["text"].as_str())
        .unwrap_or_default()
        .to_owned()
}

fn ok(out: &RunOutcome) {
    assert!(out.result.is_success(), "{:?}", out.result);
}

// ================================================================ provider kinds

/// Anthropic API: every call of the run (incl. after tool use) carries it.
#[tokio::test]
async fn anthropic_runs_carry_context_editing_on_every_call() {
    let h = Harness::new().await;
    let log: CallLog = Default::default();
    let p = FakeProvider::with_kind(ProviderKind::Anthropic);
    p.push_response(tool_use_response(&[("t1", "probe", json!({"arg": "a"}))]));
    p.push_response(text_response("done"));
    let lp = loop_for(&h, &p, Some(editing()));
    let out = lp
        .run(input(
            &h,
            RunId::new(),
            "k-anth",
            "hi",
            ctx("u", None),
            vec![secret_tool(&log)],
        ))
        .await;
    ok(&out);
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    for r in &reqs {
        assert_eq!(r.context_editing, Some(editing()));
    }
}

#[tokio::test]
async fn bedrock_runs_carry_context_editing() {
    let h = Harness::new().await;
    let p = FakeProvider::with_kind(ProviderKind::Bedrock);
    p.push_response(text_response("done"));
    let lp = loop_for(&h, &p, Some(editing()));
    ok(&lp
        .run(input(
            &h,
            RunId::new(),
            "k-bed",
            "hi",
            ctx("u", None),
            vec![],
        ))
        .await);
    assert_eq!(p.requests()[0].context_editing, Some(editing()));
}

/// OpenAI provider (tenant or platform): never carries context editing.
#[tokio::test]
async fn openai_runs_never_carry_context_editing() {
    let mut h = Harness::new().await;
    h.agent.model = GPT.into();
    let log: CallLog = Default::default();
    let p = FakeProvider::with_kind(ProviderKind::OpenAi);
    p.push_response(tool_use_response(&[("t1", "probe", json!({"arg": "a"}))]));
    p.push_response(text_response("done"));
    let lp = loop_for(&h, &p, Some(editing()));
    ok(&lp
        .run(input(
            &h,
            RunId::new(),
            "k-oai",
            "hi",
            ctx("u", None),
            vec![secret_tool(&log)],
        ))
        .await);
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    for r in &reqs {
        assert_eq!(
            r.context_editing, None,
            "OpenAI must not carry context editing"
        );
    }
}

/// A resolver that hands out a tenant (BYOK) Claude provider.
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
async fn tenant_byok_claude_runs_carry_context_editing() {
    let h = Harness::new().await;
    let p = FakeProvider::with_kind(ProviderKind::Anthropic);
    p.push_response(text_response("done"));
    let lp = AgentLoop::with_resolver(
        Arc::new(TenantClaude(Arc::new(p.clone()))),
        h.store.clone(),
        all_pricing(),
        h.limits,
    )
    .with_context_editing(Some(editing()));
    let out = lp
        .run(input(
            &h,
            RunId::new(),
            "k-byok",
            "hi",
            ctx("u", None),
            vec![],
        ))
        .await;
    ok(&out);
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(p.requests()[0].context_editing, Some(editing()));
}

// ================================================================ config

#[test]
fn config_defaults_enable_context_editing() {
    let cfg = ContextEditingConfig::default();
    assert!(cfg.enabled);
    let ce = context_editing_from_config(&cfg).expect("enabled by default");
    assert_eq!(ce.trigger_input_tokens, cfg.trigger_input_tokens);
    assert_eq!(ce.keep_tool_uses, cfg.keep_tool_uses);
    assert_eq!(
        ce.clear_at_least_input_tokens,
        cfg.clear_at_least_input_tokens
    );
    assert_eq!(ce.clear_tool_inputs, cfg.clear_tool_inputs);
    assert_eq!(ce.keep_thinking_turns, cfg.keep_thinking_turns);
}

#[test]
fn config_values_are_adjustable() {
    let cfg = ContextEditingConfig {
        enabled: true,
        trigger_input_tokens: 123_456,
        keep_tool_uses: 9,
        clear_at_least_input_tokens: 7_777,
        clear_tool_inputs: false,
        keep_thinking_turns: Some(3),
    };
    assert_eq!(
        context_editing_from_config(&cfg),
        Some(ContextEditing {
            trigger_input_tokens: 123_456,
            keep_tool_uses: 9,
            clear_at_least_input_tokens: 7_777,
            clear_tool_inputs: false,
            keep_thinking_turns: Some(3),
        })
    );
}

/// 營運者關閉: the disabled config yields no context editing and the
/// requests carry none.
#[tokio::test]
async fn disabled_config_sends_no_context_editing() {
    let cfg = ContextEditingConfig {
        enabled: false,
        ..ContextEditingConfig::default()
    };
    let ce = context_editing_from_config(&cfg);
    assert_eq!(ce, None);
    let h = Harness::new().await;
    let p = FakeProvider::with_kind(ProviderKind::Anthropic);
    p.push_response(text_response("done"));
    ok(&loop_for(&h, &p, ce)
        .run(input(
            &h,
            RunId::new(),
            "k-off",
            "hi",
            ctx("u", None),
            vec![],
        ))
        .await);
    assert_eq!(p.requests()[0].context_editing, None);
}

#[tokio::test]
async fn loop_without_configuration_sends_no_context_editing() {
    let h = Harness::new().await;
    let p = FakeProvider::with_kind(ProviderKind::Anthropic);
    p.push_response(text_response("done"));
    let lp = AgentLoop::new(
        Arc::new(p.clone()),
        h.store.clone(),
        all_pricing(),
        h.limits,
    );
    ok(&lp
        .run(input(
            &h,
            RunId::new(),
            "k-none",
            "hi",
            ctx("u", None),
            vec![],
        ))
        .await);
    assert_eq!(p.requests()[0].context_editing, None);
}

// ================================================================ history

/// 長對話被清理 / 短對話不清工具內容: whatever the provider clears, the platform
/// keeps and re-sends the complete history; the stored history equals what
/// is sent and only grows.
#[tokio::test]
async fn stored_history_is_never_modified_by_clearing() {
    let h = Harness::new().await;
    let log: CallLog = Default::default();
    let p = FakeProvider::with_kind(ProviderKind::Anthropic);
    let lp = loop_for(&h, &p, Some(editing()));

    // Run 1: two tool rounds; the provider reports clearing on the second call.
    p.push_response(tool_use_response(&[(
        "t1",
        "probe",
        json!({"arg": SECRET_ARG}),
    )]));
    p.push_response(with_edits(
        tool_use_response(&[("t2", "probe", json!({"arg": "b"}))]),
        vec![edit("clear_tool_uses_20250919", 1, 5000)],
    ));
    p.push_response(with_edits(
        text_response("first done"),
        vec![edit("clear_thinking_20251015", 1, 300)],
    ));
    let out1 = lp
        .run(input(
            &h,
            RunId::new(),
            "k-hist",
            "first",
            ctx("u", None),
            vec![secret_tool(&log)],
        ))
        .await;
    ok(&out1);
    let conv = out1.conversation_id.expect("conversation");
    let after1 = h.history(conv).await;
    common::assert_history_valid(&after1);
    let snapshot1: Vec<(String, Value)> = after1
        .iter()
        .map(|m| (format!("{:?}", m.role), m.content.clone()))
        .collect();
    // tool_use with its input and the tool result are stored verbatim.
    let stored = serde_json::to_string(&snapshot1).unwrap();
    assert!(stored.contains(SECRET_TOOL), "tool result kept in history");
    assert!(stored.contains(SECRET_ARG), "tool input kept in history");

    // Run 2 in the same conversation.
    p.push_response(text_response("second done"));
    let out2 = lp
        .run(input(
            &h,
            RunId::new(),
            "k-hist",
            "second",
            ctx("u", None),
            vec![secret_tool(&log)],
        ))
        .await;
    ok(&out2);
    assert_eq!(out2.conversation_id, Some(conv));
    let after2 = h.history(conv).await;
    // Append-only: the first run's messages are unchanged.
    assert!(after2.len() > after1.len());
    for (i, (role, content)) in snapshot1.iter().enumerate() {
        assert_eq!(&format!("{:?}", after2[i].role), role, "role at {i}");
        assert_eq!(&after2[i].content, content, "stored message {i} modified");
    }

    // What was sent in run 2 is the complete history (old tool content incl.).
    let reqs = p.requests();
    let last = reqs.last().unwrap();
    assert_eq!(last.context_editing, Some(editing()));
    let sent = serde_json::to_string(&last.messages).unwrap();
    assert!(sent.contains(SECRET_TOOL), "old tool result still sent");
    assert!(sent.contains(SECRET_ARG), "old tool input still sent");
    assert_eq!(
        last.messages.len(),
        after2.len() - 1,
        "all but the new reply sent"
    );
    for (i, m) in last.messages.iter().enumerate() {
        assert_eq!(
            strip_cache(&m["content"]),
            strip_cache(&after2[i].content),
            "sent message {i} differs from stored"
        );
    }
}

/// 需要已清除的內容: after a clearing, the model can call tools again.
#[tokio::test]
async fn tools_still_work_after_clearing() {
    let h = Harness::new().await;
    let log: CallLog = Default::default();
    let p = FakeProvider::with_kind(ProviderKind::Anthropic);
    let lp = loop_for(&h, &p, Some(editing()));
    p.push_response(with_edits(
        tool_use_response(&[("t9", "probe", json!({"arg": "reread"}))]),
        vec![edit("clear_tool_uses_20250919", 4, 20_000)],
    ));
    p.push_response(text_response("re-read"));
    let out = lp
        .run(input(
            &h,
            RunId::new(),
            "k-reread",
            "read again",
            ctx("u", None),
            vec![secret_tool(&log)],
        ))
        .await;
    ok(&out);
    assert_eq!(log.lock().unwrap().len(), 1, "tool called after clearing");
    let reqs = p.requests();
    let results = common::last_tool_results(&reqs[1]);
    assert_eq!(results.len(), 1);
    assert!(results[0].to_string().contains(SECRET_TOOL));
    assert_eq!(reqs[1].context_editing, Some(editing()));
}

// ================================================================ logging

/// 清除被記錄: 8 tool uses / 50,000 tokens are logged with agent, run and
/// kind, without any tool or conversation content.
#[tokio::test]
async fn applied_edits_are_logged_without_content() {
    let _ = logs();
    let h = Harness::new().await;
    let log: CallLog = Default::default();
    let p = FakeProvider::with_kind(ProviderKind::Anthropic);
    let lp = loop_for(&h, &p, Some(editing()));
    p.push_response(tool_use_response(&[(
        "t1",
        "probe",
        json!({"arg": SECRET_ARG}),
    )]));
    p.push_response(with_edits(
        text_response("done"),
        vec![
            edit("clear_tool_uses_20250919", 8, 50_000),
            edit("clear_thinking_20251015", 2, 3_100),
        ],
    ));
    let run = RunId::new();
    ok(&lp
        .run(input(
            &h,
            run,
            "k-log",
            SECRET_USER,
            ctx("u", None),
            vec![secret_tool(&log)],
        ))
        .await);

    let lines = edit_lines(run);
    assert!(!lines.is_empty(), "applied edits must be logged; got none");
    let tool_line = lines
        .iter()
        .find(|l| l.contains("clear_tool_uses_20250919"))
        .unwrap_or_else(|| panic!("tool clearing logged: {lines:#?}"));
    assert!(tool_line.contains("50000"), "{tool_line}");
    assert!(
        tool_line.contains("=8 ") || tool_line.ends_with("=8") || tool_line.contains("=8,"),
        "cleared count 8: {tool_line}"
    );
    let agent_ref = [h.agent.id.to_string(), h.agent.key.to_string()];
    assert!(
        agent_ref.iter().any(|a| tool_line.contains(a.as_str())),
        "agent identified: {tool_line}"
    );
    let thinking_line = lines
        .iter()
        .find(|l| l.contains("clear_thinking_20251015"))
        .unwrap_or_else(|| panic!("thinking clearing logged: {lines:#?}"));
    assert!(thinking_line.contains("3100"), "{thinking_line}");

    for l in &lines {
        for secret in [SECRET_TOOL, SECRET_ARG, SECRET_USER, "done"] {
            assert!(
                !l.contains(secret),
                "log line leaks content {secret:?}: {l}"
            );
        }
    }
}

/// 未清除: calls without applied edits produce no clearing record.
#[tokio::test]
async fn no_edits_no_log() {
    let _ = logs();
    let h = Harness::new().await;
    let log: CallLog = Default::default();
    let p = FakeProvider::with_kind(ProviderKind::Anthropic);
    let lp = loop_for(&h, &p, Some(editing()));
    p.push_response(tool_use_response(&[("t1", "probe", json!({"arg": "x"}))]));
    p.push_response(text_response("done"));
    let run = RunId::new();
    ok(&lp
        .run(input(
            &h,
            run,
            "k-nolog",
            "hi",
            ctx("u", None),
            vec![secret_tool(&log)],
        ))
        .await);
    // The subscriber is live: the run logged something else under its id
    // or at least the buffer is being written.
    assert!(!log_lines().is_empty(), "subscriber captures logs");
    assert!(any_edit_lines(run).is_empty(), "{:#?}", any_edit_lines(run));
}

// ================================================================ [context] notes

#[test]
fn user_content_notes_skill_changes_only_when_set() {
    let none = user_content("hi", &ctx("Ken", None));
    let none_ctx = none[0]["text"].as_str().unwrap();
    assert!(none_ctx.starts_with("[context]"), "{none_ctx}");
    assert!(!none_ctx.to_lowercase().contains("skill"), "{none_ctx}");

    let allowed = user_content("hi", &ctx("Ken", Some(SkillEdits::Allowed)));
    let a = allowed[0]["text"].as_str().unwrap().to_lowercase();
    assert!(a.contains("skill changes") && a.contains("allowed"), "{a}");
    assert!(!a.contains("not allowed"), "{a}");

    for denied in [
        SkillEdits::NotAllowed,
        SkillEdits::NotAllowedLineGroupOwnerOnly,
    ] {
        let d = user_content("hi", &ctx("Ken", Some(denied)));
        let t = d[0]["text"].as_str().unwrap().to_lowercase();
        assert!(
            t.contains("skill changes") && t.contains("not allowed"),
            "{t}"
        );
    }
    let og = user_content(
        "hi",
        &ctx("Ken", Some(SkillEdits::NotAllowedLineGroupOwnerOnly)),
    );
    let t = og[0]["text"].as_str().unwrap().to_lowercase();
    assert!(t.contains("line") && t.contains("owner"), "{t}");

    assert_eq!(SkillEdits::from_allowed(true), SkillEdits::Allowed);
    assert_eq!(SkillEdits::from_allowed(false), SkillEdits::NotAllowed);
    // Scheduled runs: no sender, no note.
    let sched = user_content("tick", &MessageContext::default());
    assert!(
        !sched[0]["text"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("skill")
    );
}

/// The note is stored with the message (history), and alternating senders
/// give byte-identical system prompt and tool list.
#[tokio::test]
async fn note_is_stored_and_alternating_senders_keep_prompt_and_tools() {
    let h = Harness::new().await;
    let log: CallLog = Default::default();
    let p = FakeProvider::with_kind(ProviderKind::Anthropic);
    let lp = loop_for(&h, &p, Some(editing()));
    let senders = [
        ("Owner", Some(SkillEdits::Allowed)),
        ("Guest", Some(SkillEdits::NotAllowedLineGroupOwnerOnly)),
        ("Owner", Some(SkillEdits::Allowed)),
        ("Outsider", Some(SkillEdits::NotAllowed)),
    ];
    let mut conv = None;
    for (i, (name, edits)) in senders.iter().enumerate() {
        p.push_response(text_response(&format!("reply {i}")));
        let out = lp
            .run(input(
                &h,
                RunId::new(),
                "k-alt",
                &format!("msg {i}"),
                ctx(name, *edits),
                vec![secret_tool(&log)],
            ))
            .await;
        ok(&out);
        conv = out.conversation_id;
    }
    let reqs = p.requests();
    assert_eq!(reqs.len(), 4);
    let sys0 = serde_json::to_string(&reqs[0].system).unwrap();
    let tools0 = serde_json::to_string(&reqs[0].tools).unwrap();
    for r in &reqs[1..] {
        assert_eq!(
            serde_json::to_string(&r.system).unwrap(),
            sys0,
            "system prompt changed"
        );
        assert_eq!(
            serde_json::to_string(&r.tools).unwrap(),
            tools0,
            "tool list changed"
        );
    }
    // Each request's latest user message carries its sender's note; the
    // earlier notes are in the re-sent history unchanged.
    let last = reqs.last().unwrap();
    let user_ctx: Vec<String> = last
        .messages
        .iter()
        .filter(|m| m["role"] == "user")
        .map(first_text)
        .collect();
    assert_eq!(user_ctx.len(), 4, "{user_ctx:#?}");
    assert!(
        user_ctx[0].contains("allowed for this sender") || !user_ctx[0].contains("not allowed")
    );
    assert!(user_ctx[0].to_lowercase().contains("skill changes"));
    assert!(
        user_ctx[1].to_lowercase().contains("not allowed"),
        "{}",
        user_ctx[1]
    );
    assert!(
        !user_ctx[2].to_lowercase().contains("not allowed"),
        "{}",
        user_ctx[2]
    );
    assert!(
        user_ctx[3].to_lowercase().contains("not allowed"),
        "{}",
        user_ctx[3]
    );

    // Stored history holds the notes too.
    let hist = h.history(conv.unwrap()).await;
    let stored: Vec<String> = hist
        .iter()
        .filter(|m| format!("{:?}", m.role) == "User")
        .map(|m| first_text(&json!({"content": m.content})))
        .collect();
    assert_eq!(stored.len(), 4);
    assert!(
        stored[1].to_lowercase().contains("not allowed"),
        "{stored:#?}"
    );
    assert!(
        stored[0].to_lowercase().contains("skill changes"),
        "{stored:#?}"
    );
}

/// Scheduled-style runs (no sender, no note) carry no skill change note.
#[tokio::test]
async fn run_without_note_has_none_in_context() {
    let h = Harness::new().await;
    let p = FakeProvider::with_kind(ProviderKind::Anthropic);
    p.push_response(text_response("ok"));
    ok(&loop_for(&h, &p, Some(editing()))
        .run(input(
            &h,
            RunId::new(),
            "k-sched",
            "tick",
            MessageContext::default(),
            vec![],
        ))
        .await);
    let reqs = p.requests();
    let t = first_text(reqs[0].messages.last().unwrap()).to_lowercase();
    assert!(t.starts_with("[context]"), "{t}");
    assert!(!t.contains("skill"), "{t}");
}

// keep imports used
#[allow(dead_code)]
fn _unused(_: &MessagesRequest) -> MessagesResponse {
    response(vec![], StopReason::EndTurn)
}
