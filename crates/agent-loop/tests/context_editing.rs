//! context-editing tasks 2.1-2.3: the loop sends context editing to the
//! Claude providers only, logs the edits the provider applied and retries
//! once without context editing when the provider rejects it.

mod common;

use std::sync::{Arc, Mutex, OnceLock};

use agents_agent_loop::testing::{FakeProvider, response, text_response, tool_use_response};
use agents_agent_loop::{
    AgentLoop, Pricing, ProviderResolver, ResolvedProvider, RunResult, context_editing_from_config,
};
use agents_core::config::{ContextEditingConfig, PricingEntry, ProviderKind as ConfigKind};
use agents_core::tool::ToolOutput;
use agents_core::{RunId, TenantId};
use agents_model::{
    AppliedEdit, ContextEditing, ModelFamily, ModelProvider, ProviderError, ProviderKind,
    StopReason,
};
use agents_store::{CredentialSource, StoreError};
use async_trait::async_trait;
use common::{CallLog, Harness, RecordingTool};
use serde_json::json;

const EDITING: ContextEditing = ContextEditing {
    trigger_input_tokens: 60_000,
    keep_tool_uses: 5,
    clear_at_least_input_tokens: 20_000,
    clear_tool_inputs: true,
    keep_thinking_turns: None,
};

fn price(provider: ConfigKind, model: &str) -> PricingEntry {
    PricingEntry {
        provider,
        model: model.into(),
        input_per_mtok_micros: 1,
        output_per_mtok_micros: 1,
        cache_write_per_mtok_micros: 1,
        cache_read_per_mtok_micros: 1,
    }
}

fn loop_with(h: &Harness, provider: &FakeProvider, editing: Option<ContextEditing>) -> AgentLoop {
    let pricing = Pricing::new(vec![
        price(ConfigKind::Anthropic, common::MODEL),
        price(ConfigKind::Bedrock, common::MODEL),
        price(ConfigKind::OpenAi, "gpt-6.1-sol"),
    ]);
    AgentLoop::new(
        Arc::new(provider.clone()),
        h.store.clone(),
        pricing,
        h.limits,
    )
    .with_context_editing(editing)
}

fn tool(log: &CallLog) -> Arc<dyn agents_core::tool::Tool> {
    RecordingTool::new("lookup", log, |_| ToolOutput::ok("found")).arc()
}

/// Runs one tool call and a final reply; returns the run id and the
/// provider's requests.
async fn two_calls(
    h: &Harness,
    provider: &FakeProvider,
    editing: Option<ContextEditing>,
) -> (RunId, Vec<agents_model::MessagesRequest>) {
    let log = CallLog::default();
    provider.push_response(tool_use_response(&[("t1", "lookup", json!({}))]));
    provider.push_response(text_response("done"));
    let run_id = RunId::new();
    let out = loop_with(h, provider, editing)
        .run(h.input_with(run_id, common::thread("ce"), "look it up", vec![tool(&log)]))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    (run_id, provider.requests())
}

#[test]
fn config_maps_to_request_parameters() {
    logs();
    let config = ContextEditingConfig::default();
    assert_eq!(context_editing_from_config(&config), Some(EDITING));
    let custom = ContextEditingConfig {
        trigger_input_tokens: 1,
        keep_tool_uses: 0,
        clear_at_least_input_tokens: 0,
        clear_tool_inputs: false,
        keep_thinking_turns: Some(9),
        ..config.clone()
    };
    assert_eq!(
        context_editing_from_config(&custom),
        Some(ContextEditing {
            trigger_input_tokens: 1,
            keep_tool_uses: 0,
            clear_at_least_input_tokens: 0,
            clear_tool_inputs: false,
            keep_thinking_turns: Some(9),
        })
    );
    let off = ContextEditingConfig {
        enabled: false,
        ..config
    };
    assert_eq!(context_editing_from_config(&off), None);
}

