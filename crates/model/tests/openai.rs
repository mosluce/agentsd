//! OpenAI provider against a local fake Responses server
//! (tenant-byok-providers tasks 2.1–2.3; spec model-provider "OpenAI
//! provider", "更換模型家族後延續對話", "模型憑證不離開平台", "暫時性錯誤
//! 重試"; usage-metering "OpenAI 的 cache 用量"). Fixtures are hand-built
//! from the documented event stream (developers.openai.com, Responses
//! streaming events, read 2026-11-04).

mod common;

use std::time::{Duration, Instant};

use agents_model::{
    MessagesRequest, ModelProvider, OpenAiProvider, ProviderError, ProviderKind, RetryPolicy,
    StopReason, Usage,
};
use common::{MockResponse, MockServer, fixture};
use serde_json::{Value, json};

const KEY: &str = "sk-test-FAKE-0123456789abcdef";

fn fast_policy() -> RetryPolicy {
    RetryPolicy::deterministic(3, Duration::from_millis(1), Duration::from_millis(5))
}

fn provider(server: &MockServer) -> OpenAiProvider {
    OpenAiProvider::new(KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast_policy())
}

fn request() -> MessagesRequest {
    MessagesRequest::new("gpt-6.1-sol")
        .system(vec![json!({"type": "text", "text": "You are an agent."})])
        .messages(vec![json!({"role": "user", "content": "hi"})])
        .tools(vec![
            json!({"type": "bash_20250124", "name": "bash"}),
            json!({"type": "text_editor_20250728", "name": "str_replace_based_edit_tool"}),
            json!({"name": "create_schedule", "description": "Create a schedule", "input_schema": {
                "type": "object",
                "properties": {"cron": {"type": "string"}, "prompt": {"type": "string"}},
                "required": ["cron", "prompt"]
            }}),
        ])
        .effort("high")
}

fn openai_error(status: u16, code: &str, ty: &str, message: &str) -> MockResponse {
    MockResponse {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: json!({"error": {"message": message, "type": ty, "param": null, "code": code}})
            .to_string(),
    }
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

#[tokio::test]
async fn sends_responses_request_and_assembles_text() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("openai_text.sse"))]).await;
    let p = provider(&server);
    assert_eq!(p.kind(), ProviderKind::OpenAi);
    let out = p.create(&request()).await;
    let resp = out.result.unwrap();
    assert_eq!(resp.text(), "Hello, 世界!");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);
    assert_eq!(resp.id, "resp_fixture_1");
    assert_eq!(resp.content[0]["type"], "openai_reasoning");
    assert_eq!(
        resp.content[0]["item"]["encrypted_content"],
        "gAAAAB-fixture-opaque-reasoning"
    );
    // usage-metering "OpenAI 的 cache 用量".
    let usage = Usage {
        input_tokens: 200,
        output_tokens: 42,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 800,
    };
    assert_eq!(resp.usage, usage);
    assert_eq!(out.attempts, vec![usage]);

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/v1/responses");
    assert_eq!(r.header("authorization"), Some(&*format!("Bearer {KEY}")));
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert!(r.header("x-api-key").is_none());
    let body = r.json();
    assert_eq!(body["model"], "gpt-6.1-sol");
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["reasoning"], json!({"effort": "high"}));
    assert_eq!(body["instructions"], "You are an agent.");
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["parallel_tool_calls"], true);
    assert!(body.get("previous_response_id").is_none());
    let names: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            assert_eq!(t["type"], "function");
            assert_eq!(t["strict"], false);
            t["name"].as_str().unwrap()
        })
        .collect();
    assert_eq!(
        names,
        ["bash", "str_replace_based_edit_tool", "create_schedule"]
    );
    // The key travels only in the Authorization header.
    assert!(!String::from_utf8_lossy(&r.raw_body).contains(KEY));
}

