//! Acceptance (round 2): edge cases of URLs, classification, backoff timing,
//! stream assembly and metering (tasks 3.2–3.5).

mod acceptance_util;
mod common;

use std::time::{Duration, Instant};

use acceptance_util::{
    fast_policy, message_end, message_start, midstream_error, ok_text, request, sse, text_block,
};
use agents_model::sse::{MessageAccumulator, SseDecoder};
use agents_model::{
    ANTHROPIC_DEFAULT_BASE_URL, AnthropicProvider, BedrockProvider, MessagesRequest,
    MessagesResponse, ModelProvider, ProviderError, RetryPolicy, StopReason, Usage,
    bedrock_default_base_url,
};
use common::{MockResponse, MockServer};
use serde_json::json;

fn anthropic(server: &MockServer, policy: RetryPolicy) -> AnthropicProvider {
    AnthropicProvider::new("sk-ant-edges-key-0123456789".into())
        .with_base_url(&server.base)
        .with_retry_policy(policy)
}

fn bearer(server: &MockServer, policy: RetryPolicy) -> BedrockProvider {
    BedrockProvider::bearer("us-east-1", "bedrock-edges-token-0123456789".into())
        .with_base_url(&server.base)
        .with_retry_policy(policy)
}

fn parse_bytewise(body: &[u8]) -> Result<MessagesResponse, ProviderError> {
    let mut dec = SseDecoder::new();
    let mut acc = MessageAccumulator::new();
    for b in body {
        for ev in dec.push(std::slice::from_ref(b)) {
            acc.apply_event(&ev)?;
        }
    }
    if let Some(ev) = dec.finish() {
        acc.apply_event(&ev)?;
    }
    acc.finish()
}

// ---------------------------------------------------------------- URLs

#[test]
fn default_base_urls() {
    assert_eq!(ANTHROPIC_DEFAULT_BASE_URL, "https://api.anthropic.com");
    assert_eq!(
        AnthropicProvider::new("k".into()).base_url(),
        "https://api.anthropic.com"
    );
    assert_eq!(
        bedrock_default_base_url("ap-northeast-1"),
        "https://bedrock-mantle.ap-northeast-1.api.aws/anthropic"
    );
    let b = BedrockProvider::bearer("eu-west-3", "t".into());
    assert_eq!(b.region(), "eu-west-3");
    assert_eq!(
        b.base_url(),
        "https://bedrock-mantle.eu-west-3.api.aws/anthropic"
    );
}

/// A base URL with a trailing slash or a path prefix (proxy) still hits
/// `{base}/v1/messages` exactly once.
#[tokio::test]
async fn base_url_with_trailing_slash_or_prefix() {
    let server = MockServer::start(vec![
        MockResponse::sse(ok_text("a", 1, 1)),
        MockResponse::sse(ok_text("b", 1, 1)),
        MockResponse::sse(ok_text("c", 1, 1)),
    ])
    .await;
    AnthropicProvider::new("sk-ant-edges-key-0123456789".into())
        .with_base_url(format!("{}/", server.base))
        .create(&request())
        .await
        .result
        .unwrap();
    AnthropicProvider::new("sk-ant-edges-key-0123456789".into())
        .with_base_url(format!("{}/proxy/", server.base))
        .create(&request())
        .await
        .result
        .unwrap();
    BedrockProvider::bearer("us-east-1", "bedrock-edges-token-0123456789".into())
        .with_base_url(format!("{}/anthropic/", server.base))
        .create(&request())
        .await
        .result
        .unwrap();
    let paths: Vec<String> = server.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths,
        vec![
            "/v1/messages".to_string(),
            "/proxy/v1/messages".to_string(),
            "/anthropic/v1/messages".to_string()
        ]
    );
    for r in server.requests() {
        assert_eq!(r.method, "POST");
    }
}

/// Bedrock request uses the Bedrock model id; the reported response model
/// (prefixed) is passed through unchanged.
#[tokio::test]
async fn bedrock_model_ids_on_request_and_response() {
    let mut ev = vec![message_start(
        "msg_b",
        "anthropic.claude-haiku-5-5",
        json!({"input_tokens": 2, "output_tokens": 1}),
    )];
    ev.extend(text_block(0, "hi"));
    ev.extend(message_end("end_turn", json!({"output_tokens": 2})));
    let server = MockServer::start(vec![MockResponse::sse(sse(&ev))]).await;
    let req = MessagesRequest::new("claude-haiku-5-5")
        .messages(vec![json!({"role": "user", "content": "hi"})]);
    let r = bearer(&server, fast_policy(0))
        .create(&req)
        .await
        .result
        .unwrap();
    assert_eq!(r.model, "anthropic.claude-haiku-5-5");
    assert_eq!(
        server.requests()[0].json()["model"],
        "anthropic.claude-haiku-5-5"
    );
}

