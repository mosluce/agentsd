//! Blind acceptance tests (conversation-compaction), model side:
//! - usage-metering 「壓縮呼叫」: a compaction stream with zero top-level
//!   usage and its real usage in `usage.iterations` is metered from the
//!   iterations; ordinary turns are unchanged.
//! - agent-runtime 「長對話壓縮」 / 「已壓縮的對話」 (wire part): compaction
//!   requests and requests carrying a compaction block reach the Claude
//!   providers (Anthropic, Bedrock bearer / SigV4) with the compaction beta;
//!   the block is sent back exactly as received.
//! - model-provider 「已壓縮的對話換到 OpenAI」: the summary is sent as text,
//!   without its signature.

mod common;

use agents_model::{
    AnthropicProvider, BedrockAuth, BedrockProvider, COMPACTION_BETA, CONTEXT_MANAGEMENT_BETA,
    Compaction, ContextEditing, MessagesRequest, ModelProvider, RetryPolicy, StopReason,
    openai_wire_body, sse::parse_stream,
};
use aws_credential_types::Credentials;
use aws_credential_types::provider::SharedCredentialsProvider;
use common::{Captured, MockResponse, MockServer, fixture};
use serde_json::{Value, json};
use std::time::Duration;

const API_KEY: &str = "sk-ant-test-FAKE-0123456789abcdef";
const BEARER: &str = "bedrock-test-FAKE-0123456789abcdef";
const SUMMARY: &str = "SUMMARY-TEXT: user prefers tea; Drive file DRV-42";
const SIGNATURE: &str = "SIG-0123456789-abcdef-signature";

fn fast() -> RetryPolicy {
    RetryPolicy::deterministic(1, Duration::from_millis(1), Duration::from_millis(2))
}

fn betas(r: &Captured) -> Vec<String> {
    r.header("anthropic-beta")
        .map(|v| v.split(',').map(|s| s.trim().to_owned()).collect())
        .unwrap_or_default()
}

fn block() -> Value {
    json!({"type": "compaction", "content": SUMMARY, "signature": SIGNATURE})
}

fn editing() -> ContextEditing {
    ContextEditing {
        trigger_input_tokens: 60_000,
        keep_tool_uses: 5,
        clear_at_least_input_tokens: 20_000,
        clear_tool_inputs: true,
        keep_thinking_turns: Some(2),
    }
}

fn compacted_history() -> Vec<Value> {
    vec![
        json!({"role": "assistant", "content": [block()]}),
        json!({"role": "user", "content": [{"type": "text", "text": "KEPT-USER-MSG"}]}),
        json!({"role": "assistant", "content": [{"type": "text", "text": "KEPT-REPLY"}]}),
        json!({"role": "user", "content": [{"type": "text", "text": "NEW-QUESTION"}]}),
    ]
}

fn plain_history() -> Vec<Value> {
    vec![
        json!({"role": "user", "content": [{"type": "text", "text": "OLD-1"}]}),
        json!({"role": "assistant", "content": [{"type": "text", "text": "OLD-REPLY"}]}),
        json!({"role": "user", "content": [{"type": "text", "text": "RECENT"}]}),
    ]
}

fn events(evs: &[Value]) -> String {
    evs.iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

/// A compaction stream as observed on Bedrock (design 1.1 spike): the block
/// arrives whole in `content_block_start`, top-level usage is zero, the real
/// usage is in `usage.iterations`.
fn compaction_stream() -> String {
    events(&[
        json!({"type": "message_start", "message": {"id": "msg_c", "type": "message",
            "role": "assistant", "model": "claude-sonnet-5", "content": [], "stop_reason": null,
            "usage": {"input_tokens": 0, "output_tokens": 0,
                      "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": block()}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "compaction", "stop_sequence": null},
            "usage": {"input_tokens": 0, "output_tokens": 0,
                      "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0,
                      "iterations": [{"type": "compaction", "input_tokens": 80_000,
                                      "output_tokens": 3_000,
                                      "cache_creation_input_tokens": 0,
                                      "cache_read_input_tokens": 0}]}}),
        json!({"type": "message_stop"}),
    ])
}

/// An ordinary turn whose usage also carries a single `message` iteration.
fn turn_stream_with_iterations() -> String {
    events(&[
        json!({"type": "message_start", "message": {"id": "msg_t", "type": "message",
            "role": "assistant", "model": "claude-sonnet-5", "content": [], "stop_reason": null,
            "usage": {"input_tokens": 1200, "output_tokens": 1,
                      "cache_creation_input_tokens": 300, "cache_read_input_tokens": 4000}}}),
        json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "ok"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null},
            "usage": {"input_tokens": 1200, "output_tokens": 50,
                      "cache_creation_input_tokens": 300, "cache_read_input_tokens": 4000,
                      "iterations": [{"type": "message", "input_tokens": 1200, "output_tokens": 50,
                                      "cache_creation_input_tokens": 300,
                                      "cache_read_input_tokens": 4000}]}}),
        json!({"type": "message_stop"}),
    ])
}

