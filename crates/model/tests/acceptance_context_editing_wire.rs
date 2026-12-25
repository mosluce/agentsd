//! Blind acceptance tests (context-editing, spec agent-runtime
//! 「長對話的上下文清理」 / 「上下文清理的記錄」), wire level: requests to
//! Claude-family providers (Anthropic API, Bedrock bearer and SigV4) carry
//! `context_management` plus the beta header; requests without context
//! editing and OpenAI requests carry neither; `applied_edits` reported in the
//! stream are parsed, and a stream without them yields none.

mod common;

use agents_model::{
    AnthropicProvider, BedrockAuth, BedrockProvider, CONTEXT_MANAGEMENT_BETA, ContextEditing,
    MessagesRequest, ModelProvider, OpenAiProvider, ProviderKind, RetryPolicy, wire_body,
};
use aws_credential_types::Credentials;
use aws_credential_types::provider::SharedCredentialsProvider;
use common::{Captured, MockResponse, MockServer, fixture};
use serde_json::{Value, json};
use std::time::Duration;

const API_KEY: &str = "sk-ant-test-FAKE-0123456789abcdef";
const BEARER: &str = "bedrock-test-FAKE-0123456789abcdef";
const OPENAI_KEY: &str = "sk-test-FAKE-openai-0123456789abcdef";

fn editing() -> ContextEditing {
    ContextEditing {
        trigger_input_tokens: 60_000,
        keep_tool_uses: 5,
        clear_at_least_input_tokens: 20_000,
        clear_tool_inputs: true,
        keep_thinking_turns: Some(2),
    }
}

fn history() -> Vec<Value> {
    vec![
        json!({"role": "user", "content": [{"type": "text", "text": "read the file"}]}),
        json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "bash", "input": {"command": "cat a.txt"}}
        ]}),
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "OLD-TOOL-RESULT"}
        ]}),
        json!({"role": "assistant", "content": [{"type": "text", "text": "done"}]}),
        json!({"role": "user", "content": [{"type": "text", "text": "again"}]}),
    ]
}

fn request(model: &str, with_editing: bool) -> MessagesRequest {
    let r = MessagesRequest::new(model)
        .system(vec![
            json!({"type": "text", "text": "You are a test agent."}),
        ])
        .messages(history())
        .tools(vec![json!({"type": "bash_20250124", "name": "bash"})]);
    if with_editing {
        r.context_editing(editing())
    } else {
        r
    }
}

fn fast() -> RetryPolicy {
    RetryPolicy::deterministic(1, Duration::from_millis(1), Duration::from_millis(2))
}

/// The `anthropic-beta` header values of a request, split on commas.
fn betas(r: &Captured) -> Vec<String> {
    r.header("anthropic-beta")
        .map(|v| v.split(',').map(|s| s.trim().to_owned()).collect())
        .unwrap_or_default()
}

/// Checks the `context_management` field carries both edits with the
/// configured parameters (thinking clearing listed first).
fn assert_context_management(body: &Value) {
    let cm = body
        .get("context_management")
        .unwrap_or_else(|| panic!("context_management missing: {body}"));
    let edits = cm["edits"].as_array().expect("edits array");
    assert_eq!(edits.len(), 2, "{cm}");
    assert_eq!(edits[0]["type"], "clear_thinking_20251015", "{cm}");
    assert_eq!(edits[0]["keep"]["value"], 2, "{cm}");
    assert_eq!(edits[1]["type"], "clear_tool_uses_20250919", "{cm}");
    assert_eq!(edits[1]["trigger"]["type"], "input_tokens", "{cm}");
    assert_eq!(edits[1]["trigger"]["value"], 60_000, "{cm}");
    assert_eq!(edits[1]["keep"]["type"], "tool_uses", "{cm}");
    assert_eq!(edits[1]["keep"]["value"], 5, "{cm}");
    assert_eq!(edits[1]["clear_at_least"]["value"], 20_000, "{cm}");
    assert_eq!(edits[1]["clear_tool_inputs"], true, "{cm}");
}

/// The history the platform sends is complete: the old tool result is still
/// in the request (clearing is the provider's job, not the platform's).
fn assert_full_history(body: &Value) {
    assert_eq!(
        body["messages"],
        Value::Array(history()),
        "history sent unchanged"
    );
}

