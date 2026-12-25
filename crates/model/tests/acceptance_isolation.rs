//! Acceptance (round 2): concurrent calls on one provider stay isolated,
//! SigV4 credentials are resolved per attempt (rotation), credential
//! resolution failures are classified without leaking, and a stream that
//! stays open after `message_stop` still completes (tasks 3.3, 3.4, 3.5).

mod acceptance_util;
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use acceptance_util::{fast_policy, message_end, message_start, ok_text, request, sse, text_block};
use agents_model::{
    AnthropicProvider, BedrockAuth, BedrockProvider, MessagesRequest, ModelProvider, ProviderError,
};
use aws_credential_types::Credentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider, future};
use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::response::Response;
use common::{MockResponse, MockServer};
use serde_json::{Value, json};

/// Serves `router` on a random local port and returns its base URL.
async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

/// Echo server: answers each request with the text of its first user
/// message, after a delay derived from that text so responses interleave.
async fn echo_server() -> String {
    async fn handle(body: Bytes) -> Response {
        let v: Value = serde_json::from_slice(&body).unwrap();
        let text = v["messages"][0]["content"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let n: u64 = text.trim_start_matches("req-").parse::<u64>().unwrap_or(0);
        // Later-numbered requests answer first.
        tokio::time::sleep(Duration::from_millis(5 * (20 - n.min(20)))).await;
        let body = {
            let mut ev = vec![message_start(
                &format!("msg_{n}"),
                "claude-opus-5-5",
                json!({"input_tokens": 100 + n, "output_tokens": 1}),
            )];
            ev.extend(text_block(0, &format!("echo {text}")));
            ev.extend(message_end("end_turn", json!({"output_tokens": 10 + n})));
            sse(&ev)
        };
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from(body))
            .unwrap()
    }
    serve(axum::Router::new().fallback(axum::routing::post(handle))).await
}

/// Many concurrent calls through one shared provider each get their own
/// response and their own usage (no cross-talk between streams).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_calls_on_one_provider_are_isolated() {
    let base = echo_server().await;
    let providers: Vec<Arc<dyn ModelProvider>> = vec![
        Arc::new(
            AnthropicProvider::new("sk-ant-isolation-key-000000".into())
                .with_base_url(&base)
                .with_retry_policy(fast_policy(0)),
        ),
        Arc::new(
            BedrockProvider::bearer("us-east-1", "bedrock-isolation-token-0000".into())
                .with_base_url(&base)
                .with_retry_policy(fast_policy(0)),
        ),
    ];
    for p in providers {
        let mut tasks = Vec::new();
        for n in 0..16u64 {
            let p = p.clone();
            tasks.push(tokio::spawn(async move {
                let req = MessagesRequest::new("claude-opus-5-5")
                    .messages(vec![json!({"role": "user", "content": format!("req-{n}")})]);
                (n, p.create(&req).await)
            }));
        }
        for t in tasks {
            let (n, out) = t.await.unwrap();
            let r = out.result.expect("call succeeds");
            assert_eq!(r.text(), format!("echo req-{n}"));
            assert_eq!(r.id, format!("msg_{n}"));
            assert_eq!(r.usage.input_tokens, 100 + n);
            assert_eq!(r.usage.output_tokens, 10 + n);
            assert_eq!(out.attempts, vec![r.usage]);
        }
    }
}

/// Credentials provider that hands out a new key pair on every call.
#[derive(Debug, Default)]
struct Rotating {
    calls: AtomicUsize,
}

fn rotated(n: usize) -> (String, String) {
    (
        format!("AKIAROTATE{n:010}"),
        format!("rotating-secret-{n}-wJalrXUtnFEMIK7MDENG"),
    )
}

impl ProvideCredentials for Rotating {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let (ak, sk) = rotated(n);
        future::ProvideCredentials::ready(Ok(Credentials::new(ak, sk, None, None, "rotating")))
    }
}

/// Every attempt is signed with the credentials current at that attempt, and
/// the per-attempt secrets echoed by the provider are scrubbed from the
/// final error.
#[tokio::test]
async fn sigv4_credentials_are_resolved_per_attempt_and_scrubbed() {
    let (_, sk0) = rotated(0);
    let (_, sk1) = rotated(1);
    let (_, sk2) = rotated(2);
    let server = MockServer::start(vec![
        MockResponse::error(529, "overloaded_error", &format!("echo {sk0}")),
        MockResponse::error(529, "overloaded_error", &format!("echo {sk1}")),
        MockResponse::error(529, "overloaded_error", &format!("echo {sk2}")),
    ])
    .await;
    let rotating = Arc::new(Rotating::default());
    let p = BedrockProvider::new(
        "eu-central-1",
        BedrockAuth::Sigv4(SharedCredentialsProvider::new(SharedRotating(
            rotating.clone(),
        ))),
    )
    .with_base_url(&server.base)
    .with_retry_policy(fast_policy(2));
    let out = p.create(&request()).await;
    let err = out.result.unwrap_err();
    assert!(err.is_transient(), "{err:?}");
    let text = format!("{err} | {err:?}");
    for s in [&sk0, &sk1, &sk2] {
        assert!(!text.contains(s.as_str()), "rotated secret leaked: {text}");
    }

    let reqs = server.requests();
    assert_eq!(reqs.len(), 3);
    for (i, r) in reqs.iter().enumerate() {
        let (ak, _) = rotated(i);
        let auth = r.header("authorization").expect("signed");
        assert!(
            auth.contains(&format!("Credential={ak}/")),
            "attempt {i} not signed with rotated key: {auth}"
        );
        assert!(
            auth.contains("/eu-central-1/bedrock-mantle/aws4_request"),
            "scope: {auth}"
        );
        assert!(r.header("x-api-key").is_none());
    }
    assert_eq!(rotating.calls.load(Ordering::SeqCst), 3);
}