/// Scenario: OpenAI 模型同一輪多個工具呼叫 — two calls in one response, and
/// both results go back in the next (stateless) request together with the
/// reasoning item.
#[tokio::test]
async fn parallel_tool_calls_round_trip() {
    let server = MockServer::start(vec![
        MockResponse::sse(fixture("openai_tool_calls.sse")),
        MockResponse::sse(fixture("openai_text.sse")),
    ])
    .await;
    let p = provider(&server);
    let first = p.create(&request()).await.result.unwrap();
    assert_eq!(first.stop_reason, StopReason::ToolUse);
    let uses: Vec<&Value> = first.tool_uses().collect();
    assert_eq!(uses.len(), 2);
    assert_eq!(uses[0]["id"], "call_A");
    assert_eq!(uses[0]["name"], "bash");
    assert_eq!(uses[0]["input"], json!({"command": "ls /workspace"}));
    assert_eq!(uses[1]["name"], "str_replace_based_edit_tool");
    assert_eq!(
        uses[1]["input"],
        json!({"command": "view", "path": "/workspace/notes.txt"})
    );

    let mut messages = request().messages;
    messages.push(json!({"role": "assistant", "content": first.content}));
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "call_A", "content": "notes.txt", "is_error": false},
        {"type": "tool_result", "tool_use_id": "call_B", "content": "no such file", "is_error": true}
    ]}));
    let second = p
        .create(&request().messages(messages))
        .await
        .result
        .unwrap();
    assert_eq!(second.text(), "Hello, 世界!");

    let body = server.requests()[1].json();
    let input = body["input"].as_array().unwrap();
    let types: Vec<&str> = input.iter().map(|i| i["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        [
            "message",
            "reasoning",
            "function_call",
            "function_call",
            "function_call_output",
            "function_call_output"
        ]
    );
    assert_eq!(
        input[1]["encrypted_content"],
        "gAAAAB-fixture-opaque-reasoning"
    );
    assert_eq!(input[2]["call_id"], "call_A");
    assert_eq!(
        serde_json::from_str::<Value>(input[2]["arguments"].as_str().unwrap()).unwrap(),
        json!({"command": "ls /workspace"})
    );
    assert_eq!(
        input[4],
        json!({"type": "function_call_output", "call_id": "call_A", "output": "notes.txt"})
    );
    assert_eq!(input[5]["output"], "Error: no such file");
    assert!(body.get("previous_response_id").is_none());
}

/// Scenario: 從 Claude 換到 OpenAI — a Claude conversation (thinking blocks,
/// tool use) continues on OpenAI; text and tool results are kept, the
/// thinking blocks are dropped and the call succeeds.
#[tokio::test]
async fn claude_history_continues_on_openai() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("openai_text.sse"))]).await;
    let history = vec![
        json!({"role": "user", "content": [{"type": "text", "text": "what is in the workspace?"}]}),
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "", "signature": "EuYBCkQYAiJA-claude-signature"},
            {"type": "text", "text": "Let me check."},
            {"type": "tool_use", "id": "toolu_01", "name": "bash", "input": {"command": "ls"}}
        ]}),
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_01", "content": [{"type": "text", "text": "report.md"}], "is_error": false}
        ]}),
        json!({"role": "assistant", "content": [{"type": "text", "text": "There is report.md."}]}),
        json!({"role": "user", "content": "summarise it"}),
    ];
    let req = MessagesRequest::new("gpt-6.1-terra").messages(history);
    assert!(provider(&server).create(&req).await.result.is_ok());
    let body = server.requests()[0].json();
    let text = body.to_string();
    assert!(
        !text.contains("thinking") && !text.contains("claude-signature"),
        "{text}"
    );
    assert_eq!(
        body["input"],
        json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "what is in the workspace?"}]},
            {"type": "message", "role": "assistant", "content": "Let me check."},
            {"type": "function_call", "call_id": "toolu_01", "name": "bash", "arguments": "{\"command\":\"ls\"}"},
            {"type": "function_call_output", "call_id": "toolu_01", "output": "report.md"},
            {"type": "message", "role": "assistant", "content": "There is report.md."},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "summarise it"}]}
        ])
    );
}

