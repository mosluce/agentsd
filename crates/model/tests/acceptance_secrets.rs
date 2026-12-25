//! Acceptance: credentials never appear in errors, Debug output, logs or
//! request bodies (task 3.4; spec model-provider "模型憑證不離開平台").

mod acceptance_util;
mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};

use acceptance_util::{fast_policy, midstream_error, ok_text, request};
use agents_model::{
    AnthropicProvider, BedrockAuth, BedrockProvider, CreateOutcome, ModelProvider, ProviderError,
};
use aws_credential_types::Credentials;
use aws_credential_types::provider::SharedCredentialsProvider;
use common::{MockResponse, MockServer};

const API_KEY: &str = "sk-ant-api03-ACCEPT-SECRET-zzzz-9876543210";
const BEARER: &str = "ABSKQmVkcm9ja0FQSUtleS-ACCEPT-SECRET-0000";
const AWS_ACCESS: &str = "AKIAACCEPTANCE00001";
const AWS_SECRET: &str = "aws-secret-ACCEPT-SECRET-wJalrXUtnFEMI-K7MDENG";
const AWS_TOKEN: &str = "aws-session-ACCEPT-SECRET-FwoGZXIvYXdzEJr";

const ALL: [&str; 4] = [API_KEY, BEARER, AWS_SECRET, AWS_TOKEN];

fn sigv4_auth() -> BedrockAuth {
    BedrockAuth::Sigv4(SharedCredentialsProvider::new(Credentials::new(
        AWS_ACCESS,
        AWS_SECRET,
        Some(AWS_TOKEN.into()),
        None,
        "acceptance",
    )))
}

fn assert_clean(label: &str, out: &CreateOutcome) {
    let text = match &out.result {
        Ok(r) => format!("{r:?}"),
        Err(e) => format!("{e} | {e:?}"),
    };
    let text = format!("{text} | {out:?}");
    for s in ALL {
        assert!(!text.contains(s), "{label}: credential leaked: {text}");
    }
}

/// Error responses whose text echoes `secrets` (a provider can only scrub
/// the credentials it holds, so each test echoes only those).
fn echoing_responses(secrets: &[&str]) -> Vec<MockResponse> {
    let echo = format!("echo: {}", secrets.join(" / "));
    vec![
        MockResponse::error(401, "authentication_error", &echo),
        MockResponse::error(400, "invalid_request_error", &echo),
        MockResponse::error(402, "billing_error", &echo),
        MockResponse {
            status: 500,
            headers: vec![],
            body: echo.clone(),
        },
        MockResponse::sse(midstream_error("invalid_request_error", &echo, 1)),
        MockResponse::sse(midstream_error("overloaded_error", &echo, 1)),
    ]
}

#[tokio::test]
async fn anthropic_errors_echoing_the_key_are_scrubbed() {
    for (i, resp) in echoing_responses(&[API_KEY]).into_iter().enumerate() {
        let server = MockServer::start(vec![resp]).await;
        let p = AnthropicProvider::new(API_KEY.into())
            .with_base_url(&server.base)
            .with_retry_policy(fast_policy(0));
        let out = p.create(&request()).await;
        assert!(out.result.is_err());
        // Only the key this provider holds is known to it; check that one.
        let text = format!("{:?} {}", out, out.result.as_ref().unwrap_err());
        assert!(!text.contains(API_KEY), "case {i}: {text}");
    }
}

#[tokio::test]
async fn bedrock_bearer_errors_echoing_the_token_are_scrubbed() {
    for (i, resp) in echoing_responses(&[BEARER]).into_iter().enumerate() {
        let server = MockServer::start(vec![resp]).await;
        let p = BedrockProvider::bearer("us-east-1", BEARER.into())
            .with_base_url(&server.base)
            .with_retry_policy(fast_policy(0));
        let out = p.create(&request()).await;
        assert!(out.result.is_err());
        let text = format!("{:?} {}", out, out.result.as_ref().unwrap_err());
        assert!(!text.contains(BEARER), "case {i}: {text}");
    }
}

