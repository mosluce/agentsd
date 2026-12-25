//! SSE assembly through the real HTTP path (task 3.3). Fixtures are
//! hand-written in the documented Messages streaming format.

mod common;

use agents_model::{
    AnthropicProvider, MessagesRequest, ModelProvider, ProviderError, RetryPolicy, StopReason,
    Usage,
};
use common::{MockResponse, MockServer, fixture};
use serde_json::json;

fn provider(server: &MockServer) -> AnthropicProvider {
    AnthropicProvider::new("sk-ant-test-key-0123456789".into())
        .with_base_url(&server.base)
        .with_retry_policy(RetryPolicy::none())
}

fn request() -> MessagesRequest {
    MessagesRequest::new("claude-opus-5-5").messages(vec![json!({"role": "user", "content": "hi"})])
}

#[tokio::test]
async fn text_response() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let out = provider(&server).create(&request()).await;
    let resp = out.result.unwrap();
    assert_eq!(resp.id, "msg_01TEXT");
    assert_eq!(resp.model, "claude-opus-5-5");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);
    assert_eq!(
        resp.content,
        vec![json!({"type": "text", "text": "Hello, 世界!"})]
    );
    assert_eq!(resp.text(), "Hello, 世界!");
    let usage = Usage {
        input_tokens: 25,
        output_tokens: 15,
        cache_creation_input_tokens: 100,
        cache_read_input_tokens: 2000,
    };
    assert_eq!(resp.usage, usage);
    assert_eq!(out.attempts, vec![usage]);
}

#[tokio::test]
async fn tool_use_with_split_input_json() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("tool_use.sse"))]).await;
    let resp = provider(&server).create(&request()).await.result.unwrap();
    assert_eq!(resp.stop_reason, StopReason::ToolUse);
    assert_eq!(
        resp.content,
        vec![
            json!({"type": "text", "text": "Let me list the files."}),
            json!({
                "type": "tool_use",
                "id": "toolu_01ABC",
                "name": "bash",
                "input": {"command": "ls -la /workspace"}
            }),
        ]
    );
    let tools: Vec<_> = resp.tool_uses().collect();
    assert_eq!(tools.len(), 1);
    assert_eq!(resp.usage.input_tokens, 472);
    assert_eq!(resp.usage.output_tokens, 89);
}

#[tokio::test]
async fn thinking_blocks_round_trip_unchanged() {
    let server = MockServer::start(vec![
        MockResponse::sse(fixture("thinking.sse")),
        MockResponse::sse(fixture("text.sse")),
    ])
    .await;
    let p = provider(&server);
    let first = p.create(&request()).await.result.unwrap();
    let thinking = json!({
        "type": "thinking",
        "thinking": "Let me think about 2+2.",
        "signature": "EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds+/9b1ZuFbUvq9mXhMw=="
    });
    let redacted = json!({
        "type": "redacted_thinking",
        "data": "EmwKAhgBEgy3va3pzix/LafPsn4aDFIT2Xlxh0L5L8rLVyIwxtE3rAFBa8cr3qpPkNRj2YfWXGmKDxH4mPnZ5sQ7vB5URj2pabfaHMbV0ws="
    });
    assert_eq!(
        first.content,
        vec![
            thinking.clone(),
            redacted.clone(),
            json!({"type": "text", "text": "4"})
        ]
    );

    // Send the assistant turn back as-is; the blocks must reach the wire
    // unchanged.
    let follow_up = MessagesRequest::new("claude-opus-5-5").messages(vec![
        json!({"role": "user", "content": "hi"}),
        json!({"role": "assistant", "content": first.content}),
        json!({"role": "user", "content": "and 3+3?"}),
    ]);
    p.create(&follow_up).await.result.unwrap();
    let sent = server.requests()[1].json();
    let assistant = &sent["messages"][1]["content"];
    assert_eq!(assistant[0], thinking);
    assert_eq!(assistant[1], redacted);
    // Byte-level: the signature string appears verbatim in the raw body.
    let raw = String::from_utf8(server.requests()[1].raw_body.clone()).unwrap();
    assert!(raw.contains(
        "\"signature\":\"EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds+/9b1ZuFbUvq9mXhMw==\""
    ));
}

#[tokio::test]
async fn error_event_mid_stream_is_transient_and_metered() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("error_midstream.sse"))]).await;
    let out = provider(&server).create(&request()).await;
    match out.result {
        Err(ProviderError::Transient { message, .. }) => {
            assert!(message.contains("overloaded_error"), "{message}");
        }
        other => panic!("expected transient error, got {other:?}"),
    }
    // The attempt reported usage in message_start before failing.
    assert_eq!(
        out.attempts,
        vec![Usage {
            input_tokens: 12,
            output_tokens: 1,
            ..Usage::default()
        }]
    );
}

#[tokio::test]
async fn stream_cut_before_message_stop_is_transient() {
    let full = fixture("text.sse");
    let cut = &full[..full.find("event: message_delta").unwrap()];
    let server = MockServer::start(vec![MockResponse::sse(cut)]).await;
    let out = provider(&server).create(&request()).await;
    assert!(out.result.unwrap_err().is_transient());
    assert_eq!(out.attempts.len(), 1);
}