fn static_credentials() -> SharedCredentialsProvider {
    SharedCredentialsProvider::new(Credentials::new(
        "AKIDEXAMPLETEST01",
        "FAKE-secret-key-0123456789",
        None,
        None,
        "test",
    ))
}

fn compaction_request() -> MessagesRequest {
    MessagesRequest::new("claude-sonnet-5")
        .system(vec![
            json!({"type": "text", "text": "You are a test agent."}),
        ])
        .messages(plain_history())
        .max_tokens(8_192)
        .compaction(Compaction::new("Summarise; keep IDs."))
}

fn compacted_request(with_editing: bool) -> MessagesRequest {
    let r = MessagesRequest::new("claude-sonnet-5")
        .system(vec![
            json!({"type": "text", "text": "You are a test agent."}),
        ])
        .messages(compacted_history());
    if with_editing {
        r.context_editing(editing())
    } else {
        r
    }
}

// ---------------------------------------------------------------- parsing / metering

#[test]
fn compaction_stream_parses_block_and_iteration_usage() {
    let resp = parse_stream(compaction_stream().as_bytes()).unwrap();
    assert_eq!(resp.stop_reason, StopReason::Compaction);
    assert_eq!(
        resp.content,
        vec![block()],
        "block kept exactly as received"
    );
    assert_eq!(resp.usage.input_tokens, 80_000);
    assert_eq!(resp.usage.output_tokens, 3_000);
    assert_eq!(resp.usage.cache_creation_input_tokens, 0);
    assert_eq!(resp.usage.cache_read_input_tokens, 0);
}

#[test]
fn ordinary_turn_usage_unchanged_by_message_iteration() {
    let resp = parse_stream(turn_stream_with_iterations().as_bytes()).unwrap();
    assert_eq!(resp.stop_reason, StopReason::EndTurn);
    assert_eq!(resp.usage.input_tokens, 1200);
    assert_eq!(resp.usage.output_tokens, 50);
    assert_eq!(resp.usage.cache_creation_input_tokens, 300);
    assert_eq!(resp.usage.cache_read_input_tokens, 4000);
}

#[test]
fn split_usage_is_summed_over_iterations() {
    let stream = events(&[
        json!({"type": "message_start", "message": {"id": "m", "type": "message",
            "role": "assistant", "model": "claude-sonnet-5", "content": [], "stop_reason": null,
            "usage": {"input_tokens": 0, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": block()}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "compaction"},
            "usage": {"input_tokens": 0, "output_tokens": 0, "iterations": [
                {"type": "compaction", "input_tokens": 50_000, "output_tokens": 1_000,
                 "cache_creation_input_tokens": 7, "cache_read_input_tokens": 30_000},
                {"type": "compaction", "input_tokens": 30_000, "output_tokens": 2_000,
                 "cache_creation_input_tokens": 3, "cache_read_input_tokens": 0}]}}),
        json!({"type": "message_stop"}),
    ]);
    let resp = parse_stream(stream.as_bytes()).unwrap();
    assert_eq!(resp.usage.input_tokens, 80_000);
    assert_eq!(resp.usage.output_tokens, 3_000);
    assert_eq!(resp.usage.cache_creation_input_tokens, 10);
    assert_eq!(resp.usage.cache_read_input_tokens, 30_000);
}

#[test]
fn failed_compaction_has_no_block() {
    let stream = events(&[
        json!({"type": "message_start", "message": {"id": "m", "type": "message",
            "role": "assistant", "model": "claude-sonnet-5", "content": [], "stop_reason": null,
            "usage": {"input_tokens": 0, "output_tokens": 0}}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "refusal"},
            "usage": {"input_tokens": 0, "output_tokens": 0, "iterations": [
                {"type": "compaction", "input_tokens": 9_000, "output_tokens": 5}]}}),
        json!({"type": "message_stop"}),
    ]);
    let resp = parse_stream(stream.as_bytes()).unwrap();
    assert_eq!(resp.stop_reason, StopReason::Refusal);
    assert!(resp.content.is_empty());
    assert_eq!(resp.usage.input_tokens, 9_000, "still metered");
}

// ---------------------------------------------------------------- Anthropic API

#[tokio::test]
async fn anthropic_compaction_call_carries_beta_and_reports_iteration_usage() {
    let server = MockServer::start(vec![MockResponse::sse(compaction_stream())]).await;
    let p = AnthropicProvider::new(API_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast());
    let out = p.create(&compaction_request()).await;
    let resp = out.result.unwrap();
    assert_eq!(resp.stop_reason, StopReason::Compaction);
    assert_eq!(resp.content, vec![block()]);
    assert_eq!(resp.usage.input_tokens, 80_000);
    assert_eq!(resp.usage.output_tokens, 3_000);
    let total_in: u64 = out.attempts.iter().map(|u| u.input_tokens).sum();
    let total_out: u64 = out.attempts.iter().map(|u| u.output_tokens).sum();
    assert_eq!((total_in, total_out), (80_000, 3_000), "metered attempts");
    let r = &server.requests()[0];
    assert!(
        betas(r).iter().any(|b| b == COMPACTION_BETA),
        "{:?}",
        betas(r)
    );
    assert_eq!(COMPACTION_BETA, "compact-2026-09-04");
    let body = r.json();
    assert!(body.get("compaction").is_some(), "{body}");
    assert!(
        body.get("context_management").is_none(),
        "a compaction request cannot carry context_management"
    );
}

#[tokio::test]
async fn anthropic_compaction_call_with_editing_configured_still_omits_context_management() {
    let server = MockServer::start(vec![MockResponse::sse(compaction_stream())]).await;
    let p = AnthropicProvider::new(API_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast());
    p.create(&compaction_request().context_editing(editing()))
        .await
        .result
        .unwrap();
    let body = server.requests()[0].json();
    assert!(body.get("compaction").is_some());
    assert!(body.get("context_management").is_none(), "{body}");
}

#[tokio::test]
async fn anthropic_request_with_block_sends_it_back_with_both_betas() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = AnthropicProvider::new(API_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast());
    p.create(&compacted_request(true)).await.result.unwrap();
    let r = &server.requests()[0];
    let b = betas(r);
    assert!(b.iter().any(|x| x == COMPACTION_BETA), "{b:?}");
    assert!(b.iter().any(|x| x == CONTEXT_MANAGEMENT_BETA), "{b:?}");
    let body = r.json();
    assert_eq!(
        body["messages"][0]["content"][0],
        block(),
        "block verbatim first"
    );
    assert!(body.get("context_management").is_some());
    assert!(body.get("compaction").is_none());
}