/// `MessagesRequest::default()` has no model: rejected locally.
#[tokio::test]
async fn default_request_without_model_is_rejected_locally() {
    let server = MockServer::start(vec![MockResponse::sse(ok_text("x", 1, 1))]).await;
    let out = anthropic(&server, fast_policy(3))
        .create(&MessagesRequest::default())
        .await;
    assert!(matches!(out.result, Err(ProviderError::InvalidRequest(_))));
    assert!(out.attempts.is_empty());
    assert!(server.requests().is_empty());
}

// ------------------------------------------------------ classification

/// Context-window errors as each provider reports them.
#[tokio::test]
async fn context_too_long_variants_are_not_retried() {
    let cases = vec![
        MockResponse::error(
            400,
            "invalid_request_error",
            "prompt is too long: 1048577 tokens > 1048576 maximum",
        ),
        MockResponse::error(413, "request_too_large", "Request exceeds the maximum size"),
        MockResponse {
            status: 400,
            headers: vec![("content-type".into(), "application/json".into())],
            body: r#"{"message":"Input is too long for requested model."}"#.into(),
        },
    ];
    for resp in cases {
        for use_bedrock in [false, true] {
            let server =
                MockServer::start(vec![resp.clone(), MockResponse::sse(ok_text("x", 1, 1))]).await;
            let out = if use_bedrock {
                bearer(&server, fast_policy(3)).create(&request()).await
            } else {
                anthropic(&server, fast_policy(3)).create(&request()).await
            };
            assert!(
                matches!(out.result, Err(ProviderError::ContextTooLong(_))),
                "{resp:?} (bedrock={use_bedrock}) -> {:?}",
                out.result
            );
            assert_eq!(server.requests().len(), 1);
        }
    }
}

/// 403 permission errors are Auth and not retried, on both providers.
#[tokio::test]
async fn permission_error_is_auth_not_retried() {
    for use_bedrock in [false, true] {
        let server = MockServer::start(vec![
            MockResponse::error(403, "permission_error", "not allowed to use this model"),
            MockResponse::sse(ok_text("x", 1, 1)),
        ])
        .await;
        let out = if use_bedrock {
            bearer(&server, fast_policy(3)).create(&request()).await
        } else {
            anthropic(&server, fast_policy(3)).create(&request()).await
        };
        assert!(matches!(out.result, Err(ProviderError::Auth(_))));
        assert_eq!(server.requests().len(), 1);
    }
}