#[tokio::test]
async fn anthropic_and_bedrock_calls_all_carry_context_editing() {
    logs();
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let h = Harness::new().await;
        let provider = FakeProvider::with_kind(kind);
        let (_, reqs) = two_calls(&h, &provider, Some(EDITING)).await;
        assert_eq!(reqs.len(), 2, "{kind:?}");
        for req in &reqs {
            assert_eq!(req.context_editing, Some(EDITING), "{kind:?}");
        }
    }
}

#[tokio::test]
async fn disabled_context_editing_is_never_sent() {
    logs();
    let h = Harness::new().await;
    let provider = FakeProvider::new();
    let (_, reqs) = two_calls(&h, &provider, None).await;
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().all(|r| r.context_editing.is_none()));
}

#[tokio::test]
async fn openai_calls_never_carry_context_editing() {
    logs();
    let mut h = Harness::new().await;
    h.agent.model = "gpt-6.1-sol".into();
    let provider = FakeProvider::with_kind(ProviderKind::OpenAi);
    let (_, reqs) = two_calls(&h, &provider, Some(EDITING)).await;
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().all(|r| r.context_editing.is_none()));
}

/// A tenant's own Anthropic key (BYOK) gets the same context editing.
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
async fn tenant_anthropic_key_calls_carry_context_editing() {
    logs();
    let h = Harness::new().await;
    let provider = FakeProvider::new();
    provider.push_response(text_response("hi"));
    let lp = AgentLoop::with_resolver(
        Arc::new(TenantResolver(provider.clone())),
        h.store.clone(),
        Pricing::new(vec![]),
        h.limits,
    )
    .with_context_editing(Some(EDITING));
    let out = lp.run(h.input("byok", "hello", vec![])).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].context_editing, Some(EDITING));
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

/// One process-wide log sink: a global subscriber avoids the per-thread
/// callsite interest races of `set_default` between parallel tests, so
/// every test installs it first and reads only the lines of its own run.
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

/// agent-runtime「上下文清理的記錄」: 清除被記錄.
#[tokio::test]
async fn applied_edits_are_logged_without_content() {
    logs();
    let h = Harness::new().await;
    let provider = FakeProvider::new();
    let mut reply = response(
        vec![json!({"type": "text", "text": "SECRET-REPLY-TEXT"})],
        StopReason::EndTurn,
    );
    reply.applied_edits = vec![
        AppliedEdit {
            kind: "clear_thinking_20251015".into(),
            cleared_count: 3,
            cleared_input_tokens: 15_000,
        },
        AppliedEdit {
            kind: "clear_tool_uses_20250919".into(),
            cleared_count: 8,
            cleared_input_tokens: 50_000,
        },
    ];
    provider.push_response(reply);
    let run_id = RunId::new();
    let out = loop_with(&h, &provider, Some(EDITING))
        .run(h.input_with(run_id, common::thread("logged"), "SECRET-USER-TEXT", vec![]))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);

    let lines = run_lines(run_id);
    let edited: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("context edited"))
        .collect();
    assert_eq!(edited.len(), 2, "{lines:?}");
    let tools = edited
        .iter()
        .find(|l| l.contains("clear_tool_uses_20250919"))
        .unwrap();
    assert!(tools.contains("INFO"), "{tools}");
    assert!(tools.contains(&h.agent.id.to_string()), "{tools}");
    assert!(tools.contains(&run_id.to_string()), "{tools}");
    assert!(tools.contains("cleared=8"), "{tools}");
    assert!(tools.contains("cleared_input_tokens=50000"), "{tools}");
    let thinking = edited
        .iter()
        .find(|l| l.contains("clear_thinking_20251015"))
        .unwrap();
    assert!(thinking.contains("cleared=3"), "{thinking}");
    assert!(
        thinking.contains("cleared_input_tokens=15000"),
        "{thinking}"
    );
    for line in &edited {
        assert!(!line.contains("SECRET"), "{line}");
    }
}

