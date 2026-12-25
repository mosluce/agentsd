//! Acceptance: error classification, retries and per-attempt metering
//! (task 3.5; spec model-provider "暫時性錯誤重試").

mod acceptance_util;
mod common;

use std::time::{Duration, Instant};

use acceptance_util::{fast_policy, midstream_error, ok_text, request};
use agents_model::{
    AnthropicProvider, BedrockProvider, ModelProvider, ProviderError, RetryPolicy, Usage,
};
use common::{MockResponse, MockServer};

const KEY: &str = "sk-ant-api03-ACCEPTANCE-retry-0123456789";

fn anthropic(server: &MockServer, policy: RetryPolicy) -> AnthropicProvider {
    AnthropicProvider::new(KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(policy)
}

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        ..Usage::default()
    }
}

#[test]
fn retry_policy_defaults() {
    let p = RetryPolicy::default();
    assert_eq!(p.max_retries, 3);
    assert!(p.base_delay > Duration::ZERO);
    assert!(p.max_delay >= p.base_delay);
}

#[test]
fn deterministic_backoff_is_exponential_and_capped() {
    let p = RetryPolicy::deterministic(10, Duration::from_millis(10), Duration::from_millis(70));
    let d: Vec<_> = (0..5).map(|i| p.delay(i, None)).collect();
    assert_eq!(d, [10, 20, 40, 70, 70].map(Duration::from_millis).to_vec());
    // Identical calls give identical delays (no jitter).
    assert_eq!(p.delay(2, None), p.delay(2, None));
    // A huge retry index must not overflow or panic.
    assert_eq!(p.delay(u32::MAX, None), Duration::from_millis(70));
}

/// Scenario: 速率限制後成功.
#[tokio::test]
async fn rate_limit_then_success_returns_only_final_response() {
    let server = MockServer::start(vec![
        MockResponse::error(429, "rate_limit_error", "rate limited"),
        MockResponse::sse(ok_text("final answer", 5, 6)),
    ])
    .await;
    let out = anthropic(&server, fast_policy(3)).create(&request()).await;
    let r = out.result.unwrap();
    assert_eq!(r.text(), "final answer");
    assert_eq!(server.requests().len(), 2);
    assert_eq!(out.attempts, vec![usage(5, 6)]);
}

/// Scenario: 持續過載 — via mid-stream overloaded errors; every attempt
/// reported usage, so every attempt must be metered.
#[tokio::test]
async fn persistent_midstream_overload_meters_every_attempt() {
    let server = MockServer::start(
        (0..10)
            .map(|i| MockResponse::sse(midstream_error("overloaded_error", "Overloaded", 100 + i)))
            .collect(),
    )
    .await;
    let out = anthropic(&server, fast_policy(3)).create(&request()).await;
    let err = out.result.unwrap_err();
    assert!(err.is_transient(), "{err:?}");
    assert_eq!(server.requests().len(), 4);
    let inputs: Vec<u64> = out.attempts.iter().map(|u| u.input_tokens).collect();
    assert_eq!(inputs, vec![100, 101, 102, 103]);
}

#[tokio::test]
async fn api_error_event_mid_stream_is_retried() {
    let server = MockServer::start(vec![
        MockResponse::sse(midstream_error("api_error", "Internal error", 7)),
        MockResponse::sse(ok_text("ok", 8, 9)),
    ])
    .await;
    let out = anthropic(&server, fast_policy(3)).create(&request()).await;
    assert_eq!(out.result.unwrap().text(), "ok");
    assert_eq!(out.attempts, vec![usage(7, 1), usage(8, 9)]);
}

/// Connection cut mid-stream (body ends before message_stop).
#[tokio::test]
async fn truncated_stream_is_retried_and_metered() {
    let full = ok_text("never finished", 21, 22);
    let cut = full
        .split("event: content_block_delta")
        .next()
        .unwrap()
        .to_string();
    let server = MockServer::start(vec![
        MockResponse::sse(cut),
        MockResponse::sse(ok_text("ok", 3, 4)),
    ])
    .await;
    let out = anthropic(&server, fast_policy(3)).create(&request()).await;
    assert_eq!(out.result.unwrap().text(), "ok");
    assert_eq!(server.requests().len(), 2);
    assert_eq!(out.attempts, vec![usage(21, 1), usage(3, 4)]);
}