/// An authentication error delivered as an SSE `error` event is not retried
/// and the usage seen before it is still metered.
#[tokio::test]
async fn auth_error_event_mid_stream_is_not_retried_but_metered() {
    let server = MockServer::start(vec![
        MockResponse::sse(midstream_error("authentication_error", "key revoked", 42)),
        MockResponse::sse(ok_text("x", 1, 1)),
    ])
    .await;
    let out = anthropic(&server, fast_policy(3)).create(&request()).await;
    assert!(
        matches!(out.result, Err(ProviderError::Auth(_))),
        "{:?}",
        out.result
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(out.attempts.len(), 1);
    assert_eq!(out.attempts[0].input_tokens, 42);
}

/// Credit-balance message on a 400 is a quota problem, not a bad request.
#[tokio::test]
async fn credit_balance_is_quota_exhausted() {
    let server = MockServer::start(vec![
        MockResponse::error(
            400,
            "invalid_request_error",
            "Your credit balance is too low to access the Anthropic API.",
        ),
        MockResponse::sse(ok_text("x", 1, 1)),
    ])
    .await;
    let out = anthropic(&server, fast_policy(3)).create(&request()).await;
    assert!(matches!(out.result, Err(ProviderError::QuotaExhausted(_))));
    assert_eq!(server.requests().len(), 1);
}

/// HTTP errors carry no usage, so exhausted rate-limit retries meter
/// nothing and end Transient.
#[tokio::test]
async fn exhausted_http_rate_limits_meter_nothing() {
    let server = MockServer::start(vec![
        MockResponse::error(429, "rate_limit_error", "slow down"),
        MockResponse::error(429, "rate_limit_error", "slow down"),
        MockResponse::error(429, "rate_limit_error", "slow down"),
    ])
    .await;
    let out = anthropic(&server, fast_policy(2)).create(&request()).await;
    assert!(out.result.unwrap_err().is_transient());
    assert!(out.attempts.is_empty());
    assert_eq!(server.requests().len(), 3);
}

// ------------------------------------------------------------- backoff

/// Backoff really waits: base 40ms, two retries => at least 40 + 80 ms.
#[tokio::test]
async fn exponential_backoff_actually_sleeps() {
    let server = MockServer::start(vec![
        MockResponse::error(529, "overloaded_error", "Overloaded"),
        MockResponse::error(529, "overloaded_error", "Overloaded"),
        MockResponse::sse(ok_text("ok", 1, 1)),
    ])
    .await;
    let policy =
        RetryPolicy::deterministic(3, Duration::from_millis(40), Duration::from_millis(1000));
    let start = Instant::now();
    anthropic(&server, policy)
        .create(&request())
        .await
        .result
        .unwrap();
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_millis(120), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

/// `retry-after-ms` (sent by the Anthropic API) is honoured.
#[tokio::test]
async fn retry_after_ms_header_is_honoured() {
    let server = MockServer::start(vec![
        MockResponse::error(429, "rate_limit_error", "slow down").header("retry-after-ms", "300"),
        MockResponse::sse(ok_text("ok", 1, 1)),
    ])
    .await;
    let start = Instant::now();
    anthropic(&server, fast_policy(3))
        .create(&request())
        .await
        .result
        .unwrap();
    assert!(start.elapsed() >= Duration::from_millis(300));
}

/// `retry-after` on a 529 overload is honoured too.
#[tokio::test]
async fn retry_after_on_overload_is_honoured() {
    let server = MockServer::start(vec![
        MockResponse::error(529, "overloaded_error", "Overloaded").header("retry-after", "1"),
        MockResponse::sse(ok_text("ok", 1, 1)),
    ])
    .await;
    let start = Instant::now();
    bearer(&server, fast_policy(3))
        .create(&request())
        .await
        .result
        .unwrap();
    assert!(start.elapsed() >= Duration::from_secs(1));
}

// ---------------------------------------------------- stream assembly

/// Parallel tool calls: several `tool_use` blocks, each with its own split
/// `input_json_delta`, keep order, ids and inputs.
#[tokio::test]
async fn parallel_tool_uses_are_assembled_independently() {
    let mut ev = vec![message_start(
        "msg_t",
        "claude-opus-5-5",
        json!({"input_tokens": 5, "output_tokens": 1}),
    )];
    ev.extend(text_block(0, "Running two tools."));
    ev.push(json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_a","name":"bash","input":{}}}));
    ev.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":""}}));
    ev.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"comm"}}));
    ev.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"and\": \"ls -la\"}"}}));
    ev.push(json!({"type":"content_block_stop","index":1}));
    ev.push(json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_b","name":"read_file","input":{}}}));
    ev.push(json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"/work/讀我.md\", "}}));
    ev.push(json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"lines\": [1, 20], \"opts\": {\"raw\": true}}"}}));
    ev.push(json!({"type":"content_block_stop","index":2}));
    ev.extend(message_end("tool_use", json!({"output_tokens": 30})));
    let server = MockServer::start(vec![MockResponse::sse(sse(&ev))]).await;
    let r = anthropic(&server, fast_policy(0))
        .create(&request())
        .await
        .result
        .unwrap();
    assert_eq!(r.stop_reason, StopReason::ToolUse);
    let tools: Vec<_> = r.tool_uses().cloned().collect();
    assert_eq!(
        tools,
        vec![
            json!({"type":"tool_use","id":"toolu_a","name":"bash","input":{"command":"ls -la"}}),
            json!({"type":"tool_use","id":"toolu_b","name":"read_file",
                   "input":{"path":"/work/讀我.md","lines":[1,20],"opts":{"raw":true}}}),
        ]
    );
    assert_eq!(r.content.len(), 3);
    assert_eq!(r.text(), "Running two tools.");
}

