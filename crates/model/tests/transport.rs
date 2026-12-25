//! Request bodies, URLs and headers of both providers; credentials never leak
//! (tasks 3.2, 3.4).

mod common;

use agents_model::{
    AnthropicProvider, BedrockAuth, BedrockProvider, Compaction, ContextEditing, MessagesRequest,
    ModelProvider, ProviderError, ProviderKind, RetryPolicy,
};
use aws_credential_types::Credentials;
use aws_credential_types::provider::SharedCredentialsProvider;
use common::{Captured, MockResponse, MockServer, fixture};
use serde_json::{Value, json};

const API_KEY: &str = "sk-ant-api03-SUPERSECRET-0123456789";
const BEARER: &str = "bedrock-api-key-SUPERSECRET-ABCDEFGH";
const AWS_ACCESS_KEY: &str = "AKIDEXAMPLETEST01";
const AWS_SECRET_KEY: &str = "wJalrXUtnFEMI-SUPERSECRET-bPxRfiCYKEY";
const AWS_SESSION_TOKEN: &str = "FwoGZXIvYXdzSESSIONTOKENEXAMPLE";

fn full_request() -> MessagesRequest {
    MessagesRequest::new("claude-opus-5-5")
        .system(vec![json!({
            "type": "text",
            "text": "You are a helpful agent.",
            "cache_control": {"type": "ephemeral"}
        })])
        .messages(vec![
            json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
        ])
        .tools(vec![
            json!({"type": "bash_20250124", "name": "bash"}),
            json!({"type": "text_editor_20250728", "name": "str_replace_based_edit_tool"}),
        ])
        .effort("medium")
}

fn expected_body(model: &str) -> Value {
    json!({
        "model": model,
        "max_tokens": 64000,
        "stream": true,
        "thinking": {"type": "adaptive"},
        "cache_control": {"type": "ephemeral"},
        "system": [{
            "type": "text",
            "text": "You are a helpful agent.",
            "cache_control": {"type": "ephemeral"}
        }],
        "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
        "tools": [
            {"type": "bash_20250124", "name": "bash"},
            {"type": "text_editor_20250728", "name": "str_replace_based_edit_tool"}
        ],
        "tool_choice": {"type": "auto"},
        "output_config": {"effort": "medium"}
    })
}

/// Asserts no captured header or body contains any of `secrets`.
fn assert_no_secret_on_wire(req: &Captured, secrets: &[&str], allowed_header: Option<&str>) {
    let body = String::from_utf8_lossy(&req.raw_body);
    for s in secrets {
        assert!(!body.contains(s), "secret in body");
        for (k, v) in &req.headers {
            if Some(k.as_str()) == allowed_header {
                continue;
            }
            assert!(!v.contains(s), "secret in header {k}");
        }
    }
}

#[tokio::test]
async fn anthropic_request_snapshot_and_headers() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = AnthropicProvider::new(API_KEY.into()).with_base_url(&server.base);
    assert_eq!(p.kind(), ProviderKind::Anthropic);
    p.create(&full_request()).await.result.unwrap();

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/v1/messages");
    assert_eq!(r.json(), expected_body("claude-opus-5-5"));
    assert_eq!(r.header("x-api-key"), Some(API_KEY));
    assert_eq!(r.header("anthropic-version"), Some("2026-10-21"));
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert!(r.header("authorization").is_none());
    assert_no_secret_on_wire(r, &[API_KEY], Some("x-api-key"));
}

#[tokio::test]
async fn anthropic_minimal_request_omits_optional_fields() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = AnthropicProvider::new(API_KEY.into()).with_base_url(format!("{}/", server.base));
    let req = MessagesRequest::new("claude-haiku-5-5")
        .messages(vec![json!({"role": "user", "content": "hi"})]);
    p.create(&req).await.result.unwrap();
    let body = server.requests()[0].json();
    assert_eq!(
        body,
        json!({
            "model": "claude-haiku-5-5",
            "max_tokens": 64000,
            "stream": true,
            "thinking": {"type": "adaptive"},
            "cache_control": {"type": "ephemeral"},
            "messages": [{"role": "user", "content": "hi"}]
        })
    );
}