/// Scenario: OpenAI 速率限制 — the suggested wait is honoured and the
/// caller only sees the final response.
#[tokio::test]
async fn rate_limit_honours_retry_after_ms() {
    let server = MockServer::start(vec![
        openai_error(
            429,
            "rate_limit_exceeded",
            "requests",
            "Rate limit reached for requests",
        )
        .header("retry-after-ms", "150"),
        MockResponse::sse(fixture("openai_text.sse")),
    ])
    .await;
    let started = Instant::now();
    let out = provider(&server).create(&request()).await;
    assert!(started.elapsed() >= Duration::from_millis(150));
    assert_eq!(out.result.unwrap().text(), "Hello, 世界!");
    assert_eq!(server.requests().len(), 2);
    assert_eq!(out.attempts.len(), 1);
}

#[tokio::test]
async fn rate_limit_honours_retry_after_seconds() {
    let server = MockServer::start(vec![
        openai_error(429, "rate_limit_exceeded", "tokens", "Rate limit reached")
            .header("retry-after", "1"),
        MockResponse::sse(fixture("openai_text.sse")),
    ])
    .await;
    let started = Instant::now();
    assert!(provider(&server).create(&request()).await.result.is_ok());
    assert!(started.elapsed() >= Duration::from_secs(1));
}

#[tokio::test]
async fn server_errors_are_retried_then_exhausted() {
    let server = MockServer::start(vec![
        openai_error(
            500,
            "server_error",
            "server_error",
            "The server had an error",
        ),
        openai_error(
            503,
            "server_is_overloaded",
            "service_unavailable_error",
            "Model temporarily overloaded",
        ),
        MockResponse::sse(fixture("openai_text.sse")),
    ])
    .await;
    assert!(provider(&server).create(&request()).await.result.is_ok());
    assert_eq!(server.requests().len(), 3);

    let server = MockServer::start(
        (0..10)
            .map(|_| openai_error(502, "bad_gateway", "server_error", "Bad gateway"))
            .collect(),
    )
    .await;
    let out = provider(&server).create(&request()).await;
    assert!(out.result.unwrap_err().is_transient());
    assert_eq!(server.requests().len(), 4);
}

#[tokio::test]
async fn insufficient_quota_is_not_retried() {
    let server = MockServer::start(vec![
        openai_error(
            429,
            "insufficient_quota",
            "insufficient_quota",
            "You exceeded your current quota, please check your plan and billing details.",
        )
        .header("retry-after", "0"),
        MockResponse::sse(fixture("openai_text.sse")),
    ])
    .await;
    let out = provider(&server).create(&request()).await;
    assert!(
        matches!(out.result, Err(ProviderError::QuotaExhausted(ref m)) if m.contains("insufficient_quota")),
        "{:?}",
        out.result
    );
    assert_eq!(server.requests().len(), 1);
}