#[derive(Debug)]
struct SharedRotating(Arc<Rotating>);

impl ProvideCredentials for SharedRotating {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        self.0.provide_credentials()
    }
}

/// Credentials provider that always fails.
#[derive(Debug, Default)]
struct Failing {
    calls: AtomicUsize,
}

impl ProvideCredentials for Failing {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        self.calls.fetch_add(1, Ordering::SeqCst);
        future::ProvideCredentials::ready(Err(CredentialsError::not_loaded(
            "no credentials in the chain",
        )))
    }
}

#[derive(Debug)]
struct SharedFailing(Arc<Failing>);

impl ProvideCredentials for SharedFailing {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        self.0.provide_credentials()
    }
}

/// Missing AWS credentials: Auth error, no HTTP request is sent, no retry,
/// and the startup check reports it too.
#[tokio::test]
async fn missing_aws_credentials_is_auth_without_request_or_retry() {
    let server = MockServer::start(vec![MockResponse::sse(ok_text("ok", 1, 1))]).await;
    let failing = Arc::new(Failing::default());
    let p = BedrockProvider::new(
        "us-east-1",
        BedrockAuth::Sigv4(SharedCredentialsProvider::new(SharedFailing(
            failing.clone(),
        ))),
    )
    .with_base_url(&server.base)
    .with_retry_policy(fast_policy(3));

    let out = p.create(&request()).await;
    assert!(
        matches!(out.result, Err(ProviderError::Auth(_))),
        "{:?}",
        out.result
    );
    assert!(out.attempts.is_empty());
    assert!(
        server.requests().is_empty(),
        "no request without credentials"
    );
    assert_eq!(
        failing.calls.load(Ordering::SeqCst),
        1,
        "Auth is not retried"
    );

    assert!(matches!(
        p.check_credentials().await,
        Err(ProviderError::Auth(_))
    ));
}

/// The startup check succeeds for usable credentials and does not call the
/// model.
#[tokio::test]
async fn check_credentials_ok_without_calling_the_model() {
    let server = MockServer::start(vec![]).await;
    let sigv4 = BedrockProvider::new(
        "us-east-1",
        BedrockAuth::Sigv4(SharedCredentialsProvider::new(Credentials::new(
            "AKIACHECK000000001",
            "check-secret-0000000000000000",
            None,
            None,
            "static",
        ))),
    )
    .with_base_url(&server.base);
    sigv4.check_credentials().await.unwrap();
    let bearer = BedrockProvider::bearer("us-east-1", "bedrock-token-check-000000".into())
        .with_base_url(&server.base);
    bearer.check_credentials().await.unwrap();
    assert!(server.requests().is_empty());
}

/// A provider (or proxy) that keeps the connection open after
/// `message_stop` must not make the call hang until the idle timeout.
#[tokio::test]
async fn completes_at_message_stop_even_if_connection_stays_open() {
    async fn handle() -> Response {
        let body = ok_text("done", 3, 4);
        let stream = futures::stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from(body))])
            .chain(futures::stream::pending());
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream))
            .unwrap()
    }
    use futures::StreamExt;
    let base = serve(axum::Router::new().fallback(axum::routing::post(handle))).await;
    let p = AnthropicProvider::new("sk-ant-hang-key-0000000000".into())
        .with_base_url(&base)
        .with_retry_policy(fast_policy(0));
    let out = tokio::time::timeout(Duration::from_secs(10), p.create(&request()))
        .await
        .expect("create returned at message_stop");
    let r = out.result.unwrap();
    assert_eq!(r.text(), "done");
    assert_eq!(r.usage.output_tokens, 4);
}

/// Events are delivered in small chunks with pauses (a real stream); the
/// assembled response is the same as when delivered at once.
#[tokio::test]
async fn slowly_chunked_stream_is_assembled() {
    async fn handle() -> Response {
        let body = ok_text("分段傳輸的回覆 🙂 ok", 7, 8).into_bytes();
        let chunks: Vec<Result<Bytes, std::io::Error>> = body
            .chunks(3)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        let stream = futures::stream::iter(chunks).then(|c| async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            c
        });
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream))
            .unwrap()
    }
    use futures::StreamExt;
    let base = serve(axum::Router::new().fallback(axum::routing::post(handle))).await;
    let p = AnthropicProvider::new("sk-ant-chunk-key-0000000000".into())
        .with_base_url(&base)
        .with_retry_policy(fast_policy(0));
    let r = p.create(&request()).await.result.unwrap();
    assert_eq!(r.text(), "分段傳輸的回覆 🙂 ok");
    assert_eq!(r.usage.input_tokens, 7);
    assert_eq!(r.usage.output_tokens, 8);
}