#[tokio::test]
async fn unknown_model_fails_without_http_request() {
    let server = MockServer::start(vec![]).await;
    let p = AnthropicProvider::new(API_KEY.into()).with_base_url(&server.base);
    let out = p.create(&MessagesRequest::new("claude-unknown-1")).await;
    assert!(
        matches!(out.result, Err(ProviderError::InvalidRequest(ref m)) if m.contains("claude-unknown-1"))
    );
    assert!(out.attempts.is_empty());
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn bedrock_bearer_request_snapshot_and_headers() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = BedrockProvider::bearer("us-east-1", BEARER.into())
        .with_base_url(format!("{}/anthropic", server.base));
    assert_eq!(p.kind(), ProviderKind::Bedrock);
    p.create(&full_request()).await.result.unwrap();

    let r = &server.requests()[0];
    assert_eq!(r.path, "/anthropic/v1/messages");
    assert_eq!(r.json(), expected_body("anthropic.claude-opus-5-5"));
    assert_eq!(r.header("x-api-key"), Some(BEARER));
    assert_eq!(r.header("anthropic-version"), Some("2026-10-21"));
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert!(r.header("authorization").is_none());
    assert_no_secret_on_wire(r, &[BEARER], Some("x-api-key"));
}

fn static_credentials() -> SharedCredentialsProvider {
    SharedCredentialsProvider::new(Credentials::new(
        AWS_ACCESS_KEY,
        AWS_SECRET_KEY,
        Some(AWS_SESSION_TOKEN.into()),
        None,
        "test",
    ))
}

#[tokio::test]
async fn bedrock_sigv4_request_is_signed() {
    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = BedrockProvider::new("eu-west-1", BedrockAuth::Sigv4(static_credentials()))
        .with_base_url(format!("{}/anthropic", server.base));
    p.check_credentials().await.unwrap();
    p.create(&full_request()).await.result.unwrap();

    let r = &server.requests()[0];
    assert_eq!(r.path, "/anthropic/v1/messages");
    assert_eq!(r.json(), expected_body("anthropic.claude-opus-5-5"));
    assert_eq!(r.header("anthropic-version"), Some("2026-10-21"));
    assert!(r.header("x-api-key").is_none());

    let auth = r.header("authorization").expect("Authorization header");
    assert!(
        auth.starts_with(&format!("AWS4-HMAC-SHA256 Credential={AWS_ACCESS_KEY}/")),
        "{auth}"
    );
    assert!(
        auth.contains("/eu-west-1/bedrock-mantle/aws4_request"),
        "{auth}"
    );
    let signed = auth
        .split("SignedHeaders=")
        .nth(1)
        .and_then(|s| s.split(',').next())
        .unwrap();
    for h in ["anthropic-version", "content-type", "host", "x-amz-date"] {
        assert!(
            signed.split(';').any(|x| x == h),
            "{h} not signed: {signed}"
        );
    }
    assert!(auth.contains("Signature="));
    assert!(r.header("x-amz-date").is_some());
    // The session token is part of SigV4 and must be sent; the secret key
    // never is.
    assert_eq!(r.header("x-amz-security-token"), Some(AWS_SESSION_TOKEN));
    assert_no_secret_on_wire(r, &[AWS_SECRET_KEY], None);
}

/// Parses an `x-amz-date` value (`YYYYMMDDTHHMMSSZ`).
fn parse_amz_date(s: &str) -> std::time::SystemTime {
    let n = |r: std::ops::Range<usize>| s[r].parse::<i64>().unwrap();
    let (y, m, d) = (n(0..4), n(4..6), n(6..8));
    let (hh, mm, ss) = (n(9..11), n(11..13), n(13..15));
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hh * 3600 + mm * 60 + ss;
    std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64)
}

/// Recomputes the SigV4 signature from what the server received; a match
/// proves the request was not altered after signing.
#[tokio::test]
async fn bedrock_sigv4_signature_verifies() {
    use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
    use aws_sigv4::sign::v4;

    let server = MockServer::start(vec![MockResponse::sse(fixture("text.sse"))]).await;
    let p = BedrockProvider::new("us-west-2", BedrockAuth::Sigv4(static_credentials()))
        .with_base_url(format!("{}/anthropic", server.base));
    p.create(&full_request()).await.result.unwrap();
    let r = &server.requests()[0];

    let identity = Credentials::new(
        AWS_ACCESS_KEY,
        AWS_SECRET_KEY,
        Some(AWS_SESSION_TOKEN.into()),
        None,
        "test",
    )
    .into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region("us-west-2")
        .name("bedrock-mantle")
        .time(parse_amz_date(r.header("x-amz-date").unwrap()))
        .settings(SigningSettings::default())
        .build()
        .unwrap()
        .into();
    let url = format!("{}{}", server.base, r.path);
    let signable = SignableRequest::new(
        "POST",
        url.as_str(),
        [
            ("content-type", r.header("content-type").unwrap()),
            ("anthropic-version", r.header("anthropic-version").unwrap()),
        ]
        .into_iter(),
        SignableBody::Bytes(&r.raw_body),
    )
    .unwrap();
    let (instructions, _) = sign(signable, &params).unwrap().into_parts();
    let expected = instructions
        .headers()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.to_string())
        .unwrap();
    assert_eq!(r.header("authorization"), Some(expected.as_str()));
}