/// agent-runtime「上下文清理的記錄」: 未清除.
#[tokio::test]
async fn no_log_without_applied_edits() {
    logs();
    let h = Harness::new().await;
    let provider = FakeProvider::new();
    let (run_id, reqs) = two_calls(&h, &provider, Some(EDITING)).await;
    assert_eq!(reqs.len(), 2);
    let lines = run_lines(run_id);
    assert!(
        lines.iter().any(|l| l.contains("run finished")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("context edited")),
        "{lines:?}"
    );
}

/// A provider that rejects context editing: the call is retried once
/// without it and the run completes.
#[tokio::test]
async fn rejected_context_editing_is_retried_once_without_it() {
    logs();
    let h = Harness::new().await;
    let provider = FakeProvider::with_kind(ProviderKind::Bedrock);
    provider.push_error(
        ProviderError::InvalidRequest(
            "400 invalid_request_error: context_management: Extra inputs are not permitted".into(),
        ),
        vec![],
    );
    let log = CallLog::default();
    provider.push_response(tool_use_response(&[("t1", "lookup", json!({}))]));
    provider.push_response(text_response("done"));
    let run_id = RunId::new();
    let out = loop_with(&h, &provider, Some(EDITING))
        .run(h.input_with(
            run_id,
            common::thread("rejected"),
            "look it up",
            vec![tool(&log)],
        ))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert!(!out.context_lost);
    assert_eq!(out.model_calls, 3);

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].context_editing, Some(EDITING));
    // The retry is the same call without context editing.
    assert_eq!(reqs[1].context_editing, None);
    assert_eq!(reqs[1].messages, reqs[0].messages);
    // The rest of the run does without it.
    assert_eq!(reqs[2].context_editing, None);

    let lines = run_lines(run_id);
    let warn: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("rejected context editing"))
        .collect();
    assert_eq!(warn.len(), 1, "{lines:?}");
    assert!(warn[0].contains("WARN"), "{}", warn[0]);
}

/// The beta header named in the error counts as a rejection too.
#[tokio::test]
async fn rejected_beta_header_is_retried_without_context_editing() {
    logs();
    let h = Harness::new().await;
    let provider = FakeProvider::new();
    provider.push_error(
        ProviderError::InvalidRequest(
            "400 invalid_request_error: Unexpected value(s) `context-management-2025-06-27` \
             for the `anthropic-beta` header"
                .into(),
        ),
        vec![],
    );
    provider.push_response(text_response("ok"));
    let out = loop_with(&h, &provider, Some(EDITING))
        .run(h.input("beta", "hi", vec![]))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].context_editing.is_some());
    assert!(reqs[1].context_editing.is_none());
}

/// Other invalid requests are not retried, and a rejection is retried only
/// once.
#[tokio::test]
async fn other_invalid_requests_and_second_rejections_are_not_retried() {
    logs();
    let h = Harness::new().await;
    let provider = FakeProvider::new();
    provider.push_error(
        ProviderError::InvalidRequest("max_tokens: must be at most 128000".into()),
        vec![],
    );
    let out = loop_with(&h, &provider, Some(EDITING))
        .run(h.input("other", "hi", vec![]))
        .await;
    assert!(
        matches!(
            out.result,
            RunResult::ProviderError(ProviderError::InvalidRequest(_))
        ),
        "{:?}",
        out.result
    );
    assert_eq!(provider.request_count(), 1);

    let h = Harness::new().await;
    let provider = FakeProvider::new();
    for _ in 0..2 {
        provider.push_error(
            ProviderError::InvalidRequest("context_management: not supported".into()),
            vec![],
        );
    }
    let out = loop_with(&h, &provider, Some(EDITING))
        .run(h.input("twice", "hi", vec![]))
        .await;
    assert!(
        matches!(
            out.result,
            RunResult::ProviderError(ProviderError::InvalidRequest(_))
        ),
        "{:?}",
        out.result
    );
    assert_eq!(provider.request_count(), 2);
}