fn stream_with_edits() -> String {
    let events = [
        json!({"type": "message_start", "message": {"id": "msg_ce", "type": "message",
            "role": "assistant", "model": "claude-opus-5-5", "content": [], "stop_reason": null,
            "usage": {"input_tokens": 9000, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "ok"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null},
        "usage": {"output_tokens": 5},
        "context_management": {"applied_edits": [
            {"type": "clear_thinking_20251015", "cleared_thinking_turns": 3,
             "cleared_input_tokens": 1200},
            {"type": "clear_tool_uses_20250919", "cleared_tool_uses": 8,
             "cleared_input_tokens": 50000}
        ]}}),
        json!({"type": "message_stop"}),
    ];
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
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

// ---- Anthropic API ----

#[tokio::test]
async fn anthropic_request_carries_context_management_and_beta() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = AnthropicProvider::new(API_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast());
    p.create(&request("claude-opus-5-5", true))
        .await
        .result
        .unwrap();
    let r = &server.requests()[0];
    let body = r.json();
    assert_context_management(&body);
    assert_full_history(&body);
    assert!(
        betas(r).iter().any(|b| b == CONTEXT_MANAGEMENT_BETA),
        "beta header: {:?}",
        r.header("anthropic-beta")
    );
    assert_eq!(CONTEXT_MANAGEMENT_BETA, "context-management-2025-06-27");
}

#[tokio::test]
async fn anthropic_request_without_editing_has_neither_field_nor_beta() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = AnthropicProvider::new(API_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast());
    p.create(&request("claude-opus-5-5", false))
        .await
        .result
        .unwrap();
    let r = &server.requests()[0];
    let body = r.json();
    assert!(body.get("context_management").is_none(), "{body}");
    assert!(
        !betas(r).iter().any(|b| b == CONTEXT_MANAGEMENT_BETA),
        "no beta header without context editing: {:?}",
        r.header("anthropic-beta")
    );
    assert_full_history(&body);
}

// ---- Bedrock ----

#[tokio::test]
async fn bedrock_bearer_request_carries_context_management_and_beta() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = BedrockProvider::bearer("us-east-1", BEARER.into())
        .with_base_url(format!("{}/anthropic", server.base))
        .with_retry_policy(fast());
    p.create(&request("claude-opus-5-5", true))
        .await
        .result
        .unwrap();
    let r = &server.requests()[0];
    let body = r.json();
    assert_context_management(&body);
    assert_full_history(&body);
    assert!(
        betas(r).iter().any(|b| b == CONTEXT_MANAGEMENT_BETA),
        "beta header: {:?}",
        r.header("anthropic-beta")
    );
}

#[tokio::test]
async fn bedrock_request_without_editing_has_neither_field_nor_beta() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = BedrockProvider::bearer("us-east-1", BEARER.into())
        .with_base_url(format!("{}/anthropic", server.base))
        .with_retry_policy(fast());
    p.create(&request("claude-opus-5-5", false))
        .await
        .result
        .unwrap();
    let r = &server.requests()[0];
    assert!(r.json().get("context_management").is_none());
    assert!(!betas(r).iter().any(|b| b == CONTEXT_MANAGEMENT_BETA));
}

#[tokio::test]
async fn bedrock_sigv4_signs_the_beta_header() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = BedrockProvider::new("us-east-1", BedrockAuth::Sigv4(static_credentials()))
        .with_base_url(format!("{}/anthropic", server.base))
        .with_retry_policy(fast());
    p.create(&request("claude-opus-5-5", true))
        .await
        .result
        .unwrap();
    let r = &server.requests()[0];
    assert_context_management(&r.json());
    assert!(betas(r).iter().any(|b| b == CONTEXT_MANAGEMENT_BETA));
    let auth = r.header("authorization").expect("signed");
    let signed = auth
        .split("SignedHeaders=")
        .nth(1)
        .and_then(|s| s.split(',').next())
        .unwrap_or_default();
    assert!(
        signed.split(';').any(|h| h == "anthropic-beta"),
        "anthropic-beta must be part of the SigV4 signature: {signed}"
    );
}

// ---- wire_body per kind ----