#[tokio::test]
async fn bedrock_default_url_uses_region() {
    let p = BedrockProvider::bearer("ap-northeast-1", BEARER.into());
    assert_eq!(
        p.base_url(),
        "https://bedrock-mantle.ap-northeast-1.api.aws/anthropic"
    );
    assert_eq!(p.region(), "ap-northeast-1");
    let a = AnthropicProvider::new(API_KEY.into());
    assert_eq!(a.base_url(), "https://api.anthropic.com");
}

#[tokio::test]
async fn debug_output_never_contains_credentials() {
    let a = AnthropicProvider::new(API_KEY.into());
    let b = BedrockProvider::bearer("us-east-1", BEARER.into());
    let c = BedrockProvider::new("us-east-1", BedrockAuth::Sigv4(static_credentials()));
    let auth = BedrockAuth::Bearer(BEARER.into());
    let all = format!(
        "{a:?} {b:?} {c:?} {auth:?} {:?}",
        BedrockAuth::Sigv4(static_credentials())
    );
    for s in [API_KEY, BEARER, AWS_SECRET_KEY, AWS_SESSION_TOKEN] {
        assert!(!all.contains(s), "credential in Debug output: {all}");
    }
}

#[tokio::test]
async fn auth_errors_never_contain_credentials() {
    // A provider that echoes the credential back in its error message.
    let server = MockServer::start(vec![
        MockResponse::error(
            401,
            "authentication_error",
            &format!("invalid x-api-key: {API_KEY}"),
        ),
        MockResponse::error(
            403,
            "permission_error",
            &format!("token {BEARER} not allowed"),
        ),
    ])
    .await;
    let a = AnthropicProvider::new(API_KEY.into()).with_base_url(&server.base);
    let err = a.create(&full_request()).await.result.unwrap_err();
    assert!(matches!(err, ProviderError::Auth(_)), "{err:?}");
    let text = format!("{err} {err:?}");
    assert!(!text.contains(API_KEY), "{text}");
    assert!(text.contains("[REDACTED]"), "{text}");

    let b = BedrockProvider::bearer("us-east-1", BEARER.into()).with_base_url(&server.base);
    let err = b.create(&full_request()).await.result.unwrap_err();
    assert!(matches!(err, ProviderError::Auth(_)), "{err:?}");
    let text = format!("{err} {err:?}");
    assert!(!text.contains(BEARER), "{text}");
}

#[tokio::test]
async fn empty_bearer_token_fails_credential_check() {
    let p = BedrockProvider::bearer("us-east-1", "  ".into());
    assert!(matches!(
        p.check_credentials().await,
        Err(ProviderError::Auth(_))
    ));
}