/// SigV4 credentials (secret key, session token) are credentials too: an
/// error body that echoes them must not carry them into ProviderError.
#[tokio::test]
async fn bedrock_sigv4_errors_echoing_credentials_are_scrubbed() {
    for (i, resp) in echoing_responses(&[AWS_SECRET, AWS_TOKEN])
        .into_iter()
        .enumerate()
    {
        let server = MockServer::start(vec![resp]).await;
        let p = BedrockProvider::new("us-east-1", sigv4_auth())
            .with_base_url(&server.base)
            .with_retry_policy(fast_policy(0));
        let out = p.create(&request()).await;
        assert!(out.result.is_err());
        let text = format!("{:?} {}", out, out.result.as_ref().unwrap_err());
        for s in [AWS_SECRET, AWS_TOKEN] {
            assert!(
                !text.contains(s),
                "case {i}: SigV4 credential leaked: {text}"
            );
        }
    }
}

#[tokio::test]
async fn successful_calls_carry_no_credentials() {
    let server = MockServer::start(vec![
        MockResponse::sse(ok_text("hello", 1, 1)),
        MockResponse::sse(ok_text("hello", 1, 1)),
        MockResponse::sse(ok_text("hello", 1, 1)),
    ])
    .await;
    let a = AnthropicProvider::new(API_KEY.into()).with_base_url(&server.base);
    assert_clean("anthropic", &a.create(&request()).await);
    let b = BedrockProvider::bearer("us-east-1", BEARER.into()).with_base_url(&server.base);
    assert_clean("bearer", &b.create(&request()).await);
    let c = BedrockProvider::new("us-east-1", sigv4_auth()).with_base_url(&server.base);
    assert_clean("sigv4", &c.create(&request()).await);
    for r in server.requests() {
        let body = String::from_utf8_lossy(&r.raw_body);
        for s in ALL {
            assert!(!body.contains(s), "credential in request body");
        }
        // The SigV4 secret key is never sent in any header.
        for (k, v) in &r.headers {
            assert!(!v.contains(AWS_SECRET), "secret key in header {k}");
        }
    }
}

#[test]
fn debug_of_providers_and_auth_is_redacted() {
    let all = format!(
        "{:?} {:?} {:?} {:?} {:?}",
        AnthropicProvider::new(API_KEY.into()),
        BedrockProvider::bearer("us-east-1", BEARER.into()),
        BedrockProvider::new("us-east-1", sigv4_auth()),
        BedrockAuth::Bearer(BEARER.into()),
        sigv4_auth(),
    );
    for s in ALL {
        assert!(!all.contains(s), "credential in Debug: {all}");
    }
}

#[tokio::test]
async fn key_with_invalid_header_characters_fails_without_echoing_it() {
    let bad_key = "sk-ant-ACCEPT-SECRET\n-injected-header: x";
    let server = MockServer::start(vec![MockResponse::sse(ok_text("x", 1, 1))]).await;
    let p = AnthropicProvider::new(bad_key.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast_policy(3));
    let out = p.create(&request()).await;
    let err = out.result.unwrap_err();
    assert!(matches!(err, ProviderError::Auth(_)), "{err:?}");
    let text = format!("{err} {err:?}");
    assert!(!text.contains("ACCEPT-SECRET"), "{text}");
    assert!(server.requests().is_empty(), "malformed key was sent");
}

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

#[tokio::test(flavor = "current_thread")]
async fn logs_from_every_error_path_contain_no_credentials() {
    let buf = Buf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(subscriber);

    for (a_resp, b_resp) in echoing_responses(&[API_KEY])
        .into_iter()
        .zip(echoing_responses(&[BEARER]))
    {
        let server = MockServer::start(vec![a_resp.clone(), a_resp]).await;
        let a = AnthropicProvider::new(API_KEY.into())
            .with_base_url(&server.base)
            .with_retry_policy(fast_policy(1));
        let _ = a.create(&request()).await;
        let server = MockServer::start(vec![b_resp.clone(), b_resp]).await;
        let b = BedrockProvider::bearer("us-east-1", BEARER.into())
            .with_base_url(&server.base)
            .with_retry_policy(fast_policy(1));
        let _ = b.create(&request()).await;
    }

    let logs = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(!logs.is_empty(), "expected some failure logs");
    assert!(!logs.contains(API_KEY), "API key in logs: {logs}");
    assert!(!logs.contains(BEARER), "bearer token in logs: {logs}");
}