#[test]
fn wire_body_includes_context_management_only_for_claude_kinds() {
    let req = request("claude-opus-5-5", true);
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let body = wire_body(kind, &req).unwrap();
        assert_context_management(&body);
    }
    let plain = request("claude-opus-5-5", false);
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let body = wire_body(kind, &plain).unwrap();
        assert!(body.get("context_management").is_none(), "{kind:?}");
    }
}

#[test]
fn context_editing_to_json_matches_parameters() {
    let ce = ContextEditing {
        trigger_input_tokens: 1234,
        keep_tool_uses: 7,
        clear_at_least_input_tokens: 99,
        clear_tool_inputs: false,
        keep_thinking_turns: Some(4),
    };
    let v = ce.to_json();
    let edits = v["edits"].as_array().unwrap();
    assert_eq!(edits[0]["keep"]["value"], 4);
    assert_eq!(edits[1]["trigger"]["value"], 1234);
    assert_eq!(edits[1]["keep"]["value"], 7);
    assert_eq!(edits[1]["clear_at_least"]["value"], 99);
    assert_eq!(edits[1]["clear_tool_inputs"], false);

    // Unset keep_thinking_turns keeps every thinking block (`keep: "all"`,
    // idle-warm-compaction D7), still listed first.
    let all = ContextEditing {
        keep_thinking_turns: None,
        ..ce
    };
    let v = all.to_json();
    let edits = v["edits"].as_array().unwrap();
    assert_eq!(edits.len(), 2);
    assert_eq!(
        edits[0],
        json!({"type": "clear_thinking_20251015", "keep": "all"})
    );
    assert_eq!(edits[1]["type"], "clear_tool_uses_20250919");
}

// ---- OpenAI ----

#[tokio::test]
async fn openai_request_never_carries_context_management() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("openai_text.sse"))]).await;
    let p = OpenAiProvider::new(OPENAI_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast());
    // Even when a request somehow carries context editing, OpenAI ignores it.
    let req = MessagesRequest::new("gpt-6.1-sol")
        .system(vec![
            json!({"type": "text", "text": "You are a test agent."}),
        ])
        .messages(vec![
            json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
        ])
        .context_editing(editing());
    p.create(&req).await.result.unwrap();
    let r = &server.requests()[0];
    let raw = String::from_utf8_lossy(&r.raw_body);
    assert!(!raw.contains("context_management"), "{raw}");
    assert!(!raw.contains("clear_tool_uses"), "{raw}");
    assert!(r.header("anthropic-beta").is_none());
}

// ---- applied edits in the stream ----

#[tokio::test]
async fn applied_edits_are_parsed_from_the_stream() {
    let server = MockServer::start(vec![MockResponse::sse(stream_with_edits())]).await;
    let p = AnthropicProvider::new(API_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast());
    let resp = p
        .create(&request("claude-opus-5-5", true))
        .await
        .result
        .unwrap();
    assert_eq!(resp.text(), "ok");
    let edits = &resp.applied_edits;
    assert_eq!(edits.len(), 2, "{edits:?}");
    let tool = edits
        .iter()
        .find(|e| e.kind == "clear_tool_uses_20250919")
        .expect("tool clearing");
    assert_eq!(tool.cleared_count, 8);
    assert_eq!(tool.cleared_input_tokens, 50_000);
    let thinking = edits
        .iter()
        .find(|e| e.kind == "clear_thinking_20251015")
        .expect("thinking clearing");
    assert_eq!(thinking.cleared_count, 3);
    assert_eq!(thinking.cleared_input_tokens, 1200);
}

#[tokio::test]
async fn bedrock_applied_edits_are_parsed_from_the_stream() {
    let server = MockServer::start(vec![MockResponse::sse(stream_with_edits())]).await;
    let p = BedrockProvider::bearer("us-east-1", BEARER.into())
        .with_base_url(format!("{}/anthropic", server.base))
        .with_retry_policy(fast());
    let resp = p
        .create(&request("claude-opus-5-5", true))
        .await
        .result
        .unwrap();
    assert_eq!(resp.applied_edits.len(), 2);
}

#[tokio::test]
async fn stream_without_edits_reports_none() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = AnthropicProvider::new(API_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast());
    let resp = p
        .create(&request("claude-opus-5-5", true))
        .await
        .result
        .unwrap();
    assert!(resp.applied_edits.is_empty(), "{:?}", resp.applied_edits);
}