/// Spec "模型憑證不離開平台": an error echoing the key is scrubbed.
#[tokio::test]
async fn auth_failure_is_not_retried_and_scrubbed() {
    let server = MockServer::start(vec![
        openai_error(
            401,
            "invalid_api_key",
            "invalid_request_error",
            &format!("Incorrect API key provided: {KEY}."),
        ),
        MockResponse::sse(fixture("openai_text.sse")),
    ])
    .await;
    let out = provider(&server).create(&request()).await;
    let err = out.result.unwrap_err();
    assert!(matches!(err, ProviderError::Auth(_)), "{err:?}");
    let shown = format!("{err} {err:?} {:?}", provider(&server));
    assert!(!shown.contains(KEY), "{shown}");
    assert!(shown.contains("[REDACTED]"), "{shown}");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn midstream_failure_is_retried_and_metered() {
    let failed = sse(&[
        json!({"type": "response.created", "response": {"id": "resp_x", "model": "gpt-6.1-sol", "output": []}}),
        json!({"type": "response.failed", "response": {
            "id": "resp_x", "status": "failed",
            "error": {"code": "server_error", "message": "The model failed to generate a response."},
            "usage": {"input_tokens": 10, "output_tokens": 2, "input_tokens_details": {"cached_tokens": 0}}
        }}),
    ]);
    let cut = sse(&[
        json!({"type": "response.created", "response": {"id": "resp_y", "model": "gpt-6.1-sol", "output": []}}),
    ]);
    let server = MockServer::start(vec![
        MockResponse::sse(failed),
        MockResponse::sse(cut),
        MockResponse::sse(fixture("openai_text.sse")),
    ])
    .await;
    let out = provider(&server).create(&request()).await;
    let resp = out.result.unwrap();
    assert_eq!(server.requests().len(), 3);
    // The failed attempt reported usage and is metered too.
    assert_eq!(out.attempts.len(), 2);
    assert_eq!(out.attempts[0].input_tokens, 10);
    assert_eq!(out.attempts[1], resp.usage);
}

#[tokio::test]
async fn midstream_quota_error_is_not_retried() {
    let body = sse(&[
        json!({"type": "error", "code": "insufficient_quota", "message": "quota", "param": null}),
    ]);
    let server = MockServer::start(vec![
        MockResponse::sse(body),
        MockResponse::sse(fixture("openai_text.sse")),
    ])
    .await;
    let out = provider(&server).create(&request()).await;
    assert!(matches!(out.result, Err(ProviderError::QuotaExhausted(_))));
    assert_eq!(server.requests().len(), 1);
}

/// Scenario: OpenAI 拒答.
#[tokio::test]
async fn refusal_stops_without_tool_calls() {
    let body = sse(&[
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}}),
        json!({"type": "response.refusal.delta", "output_index": 0, "content_index": 0, "delta": "I can't help with that."}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "fc_1", "type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"ls\"}"}}),
        json!({"type": "response.completed", "response": {"id": "resp_r", "model": "gpt-6.1-sol", "status": "completed", "output": [], "usage": {"input_tokens": 5, "output_tokens": 5}}}),
    ]);
    let server = MockServer::start(vec![MockResponse::sse(body)]).await;
    let resp = provider(&server).create(&request()).await.result.unwrap();
    assert_eq!(resp.stop_reason, StopReason::Refusal);
    assert_eq!(resp.tool_uses().count(), 0);
}

/// Scenario: OpenAI 回應被截斷.
#[tokio::test]
async fn truncated_response_is_max_tokens() {
    let body = sse(&[
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "fc_1", "type": "function_call", "call_id": "c1", "name": "bash", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"command\": \"cat /work"}),
        json!({"type": "response.incomplete", "response": {"id": "resp_t", "model": "gpt-6.1-sol", "status": "incomplete", "output": [], "incomplete_details": {"reason": "max_output_tokens"}, "usage": {"input_tokens": 5, "output_tokens": 100}}}),
    ]);
    let server = MockServer::start(vec![MockResponse::sse(body)]).await;
    let resp = provider(&server).create(&request()).await.result.unwrap();
    assert_eq!(resp.stop_reason, StopReason::MaxTokens);
    let tool = resp.tool_uses().next().unwrap();
    assert!(tool["input"].is_string(), "{tool}");
}

#[tokio::test]
async fn unknown_builtin_tool_fails_before_http() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("openai_text.sse"))]).await;
    let req = request().tools(vec![
        json!({"type": "computer_20250124", "name": "computer"}),
    ]);
    let out = provider(&server).create(&req).await;
    assert!(matches!(out.result, Err(ProviderError::InvalidRequest(_))));
    assert!(server.requests().is_empty());

    let out = provider(&server)
        .create(&MessagesRequest::new("claude-opus-5-5"))
        .await;
    assert!(matches!(out.result, Err(ProviderError::InvalidRequest(_))));
    assert!(server.requests().is_empty());
}