/// `redacted_thinking` (no deltas) and `thinking` with signature are kept
/// exactly, in position, and can be sent back unchanged.
#[tokio::test]
async fn redacted_thinking_and_thinking_are_preserved_in_order() {
    let mut ev = vec![message_start(
        "msg_th",
        "claude-opus-5-5",
        json!({"input_tokens": 5, "output_tokens": 1}),
    )];
    ev.push(json!({"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"EmwKAhgBEgy3va3pzix/LafPsn4aDFIT2Xlxh0L5L8rLVyIwxtE3rAFBa8cr3qpP"}}));
    ev.push(json!({"type":"content_block_stop","index":0}));
    ev.push(json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"","signature":""}}));
    ev.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"Let me "}}));
    ev.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"思考一下。"}}));
    ev.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds"}}));
    ev.push(json!({"type":"content_block_stop","index":1}));
    ev.extend(text_block(2, "Answer."));
    ev.extend(message_end("end_turn", json!({"output_tokens": 9})));
    let server = MockServer::start(vec![
        MockResponse::sse(sse(&ev)),
        MockResponse::sse(ok_text("next", 1, 1)),
    ])
    .await;
    let p = anthropic(&server, fast_policy(0));
    let r = p.create(&request()).await.result.unwrap();
    let expected = vec![
        json!({"type":"redacted_thinking","data":"EmwKAhgBEgy3va3pzix/LafPsn4aDFIT2Xlxh0L5L8rLVyIwxtE3rAFBa8cr3qpP"}),
        json!({"type":"thinking","thinking":"Let me 思考一下。","signature":"EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds"}),
        json!({"type":"text","text":"Answer."}),
    ];
    assert_eq!(r.content, expected);

    let next = MessagesRequest::new("claude-opus-5-5").messages(vec![
        json!({"role":"user","content":"hi"}),
        json!({"role":"assistant","content": r.content}),
        json!({"role":"user","content":"more"}),
    ]);
    p.create(&next).await.result.unwrap();
    let sent = server.requests()[1].json();
    assert_eq!(sent["messages"][1]["content"], json!(expected));
}

/// Multi-byte text split at every byte boundary decodes correctly.
#[test]
fn multibyte_text_split_at_every_byte() {
    let text = "繁體中文、日本語、emoji 🧪🚀 and ascii";
    let body = ok_text(text, 3, 4);
    let r = parse_bytewise(body.as_bytes()).unwrap();
    assert_eq!(r.text(), text);
}

/// A text block whose `content_block_start` already carries text is
/// extended by deltas, not replaced.
#[test]
fn initial_block_text_is_extended_by_deltas() {
    let mut ev = vec![message_start(
        "m",
        "claude-opus-5-5",
        json!({"input_tokens": 1}),
    )];
    ev.push(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Hel"}}));
    ev.push(
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}),
    );
    ev.push(json!({"type":"ping"}));
    ev.push(
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"!"}}),
    );
    ev.push(json!({"type":"content_block_stop","index":0}));
    ev.extend(message_end("end_turn", json!({"output_tokens": 2})));
    let r = parse_bytewise(sse(&ev).as_bytes()).unwrap();
    assert_eq!(r.text(), "Hello!");
}

/// Cache usage from `message_start` survives a `message_delta` that only
/// updates output tokens, and `attempts` ends with the final usage after a
/// mid-stream failure was retried.
#[tokio::test]
async fn cache_usage_and_attempts_after_retry() {
    let mut ev = vec![message_start(
        "msg_c",
        "claude-opus-5-5",
        json!({"input_tokens": 12, "output_tokens": 1,
               "cache_creation_input_tokens": 300, "cache_read_input_tokens": 4000}),
    )];
    ev.extend(text_block(0, "ok"));
    ev.extend(message_end("end_turn", json!({"output_tokens": 55})));
    let server = MockServer::start(vec![
        MockResponse::sse(midstream_error("overloaded_error", "Overloaded", 9)),
        MockResponse::sse(sse(&ev)),
    ])
    .await;
    let out = anthropic(&server, fast_policy(3)).create(&request()).await;
    let r = out.result.unwrap();
    let final_usage = Usage {
        input_tokens: 12,
        output_tokens: 55,
        cache_creation_input_tokens: 300,
        cache_read_input_tokens: 4000,
    };
    assert_eq!(r.usage, final_usage);
    assert_eq!(out.attempts.len(), 2);
    assert_eq!(out.attempts[0].input_tokens, 9);
    assert_eq!(out.attempts[1], final_usage);
}

/// `tool_choice` is never forced and `tools` is absent without tools; an
/// effort value is passed through verbatim.
#[tokio::test]
async fn effort_and_tool_choice_on_the_wire() {
    let server = MockServer::start(vec![
        MockResponse::sse(ok_text("a", 1, 1)),
        MockResponse::sse(ok_text("b", 1, 1)),
    ])
    .await;
    let p = bearer(&server, fast_policy(0));
    p.create(&request().effort("max")).await.result.unwrap();
    p.create(&request().tools(vec![
        json!({"name":"t","description":"d","input_schema":{"type":"object"}}),
    ]))
    .await
    .result
    .unwrap();
    let reqs = server.requests();
    let a = reqs[0].json();
    assert_eq!(a["output_config"], json!({"effort": "max"}));
    assert!(a.get("tools").is_none());
    assert!(a.get("tool_choice").is_none());
    let b = reqs[1].json();
    assert_eq!(b["tool_choice"], json!({"type": "auto"}));
    assert!(b.get("output_config").is_none());
    for body in [&a, &b] {
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(body["max_tokens"], json!(64000));
    }
}