#[tokio::test]
async fn connection_refused_is_transient() {
    // Bind and drop a listener to get a closed local port.
    let addr = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    let p = AnthropicProvider::new(API_KEY.into())
        .with_base_url(format!("http://{addr}"))
        .with_retry_policy(RetryPolicy::none());
    let out = p.create(&full_request()).await;
    let err = out.result.unwrap_err();
    assert!(err.is_transient(), "{err:?}");
    assert!(!format!("{err:?}").contains(API_KEY));
    assert!(out.attempts.is_empty());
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

#[tokio::test]
async fn anthropic_beta_header_only_with_context_editing() {
    let server = MockServer::start(vec![
        MockResponse::sse(fixture("text.sse")),
        MockResponse::sse(fixture("text.sse")),
    ])
    .await;
    let p = AnthropicProvider::new(API_KEY.into()).with_base_url(&server.base);
    p.create(&full_request()).await.result.unwrap();
    p.create(&full_request().context_editing(editing()))
        .await
        .result
        .unwrap();
    let reqs = server.requests();
    assert!(reqs[0].header("anthropic-beta").is_none());
    assert!(reqs[0].json().get("context_management").is_none());
    assert_eq!(
        reqs[1].header("anthropic-beta"),
        Some("context-management-2025-06-27")
    );
    assert!(reqs[1].json().get("context_management").is_some());
}

#[tokio::test]
async fn bedrock_bearer_beta_header_only_with_context_editing() {
    let server = MockServer::start(vec![
        MockResponse::sse(fixture("text.sse")),
        MockResponse::sse(fixture("text.sse")),
    ])
    .await;
    let p = BedrockProvider::bearer("us-east-1", BEARER.into())
        .with_base_url(format!("{}/anthropic", server.base));
    p.create(&full_request()).await.result.unwrap();
    p.create(&full_request().context_editing(editing()))
        .await
        .result
        .unwrap();
    let reqs = server.requests();
    assert!(reqs[0].header("anthropic-beta").is_none());
    assert_eq!(
        reqs[1].header("anthropic-beta"),
        Some("context-management-2025-06-27")
    );
}

#[tokio::test]
async fn bedrock_sigv4_signs_beta_header_with_context_editing() {
    let server = MockServer::start(vec![
        MockResponse::sse(fixture("text.sse")),
        MockResponse::sse(fixture("text.sse")),
    ])
    .await;
    let p = BedrockProvider::new("eu-west-1", BedrockAuth::Sigv4(static_credentials()))
        .with_base_url(format!("{}/anthropic", server.base));
    p.create(&full_request()).await.result.unwrap();
    p.create(&full_request().context_editing(editing()))
        .await
        .result
        .unwrap();
    let signed_of = |r: &Captured| {
        r.header("authorization")
            .unwrap()
            .split("SignedHeaders=")
            .nth(1)
            .and_then(|s| s.split(',').next())
            .unwrap()
            .to_string()
    };
    let reqs = server.requests();
    assert!(reqs[0].header("anthropic-beta").is_none());
    assert!(
        !signed_of(&reqs[0])
            .split(';')
            .any(|x| x == "anthropic-beta")
    );
    assert_eq!(
        reqs[1].header("anthropic-beta"),
        Some("context-management-2025-06-27")
    );
    assert!(
        signed_of(&reqs[1])
            .split(';')
            .any(|x| x == "anthropic-beta")
    );
}

/// Request variants and the `anthropic-beta` value each needs
/// (conversation-compaction D5).
fn beta_cases() -> Vec<(MessagesRequest, Option<&'static str>)> {
    let carrying = full_request().messages(vec![
        json!({"role": "assistant", "content": [
            {"type": "compaction", "content": "summary", "signature": "sig"}
        ]}),
        json!({"role": "user", "content": [{"type": "text", "text": "next"}]}),
    ]);
    vec![
        (full_request(), None),
        (
            full_request().context_editing(editing()),
            Some("context-management-2025-06-27"),
        ),
        (
            full_request()
                .context_editing(editing())
                .compaction(Compaction::new("keep ids")),
            Some("compact-2026-09-04"),
        ),
        (carrying.clone(), Some("compact-2026-09-04")),
        (
            carrying.context_editing(editing()),
            Some("context-management-2025-06-27,compact-2026-09-04"),
        ),
    ]
}

async fn assert_beta_headers(p: &dyn ModelProvider, server: &MockServer) {
    let cases = beta_cases();
    for (req, _) in &cases {
        p.create(req).await.result.unwrap();
    }
    let reqs = server.requests();
    for (i, (req, beta)) in cases.iter().enumerate() {
        assert_eq!(reqs[i].header("anthropic-beta"), *beta, "case {i}");
        let body = reqs[i].json();
        assert_eq!(
            body.get("compaction").is_some(),
            req.compaction.is_some(),
            "case {i}"
        );
        // Never both `compaction` and `context_management`.
        assert_eq!(
            body.get("context_management").is_some(),
            req.context_editing.is_some() && req.compaction.is_none(),
            "case {i}"
        );
    }
}

fn sse_responses(n: usize) -> Vec<MockResponse> {
    (0..n)
        .map(|_| MockResponse::sse(fixture("text.sse")))
        .collect()
}

#[tokio::test]
async fn anthropic_beta_header_combinations_with_compaction() {
    let server = MockServer::start(sse_responses(beta_cases().len())).await;
    let p = AnthropicProvider::new(API_KEY.into()).with_base_url(&server.base);
    assert_beta_headers(&p, &server).await;
}

#[tokio::test]
async fn bedrock_bearer_beta_header_combinations_with_compaction() {
    let server = MockServer::start(sse_responses(beta_cases().len())).await;
    let p = BedrockProvider::bearer("us-east-1", BEARER.into())
        .with_base_url(format!("{}/anthropic", server.base));
    assert_beta_headers(&p, &server).await;
}

#[tokio::test]
async fn bedrock_sigv4_signs_combined_beta_header() {
    let server = MockServer::start(sse_responses(beta_cases().len())).await;
    let p = BedrockProvider::new("eu-west-1", BedrockAuth::Sigv4(static_credentials()))
        .with_base_url(format!("{}/anthropic", server.base));
    assert_beta_headers(&p, &server).await;
    for (i, r) in server.requests().iter().enumerate() {
        let signed = r
            .header("authorization")
            .unwrap()
            .split("SignedHeaders=")
            .nth(1)
            .and_then(|s| s.split(',').next())
            .unwrap()
            .to_string();
        assert_eq!(
            signed.split(';').any(|x| x == "anthropic-beta"),
            r.header("anthropic-beta").is_some(),
            "case {i}: {signed}"
        );
    }
}
