//! Error classification and retries against a mock server (task 3.5; spec
//! model-provider "暫時性錯誤重試").

mod common;

use std::time::{Duration, Instant};

use agents_model::{
    AnthropicProvider, BedrockProvider, MessagesRequest, ModelProvider, ProviderError, RetryPolicy,
    Usage,
};
use common::{MockResponse, MockServer, fixture};
use serde_json::json;

fn fast_policy() -> RetryPolicy {
    RetryPolicy::deterministic(3, Duration::from_millis(1), Duration::from_millis(5))
}

fn provider(server: &MockServer) -> AnthropicProvider {
    AnthropicProvider::new("sk-ant-test-key-0123456789".into())
        .with_base_url(&server.base)
        .with_retry_policy(fast_policy())
}

fn request() -> MessagesRequest {
    MessagesRequest::new("claude-opus-5-5").messages(vec![json!({"role": "user", "content": "hi"})])
}

/// Scenario: 速率限制後成功 — first call is rate limited, the second
/// succeeds; the caller only sees the final response.
#[tokio::test]
async fn rate_limited_then_success() {
    let server = MockServer::start(vec![
        MockResponse::error(
            429,
            "rate_limit_error",
            "Number of requests has exceeded your rate limit",
        )
        .header("retry-after", "0"),
        MockResponse::sse(fixture("text.sse")),
    ])
    .await;
    let out = provider(&server).create(&request()).await;
    let resp = out.result.unwrap();
    assert_eq!(resp.text(), "Hello, 世界!");
    assert_eq!(server.requests().len(), 2);
    // The 429 produced no usage; only the successful attempt is metered.
    assert_eq!(out.attempts, vec![resp.usage]);
}

/// Scenario: 持續過載 — every attempt is overloaded; after the retries the
/// call fails with a transient error.
#[tokio::test]
async fn persistent_overload_exhausts_retries() {
    let server = MockServer::start(
        (0..10)
            .map(|_| MockResponse::error(529, "overloaded_error", "Overloaded"))
            .collect(),
    )
    .await;
    let out = provider(&server).create(&request()).await;
    let err = out.result.unwrap_err();
    assert!(err.is_transient(), "{err:?}");
    assert!(err.to_string().contains("overloaded_error"), "{err}");
    // 1 attempt + 3 retries.
    assert_eq!(server.requests().len(), 4);
    assert!(out.attempts.is_empty());
}

/// Scenario: 認證失敗不重試.
#[tokio::test]
async fn auth_failure_is_not_retried() {
    let server = MockServer::start(vec![
        MockResponse::error(401, "authentication_error", "invalid x-api-key"),
        MockResponse::sse(fixture("text.sse")),
    ])
    .await;
    let out = provider(&server).create(&request()).await;
    assert!(matches!(out.result, Err(ProviderError::Auth(_))));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn non_transient_errors_are_not_retried() {
    let cases = [
        MockResponse::error(
            400,
            "invalid_request_error",
            "messages: roles must alternate",
        ),
        MockResponse::error(
            400,
            "invalid_request_error",
            "prompt is too long: 1000001 tokens > 1000000 maximum",
        ),
        MockResponse::error(402, "billing_error", "payment required"),
        MockResponse::error(
            400,
            "invalid_request_error",
            "Your credit balance is too low to access the Anthropic API.",
        ),
        MockResponse::error(403, "permission_error", "not allowed"),
    ];
    let expected: [fn(&ProviderError) -> bool; 5] = [
        |e| matches!(e, ProviderError::InvalidRequest(_)),
        |e| matches!(e, ProviderError::ContextTooLong(_)),
        |e| matches!(e, ProviderError::QuotaExhausted(_)),
        |e| matches!(e, ProviderError::QuotaExhausted(_)),
        |e| matches!(e, ProviderError::Auth(_)),
    ];
    for (resp, check) in cases.into_iter().zip(expected) {
        let server = MockServer::start(vec![resp, MockResponse::sse(fixture("text.sse"))]).await;
        let err = provider(&server)
            .create(&request())
            .await
            .result
            .unwrap_err();
        assert!(check(&err), "unexpected classification {err:?}");
        assert_eq!(server.requests().len(), 1, "{err:?} was retried");
    }
}

#[tokio::test]
async fn server_errors_are_retried() {
    let server = MockServer::start(vec![
        MockResponse::error(500, "api_error", "Internal server error"),
        MockResponse {
            status: 503,
            headers: vec![],
            body: "upstream unavailable".into(),
        },
        MockResponse::sse(fixture("text.sse")),
    ])
    .await;
    let out = provider(&server).create(&request()).await;
    assert!(out.result.is_ok());
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn retry_after_header_is_honoured() {
    let server = MockServer::start(vec![
        MockResponse::error(429, "rate_limit_error", "slow down").header("retry-after", "1"),
        MockResponse::sse(fixture("text.sse")),
    ])
    .await;
    let start = Instant::now();
    let out = provider(&server).create(&request()).await;
    assert!(out.result.is_ok());
    assert!(
        start.elapsed() >= Duration::from_millis(950),
        "retried after {:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn mid_stream_failure_is_retried_and_every_attempt_metered() {
    let server = MockServer::start(vec![
        MockResponse::sse(fixture("error_midstream.sse")),
        MockResponse::sse(fixture("text.sse")),
    ])
    .await;
    let out = provider(&server).create(&request()).await;
    let resp = out.result.unwrap();
    assert_eq!(
        out.attempts,
        vec![
            Usage {
                input_tokens: 12,
                output_tokens: 1,
                ..Usage::default()
            },
            resp.usage,
        ]
    );
}

#[tokio::test]
async fn bedrock_throttling_is_retried() {
    let server = MockServer::start(vec![
        MockResponse {
            status: 429,
            headers: vec![("content-type".into(), "application/json".into())],
            body: r#"{"message":"Too many requests, please wait before trying again."}"#.into(),
        },
        MockResponse::sse(fixture("text.sse")),
    ])
    .await;
    let p = BedrockProvider::bearer("us-east-1", "bedrock-token-0123456789".into())
        .with_base_url(&server.base)
        .with_retry_policy(fast_policy());
    assert!(p.create(&request()).await.result.is_ok());
    assert_eq!(server.requests().len(), 2);
}
