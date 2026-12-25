//! Blind acceptance tests (tenant-byok-providers design D6): validating a
//! tenant's API key against its provider with `agents_model::validate_key`.
//!
//! The 10-second timeout is not configurable through the public API, so a
//! "server slower than the timeout" case is not exercised (it would take
//! more than 10 s); an unreachable server stands in for the
//! connection-failure half of "5xx / timeout -> unavailable".

use std::sync::{Arc, Mutex};

use agents_model::{ANTHROPIC_VERSION, KeyCheck, KeyCheckEndpoints, ProviderKind, validate_key};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, Response, StatusCode};

const KEY: &str = "sk-test-FAKE-0123456789abcdef";

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct Fake {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// A server answering every request with `status` and a body that quotes
/// the key (as some providers do), recording each request.
async fn fake(status: u16) -> Fake {
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let rec = seen.clone();
    let app = Router::new().fallback(move |req: Request<Body>| {
        let rec = rec.clone();
        async move {
            rec.lock().unwrap().push(Seen {
                method: req.method().to_string(),
                path: req.uri().path().to_string(),
                headers: req
                    .headers()
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
                    .collect(),
            });
            let body = format!(
                r#"{{"error":{{"type":"authentication_error","message":"Incorrect API key provided: {KEY}"}}}}"#
            );
            Response::builder()
                .status(StatusCode::from_u16(status).unwrap())
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Fake {
        base: format!("http://{addr}"),
        seen,
    }
}

fn eps(base: &str) -> KeyCheckEndpoints {
    KeyCheckEndpoints {
        anthropic_base_url: Some(base.to_string()),
        openai_base_url: Some(base.to_string()),
    }
}

fn assert_no_key(check: &KeyCheck) {
    let text = format!("{check:?}");
    assert!(!text.contains(KEY), "key in result: {text}");
    assert!(
        !text.contains("FAKE-0123"),
        "key fragment in result: {text}"
    );
    if let KeyCheck::Invalid(r) | KeyCheck::Unavailable(r) = check {
        assert!(!r.contains("0123456789abcdef"), "{r}");
    }
}

const PROVIDERS: [ProviderKind; 2] = [ProviderKind::Anthropic, ProviderKind::OpenAi];

async fn check(provider: ProviderKind, status: u16) -> (KeyCheck, Vec<Seen>) {
    let f = fake(status).await;
    let got = validate_key(provider, KEY, &eps(&f.base)).await;
    assert_no_key(&got);
    let seen = f.seen.lock().unwrap().clone();
    (got, seen)
}

#[tokio::test]
async fn ok_is_valid() {
    for p in PROVIDERS {
        let (got, seen) = check(p, 200).await;
        assert_eq!(got, KeyCheck::Valid, "{p:?}");
        assert_eq!(seen.len(), 1, "{p:?}: exactly one request");
    }
}

#[tokio::test]
async fn unauthorized_is_invalid() {
    for p in PROVIDERS {
        let (got, seen) = check(p, 401).await;
        assert!(matches!(got, KeyCheck::Invalid(_)), "{p:?}: {got:?}");
        assert_eq!(seen.len(), 1, "{p:?}: no retry of a rejected key");
    }
}

#[tokio::test]
async fn forbidden_is_invalid() {
    for p in PROVIDERS {
        let (got, _) = check(p, 403).await;
        assert!(matches!(got, KeyCheck::Invalid(_)), "{p:?}: {got:?}");
    }
}

#[tokio::test]
async fn rate_limited_is_valid() {
    for p in PROVIDERS {
        let (got, _) = check(p, 429).await;
        assert_eq!(got, KeyCheck::Valid, "{p:?}");
    }
}

#[tokio::test]
async fn server_error_is_unavailable() {
    for p in PROVIDERS {
        for status in [500, 502, 503] {
            let (got, _) = check(p, status).await;
            assert!(
                matches!(got, KeyCheck::Unavailable(_)),
                "{p:?} {status}: {got:?}"
            );
        }
    }
}

#[tokio::test]
async fn unreachable_provider_is_unavailable() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    for p in PROVIDERS {
        let got = validate_key(p, KEY, &eps(&format!("http://{addr}"))).await;
        assert!(matches!(got, KeyCheck::Unavailable(_)), "{p:?}: {got:?}");
        assert_no_key(&got);
    }
}

#[tokio::test]
async fn anthropic_request_uses_x_api_key_and_version() {
    let (_, seen) = check(ProviderKind::Anthropic, 200).await;
    let r = &seen[0];
    assert_eq!(r.method, "GET");
    assert_eq!(r.path, "/v1/models");
    assert_eq!(r.header("x-api-key"), Some(KEY));
    assert_eq!(r.header("anthropic-version"), Some(ANTHROPIC_VERSION));
    assert_eq!(r.header("authorization"), None, "no bearer for Anthropic");
}

#[tokio::test]
async fn openai_request_uses_bearer() {
    let (_, seen) = check(ProviderKind::OpenAi, 200).await;
    let r = &seen[0];
    assert_eq!(r.method, "GET");
    assert_eq!(r.path, "/v1/models");
    assert_eq!(
        r.header("authorization").map(str::to_owned),
        Some(format!("Bearer {KEY}"))
    );
    assert_eq!(r.header("x-api-key"), None, "no x-api-key for OpenAI");
}

#[tokio::test]
async fn each_provider_uses_its_own_endpoint() {
    let a = fake(200).await;
    let o = fake(200).await;
    let endpoints = KeyCheckEndpoints {
        anthropic_base_url: Some(a.base.clone()),
        openai_base_url: Some(o.base.clone()),
    };
    assert_eq!(
        validate_key(ProviderKind::Anthropic, KEY, &endpoints).await,
        KeyCheck::Valid
    );
    assert_eq!(a.seen.lock().unwrap().len(), 1);
    assert_eq!(o.seen.lock().unwrap().len(), 0);
    assert_eq!(
        validate_key(ProviderKind::OpenAi, KEY, &endpoints).await,
        KeyCheck::Valid
    );
    assert_eq!(a.seen.lock().unwrap().len(), 1);
    assert_eq!(o.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn empty_key_is_invalid_without_calling_the_provider() {
    for p in PROVIDERS {
        let f = fake(200).await;
        let got = validate_key(p, "", &eps(&f.base)).await;
        assert!(matches!(got, KeyCheck::Invalid(_)), "{p:?}: {got:?}");
        assert!(f.seen.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn bedrock_is_not_a_tenant_key_provider() {
    let f = fake(200).await;
    let got = validate_key(ProviderKind::Bedrock, KEY, &eps(&f.base)).await;
    assert!(matches!(got, KeyCheck::Invalid(_)), "{got:?}");
    assert_no_key(&got);
    assert!(f.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn default_endpoints_are_unset() {
    let d = KeyCheckEndpoints::default();
    assert_eq!(d.anthropic_base_url, None);
    assert_eq!(d.openai_base_url, None);
}