#[tokio::test]
async fn max_retries_zero_makes_exactly_one_call() {
    let server = MockServer::start(vec![
        MockResponse::error(529, "overloaded_error", "Overloaded"),
        MockResponse::sse(ok_text("ok", 1, 1)),
    ])
    .await;
    let out = anthropic(&server, fast_policy(0)).create(&request()).await;
    assert!(out.result.unwrap_err().is_transient());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn custom_max_retries_is_respected() {
    let server = MockServer::start(
        (0..10)
            .map(|_| MockResponse::error(503, "api_error", "unavailable"))
            .collect(),
    )
    .await;
    let out = anthropic(&server, fast_policy(1)).create(&request()).await;
    assert!(out.result.unwrap_err().is_transient());
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn retry_after_above_max_delay_is_still_honoured() {
    let server = MockServer::start(vec![
        MockResponse::error(429, "rate_limit_error", "wait").header("retry-after", "1"),
        MockResponse::sse(ok_text("ok", 1, 1)),
    ])
    .await;
    let start = Instant::now();
    let out = anthropic(&server, fast_policy(3)).create(&request()).await;
    assert!(out.result.is_ok());
    assert!(
        start.elapsed() >= Duration::from_millis(950),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn retry_after_is_exposed_on_final_transient_error() {
    let server = MockServer::start(vec![
        MockResponse::error(429, "rate_limit_error", "wait").header("retry-after", "7"),
    ])
    .await;
    let out = anthropic(&server, fast_policy(0)).create(&request()).await;
    match out.result {
        Err(ProviderError::Transient { retry_after, .. }) => {
            assert_eq!(retry_after, Some(Duration::from_secs(7)))
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn overloaded_529_without_json_body_is_retried() {
    let server = MockServer::start(vec![
        MockResponse {
            status: 529,
            headers: vec![],
            body: String::new(),
        },
        MockResponse {
            status: 502,
            headers: vec![("content-type".into(), "text/html".into())],
            body: "<html>bad gateway</html>".into(),
        },
        MockResponse::sse(ok_text("ok", 1, 1)),
    ])
    .await;
    let out = anthropic(&server, fast_policy(3)).create(&request()).await;
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert_eq!(server.requests().len(), 3);
}

type Check = fn(&ProviderError) -> bool;

#[tokio::test]
async fn http_errors_are_classified_and_non_transient_not_retried() {
    let cases: Vec<(MockResponse, Check, &str)> = vec![
        (
            MockResponse::error(401, "authentication_error", "invalid x-api-key"),
            |e| matches!(e, ProviderError::Auth(_)),
            "401",
        ),
        (
            MockResponse::error(403, "permission_error", "forbidden"),
            |e| matches!(e, ProviderError::Auth(_)),
            "403",
        ),
        (
            MockResponse::error(400, "invalid_request_error", "tools.0: bad schema"),
            |e| matches!(e, ProviderError::InvalidRequest(_)),
            "400 invalid",
        ),
        (
            MockResponse::error(
                400,
                "invalid_request_error",
                "prompt is too long: 1200000 tokens > 1000000 maximum",
            ),
            |e| matches!(e, ProviderError::ContextTooLong(_)),
            "400 prompt too long",
        ),
        (
            MockResponse::error(
                400,
                "invalid_request_error",
                "input length and max_tokens exceed context window limit",
            ),
            |e| matches!(e, ProviderError::ContextTooLong(_)),
            "400 context window",
        ),
        (
            MockResponse::error(402, "billing_error", "payment required"),
            |e| matches!(e, ProviderError::QuotaExhausted(_)),
            "402",
        ),
        (
            MockResponse::error(
                400,
                "invalid_request_error",
                "Your credit balance is too low to access the Anthropic API.",
            ),
            |e| matches!(e, ProviderError::QuotaExhausted(_)),
            "credit balance",
        ),
        (
            MockResponse {
                status: 400,
                headers: vec![],
                body: "not json at all".into(),
            },
            |e| matches!(e, ProviderError::InvalidRequest(_)),
            "400 plain text",
        ),
    ];
    for (resp, check, label) in cases {
        let server = MockServer::start(vec![resp, MockResponse::sse(ok_text("ok", 1, 1))]).await;
        let out = anthropic(&server, fast_policy(3)).create(&request()).await;
        let err = out.result.unwrap_err();
        assert!(check(&err), "{label}: classified as {err:?}");
        assert!(!err.is_transient(), "{label}");
        assert_eq!(server.requests().len(), 1, "{label}: retried");
        assert!(out.attempts.is_empty(), "{label}");
    }
}

#[tokio::test]
async fn bedrock_quota_error_is_quota_exhausted_and_not_retried() {
    let server = MockServer::start(vec![
        MockResponse {
            status: 400,
            headers: vec![("x-amzn-errortype".into(), "ServiceQuotaExceededException".into())],
            body: r#"{"__type":"ServiceQuotaExceededException","message":"Your request exceeds the service quota for your account."}"#.into(),
        },
        MockResponse::sse(ok_text("ok", 1, 1)),
    ])
    .await;
    let p = BedrockProvider::bearer("us-east-1", "bedrock-token-ACCEPT-0123456789".into())
        .with_base_url(&server.base)
        .with_retry_policy(fast_policy(3));
    let out = p.create(&request()).await;
    assert!(
        matches!(out.result, Err(ProviderError::QuotaExhausted(_))),
        "{:?}",
        out.result
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn bedrock_auth_failure_is_not_retried() {
    let server = MockServer::start(vec![
        MockResponse {
            status: 403,
            headers: vec![],
            body: r#"{"message":"The security token included in the request is invalid."}"#.into(),
        },
        MockResponse::sse(ok_text("ok", 1, 1)),
    ])
    .await;
    let p = BedrockProvider::bearer("us-east-1", "bedrock-token-ACCEPT-0123456789".into())
        .with_base_url(&server.base)
        .with_retry_policy(fast_policy(3));
    let out = p.create(&request()).await;
    assert!(
        matches!(out.result, Err(ProviderError::Auth(_))),
        "{:?}",
        out.result
    );
    assert_eq!(server.requests().len(), 1);
}

/// Each retry is sent with the same body (the retry must not alter the
/// prompt).
#[tokio::test]
async fn retries_resend_identical_body() {
    let server = MockServer::start(vec![
        MockResponse::error(529, "overloaded_error", "Overloaded"),
        MockResponse::sse(ok_text("ok", 1, 1)),
    ])
    .await;
    anthropic(&server, fast_policy(3))
        .create(&request())
        .await
        .result
        .unwrap();
    let r = server.requests();
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].raw_body, r[1].raw_body);
}