#[tokio::test]
async fn anthropic_request_with_block_without_editing_has_compaction_beta() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = AnthropicProvider::new(API_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast());
    p.create(&compacted_request(false)).await.result.unwrap();
    let b = betas(&server.requests()[0]);
    assert!(b.iter().any(|x| x == COMPACTION_BETA), "{b:?}");
}

#[tokio::test]
async fn plain_request_has_no_compaction_beta() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = AnthropicProvider::new(API_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast());
    let req = MessagesRequest::new("claude-sonnet-5").messages(plain_history());
    p.create(&req).await.result.unwrap();
    let r = &server.requests()[0];
    assert!(!betas(r).iter().any(|x| x == COMPACTION_BETA));
    assert!(r.json().get("compaction").is_none());
}

// ---------------------------------------------------------------- Bedrock

#[tokio::test]
async fn bedrock_bearer_compaction_call_carries_beta() {
    let server = MockServer::start(vec![MockResponse::sse(compaction_stream())]).await;
    let p = BedrockProvider::bearer("us-east-1", BEARER.into())
        .with_base_url(format!("{}/anthropic", server.base))
        .with_retry_policy(fast());
    let resp = p.create(&compaction_request()).await.result.unwrap();
    assert_eq!(resp.stop_reason, StopReason::Compaction);
    assert_eq!(resp.usage.input_tokens, 80_000);
    assert_eq!(resp.usage.output_tokens, 3_000);
    let r = &server.requests()[0];
    assert!(
        betas(r).iter().any(|b| b == COMPACTION_BETA),
        "{:?}",
        betas(r)
    );
    assert!(r.json().get("compaction").is_some());
}

#[tokio::test]
async fn bedrock_sigv4_signs_combined_beta_header() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = BedrockProvider::new("us-east-1", BedrockAuth::Sigv4(static_credentials()))
        .with_base_url(format!("{}/anthropic", server.base))
        .with_retry_policy(fast());
    p.create(&compacted_request(true)).await.result.unwrap();
    let r = &server.requests()[0];
    let b = betas(r);
    assert!(b.iter().any(|x| x == COMPACTION_BETA), "{b:?}");
    assert!(b.iter().any(|x| x == CONTEXT_MANAGEMENT_BETA), "{b:?}");
    let auth = r.header("authorization").expect("signed");
    let signed = auth
        .split("SignedHeaders=")
        .nth(1)
        .and_then(|s| s.split(',').next())
        .unwrap_or_default();
    assert!(
        signed.split(';').any(|h| h == "anthropic-beta"),
        "anthropic-beta signed: {signed}"
    );
    assert_eq!(r.json()["messages"][0]["content"][0], block());
}

// ---------------------------------------------------------------- OpenAI

#[test]
fn openai_body_carries_summary_text_without_signature() {
    let req = MessagesRequest::new("gpt-6.1-terra").messages(compacted_history());
    let body = openai_wire_body(&req).expect("a compacted history converts");
    let input = serde_json::to_string(&body["input"]).unwrap();
    assert!(input.contains(SUMMARY), "summary text kept: {input}");
    assert!(!input.contains(SIGNATURE), "signature dropped: {input}");
    assert!(
        !input.contains("\"compaction\""),
        "no Claude-only block: {input}"
    );
    let s = input.find("SUMMARY-TEXT").unwrap();
    assert!(
        s < input.find("KEPT-USER-MSG").unwrap(),
        "summary at the start"
    );
    assert!(input.contains("NEW-QUESTION"));
    let whole = serde_json::to_string(&body).unwrap();
    assert!(!whole.contains(SIGNATURE));
}
