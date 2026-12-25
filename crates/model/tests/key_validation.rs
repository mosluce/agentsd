//! tenant-byok-providers task 2.4: `validate_key` against a fake provider.

mod common;

use agents_model::{ANTHROPIC_VERSION, KeyCheck, KeyCheckEndpoints, ProviderKind, validate_key};
use common::{MockResponse, MockServer};

const KEY: &str = "sk-test-FAKE-0123456789abcdef";

fn endpoints(base: &str) -> KeyCheckEndpoints {
    KeyCheckEndpoints {
        anthropic_base_url: Some(base.to_string()),
        openai_base_url: Some(format!("{base}/")),
    }
}

/// A body that echoes the key back, to prove reasons never quote it.
fn echo(status: u16) -> MockResponse {
    MockResponse {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: format!(r#"{{"error":{{"message":"Incorrect API key provided: {KEY}"}}}}"#),
    }
}

fn ok() -> MockResponse {
    MockResponse {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: r#"{"data":[]}"#.into(),
    }
}

fn assert_clean(check: &KeyCheck) {
    let text = format!("{check:?}");
    assert!(!text.contains(KEY), "{text}");
    assert!(!text.contains("FAKE-0123"), "{text}");
}

#[tokio::test]
async fn anthropic_request_shape_and_valid() {
    let mock = MockServer::start(vec![ok()]).await;
    let got = validate_key(ProviderKind::Anthropic, KEY, &endpoints(&mock.base)).await;
    assert_eq!(got, KeyCheck::Valid);
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "GET");
    assert_eq!(r.path, "/v1/models");
    assert_eq!(r.header("x-api-key"), Some(KEY));
    assert_eq!(r.header("anthropic-version"), Some(ANTHROPIC_VERSION));
    assert_eq!(r.header("authorization"), None);
}

#[tokio::test]
async fn openai_request_shape_and_valid() {
    let mock = MockServer::start(vec![ok()]).await;
    let got = validate_key(ProviderKind::OpenAi, KEY, &endpoints(&mock.base)).await;
    assert_eq!(got, KeyCheck::Valid);
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "GET");
    // The trailing slash of the base URL does not double up.
    assert_eq!(r.path, "/v1/models");
    assert_eq!(
        r.header("authorization").map(str::to_string),
        Some(format!("Bearer {KEY}"))
    );
    assert_eq!(r.header("x-api-key"), None);
    assert_eq!(r.header("anthropic-version"), None);
}

#[tokio::test]
async fn classification_for_both_providers() {
    for provider in [ProviderKind::Anthropic, ProviderKind::OpenAi] {
        for (status, want) in [
            (401, "invalid"),
            (403, "invalid"),
            (429, "valid"),
            (500, "unavailable"),
            (502, "unavailable"),
            (503, "unavailable"),
            (529, "unavailable"),
        ] {
            let mock = MockServer::start(vec![echo(status)]).await;
            let got = validate_key(provider, KEY, &endpoints(&mock.base)).await;
            assert_clean(&got);
            let kind = match &got {
                KeyCheck::Valid => "valid",
                KeyCheck::Invalid(r) => {
                    assert!(r.contains(&status.to_string()), "{r}");
                    "invalid"
                }
                KeyCheck::Unavailable(r) => {
                    assert!(r.contains(&status.to_string()), "{r}");
                    "unavailable"
                }
            };
            assert_eq!(kind, want, "{provider:?} HTTP {status}: {got:?}");
            // A single request: no retries.
            assert_eq!(mock.requests().len(), 1);
        }
    }
}

#[tokio::test]
async fn connection_error_is_unavailable() {
    // Bind and drop to get a port nobody listens on.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let base = format!("http://{addr}");
    for provider in [ProviderKind::Anthropic, ProviderKind::OpenAi] {
        let got = validate_key(provider, KEY, &endpoints(&base)).await;
        assert_clean(&got);
        assert!(matches!(got, KeyCheck::Unavailable(_)), "{got:?}");
    }
}

#[tokio::test]
async fn redirects_are_not_followed() {
    let mock = MockServer::start(vec![
        MockResponse {
            status: 302,
            headers: vec![("location".into(), "/elsewhere".into())],
            body: String::new(),
        },
        ok(),
    ])
    .await;
    let got = validate_key(ProviderKind::Anthropic, KEY, &endpoints(&mock.base)).await;
    assert!(matches!(got, KeyCheck::Unavailable(_)), "{got:?}");
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn bedrock_empty_and_malformed_keys_are_invalid_without_a_request() {
    let mock = MockServer::start(vec![]).await;
    let e = endpoints(&mock.base);
    for (provider, key) in [
        (ProviderKind::Bedrock, KEY),
        (ProviderKind::Anthropic, ""),
        (ProviderKind::OpenAi, ""),
        (ProviderKind::OpenAi, "sk-test-FAKE\n0123456789abcdef"),
    ] {
        let got = validate_key(provider, key, &e).await;
        assert!(matches!(got, KeyCheck::Invalid(_)), "{provider:?}: {got:?}");
        assert_clean(&got);
    }
    assert!(mock.requests().is_empty());
}
