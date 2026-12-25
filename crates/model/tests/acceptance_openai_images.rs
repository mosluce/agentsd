//! Blind acceptance tests for the OpenAI Images client (image-generation;
//! model-provider "模型憑證不離開平台"; usage-metering "平台生圖").
//!
//! Derived from the specs and the public `agents_model` image API only. A
//! local axum fake (tests/common) plays the OpenAI Images API.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use agents_model::{
    ImageError, ImageRequest, InputImageBytes, OpenAiImages, ProviderError, RetryPolicy,
};
use axum::http::StatusCode;
use common::{MockResponse, MockServer};
use serde_json::json;

const KEY: &str = "sk-proj-FAKE-IMAGE-KEY-abcdef0123456789";
const MODEL: &str = "gpt-image-2.6";
/// 1x1 PNG.
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn ok(text: u64, image: u64, output: u64) -> MockResponse {
    MockResponse {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: json!({
            "created": 1_700_000_000,
            "data": [{"b64_json": PNG_B64, "revised_prompt": "a mug"}],
            "usage": {
                "input_tokens": text + image,
                "input_tokens_details": {"text_tokens": text, "image_tokens": image},
                "output_tokens": output,
                "total_tokens": text + image + output
            }
        })
        .to_string(),
    }
}

fn oa_error(status: u16, code: &str, typ: &str, message: &str) -> MockResponse {
    MockResponse {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: json!({"error": {"message": message, "type": typ, "param": null, "code": code}})
            .to_string(),
    }
}

fn client(server: &MockServer) -> OpenAiImages {
    OpenAiImages::new(KEY.into(), reqwest::Client::new())
        .with_base_url(server.base.clone())
        .with_retry_policy(RetryPolicy::deterministic(
            3,
            Duration::from_millis(1),
            Duration::from_millis(5),
        ))
}

fn req(size: Option<&str>, quality: Option<&str>) -> ImageRequest {
    ImageRequest {
        model: MODEL.into(),
        prompt: "white-background coffee mug".into(),
        size: size.map(Into::into),
        quality: quality.map(Into::into),
    }
}

fn find_sub(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[tokio::test]
async fn generate_posts_json_to_generations_with_bearer_key() {
    let server = MockServer::start(vec![ok(12, 0, 4000)]).await;
    let out = client(&server)
        .generate(&req(Some("1024x1024"), Some("high")))
        .await;
    let img = out.result.expect("image");
    assert!(img.png.starts_with(b"\x89PNG\r\n\x1a\n"), "decoded PNG");
    assert_eq!(img.revised_prompt.as_deref(), Some("a mug"));
    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/v1/images/generations");
    assert_eq!(
        reqs[0].header("authorization"),
        Some(format!("Bearer {KEY}").as_str())
    );
    let body = reqs[0].json();
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["prompt"], "white-background coffee mug");
    assert_eq!(body["size"], "1024x1024");
    assert_eq!(body["quality"], "high");
    assert_eq!(out.usage.len(), 1);
    assert_eq!(out.usage[0].text_input_tokens, 12);
    assert_eq!(out.usage[0].image_input_tokens, 0);
    assert_eq!(out.usage[0].output_tokens, 4000);
}

#[tokio::test]
async fn generate_omits_unset_size_and_quality() {
    let server = MockServer::start(vec![ok(12, 0, 4000)]).await;
    let out = client(&server).generate(&req(None, None)).await;
    assert!(out.result.is_ok());
    let body = server.requests()[0].json();
    assert!(body.get("size").is_none(), "{body}");
    assert!(body.get("quality").is_none(), "{body}");
}

#[tokio::test]
async fn edit_posts_multipart_with_every_input_image() {
    let server = MockServer::start(vec![ok(50, 1000, 4000)]).await;
    let a = InputImageBytes {
        file_name: "photo.png".into(),
        mime_type: "image/png".into(),
        bytes: b"\x89PNG\r\n\x1a\nFIRST-IMAGE-BYTES".to_vec(),
    };
    let b = InputImageBytes {
        file_name: "logo.jpg".into(),
        mime_type: "image/jpeg".into(),
        bytes: b"\xff\xd8\xffSECOND-IMAGE-BYTES".to_vec(),
    };
    let out = client(&server).edit(&req(None, None), &[a, b]).await;
    assert!(out.result.is_ok(), "{:?}", out.result);
    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1/images/edits");
    assert!(
        reqs[0]
            .header("content-type")
            .unwrap_or_default()
            .starts_with("multipart/form-data"),
        "{:?}",
        reqs[0].header("content-type")
    );
    let raw = &reqs[0].raw_body;
    assert!(find_sub(raw, b"FIRST-IMAGE-BYTES"));
    assert!(find_sub(raw, b"SECOND-IMAGE-BYTES"));
    assert!(find_sub(raw, b"white-background coffee mug"));
    assert!(find_sub(raw, MODEL.as_bytes()));
    // Usage of the spec's edit example.
    assert_eq!(out.usage.len(), 1);
    assert_eq!(out.usage[0].text_input_tokens, 50);
    assert_eq!(out.usage[0].image_input_tokens, 1000);
    assert_eq!(out.usage[0].output_tokens, 4000);
}

#[tokio::test]
async fn content_policy_rejection_is_refused_and_not_retried() {
    let server = MockServer::start(vec![
        oa_error(
            400,
            "moderation_blocked",
            "image_generation_user_error",
            "Your request was rejected as a result of our safety system.",
        ),
        ok(1, 0, 1),
    ])
    .await;
    let out = client(&server).generate(&req(None, None)).await;
    assert!(
        matches!(out.result, Err(ImageError::Refused(_))),
        "{:?}",
        out.result
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn transient_errors_are_retried_then_succeed() {
    let server = MockServer::start(vec![
        oa_error(503, "server_overloaded", "server_error", "overloaded"),
        oa_error(500, "server_error", "server_error", "boom"),
        ok(10, 0, 100),
    ])
    .await;
    let out = client(&server).generate(&req(None, None)).await;
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert_eq!(server.requests().len(), 3);
    assert_eq!(
        out.usage.len(),
        1,
        "only the successful attempt reported usage"
    );
}

#[tokio::test]
async fn overload_until_retries_exhausted_is_transient() {
    let server = MockServer::start(
        (0..10)
            .map(|_| oa_error(503, "server_overloaded", "server_error", "overloaded"))
            .collect(),
    )
    .await;
    let out = client(&server).generate(&req(None, None)).await;
    match out.result {
        Err(ImageError::Provider(ProviderError::Transient { .. })) => {}
        other => panic!("expected transient provider error, got {other:?}"),
    }
    assert_eq!(server.requests().len(), 4, "1 + max_retries attempts");
}

#[tokio::test]
async fn rate_limit_429_is_retried() {
    let server = MockServer::start(vec![
        oa_error(429, "rate_limit_exceeded", "requests", "Rate limit reached")
            .header("retry-after-ms", "1"),
        ok(10, 0, 100),
    ])
    .await;
    let out = client(&server).generate(&req(None, None)).await;
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn auth_failure_is_not_retried() {
    let server = MockServer::start(vec![
        oa_error(
            401,
            "invalid_api_key",
            "invalid_request_error",
            "Incorrect API key",
        ),
        ok(1, 0, 1),
    ])
    .await;
    let out = client(&server).generate(&req(None, None)).await;
    assert!(
        matches!(
            out.result,
            Err(ImageError::Provider(ProviderError::Auth(_)))
        ),
        "{:?}",
        out.result
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn insufficient_quota_is_quota_exhausted_not_retried() {
    let server = MockServer::start(vec![
        oa_error(
            429,
            "insufficient_quota",
            "insufficient_quota",
            "You exceeded your current quota",
        ),
        ok(1, 0, 1),
    ])
    .await;
    let out = client(&server).generate(&req(None, None)).await;
    assert!(
        matches!(
            out.result,
            Err(ImageError::Provider(ProviderError::QuotaExhausted(_)))
        ),
        "{:?}",
        out.result
    );
    assert_eq!(server.requests().len(), 1);
}

/// Scenario 生圖錯誤不洩漏 Key.
#[tokio::test]
async fn errors_echoing_the_key_are_scrubbed() {
    let cases = vec![
        oa_error(
            401,
            "invalid_api_key",
            "invalid_request_error",
            &format!("Incorrect API key provided: {KEY}"),
        ),
        oa_error(
            400,
            "invalid_value",
            "invalid_request_error",
            &format!("bad request for key {KEY}"),
        ),
        oa_error(
            400,
            "moderation_blocked",
            "image_generation_user_error",
            &format!("rejected ({KEY})"),
        ),
        oa_error(
            429,
            "insufficient_quota",
            "insufficient_quota",
            &format!("quota for {KEY}"),
        ),
    ];
    for case in cases {
        let server = MockServer::start(vec![case.clone()]).await;
        let out = client(&server).generate(&req(None, None)).await;
        let err = out.result.expect_err("error");
        let text = format!("{err} {err:?}");
        assert!(!text.contains(KEY), "key leaked: {text}");
        assert!(!text.contains("FAKE-IMAGE-KEY"), "key leaked: {text}");
    }
    // Transient errors after retries, too.
    let server = MockServer::start(
        (0..4)
            .map(|_| oa_error(503, "x", "server_error", &format!("overloaded {KEY}")))
            .collect(),
    )
    .await;
    let err = client(&server)
        .generate(&req(None, None))
        .await
        .result
        .expect_err("error");
    let text = format!("{err} {err:?}");
    assert!(!text.contains(KEY), "key leaked: {text}");
}

#[tokio::test]
async fn debug_of_client_does_not_print_key() {
    // OpenAiImages may not implement Debug; the outcome must not carry the
    // key anywhere either.
    let server = MockServer::start(vec![ok(1, 0, 1)]).await;
    let out = client(&server).generate(&req(None, None)).await;
    let text = format!("{:?} {:?}", out.result, out.usage);
    assert!(!text.contains(KEY));
}

/// 單次生圖 MUST 有時間上限 (whole request including retries).
#[tokio::test]
async fn slow_request_times_out() {
    let app = axum::Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_secs(30)).await;
        (StatusCode::OK, "{}")
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let c = OpenAiImages::new(KEY.into(), reqwest::Client::new())
        .with_base_url(format!("http://{addr}"))
        .with_timeout(Duration::from_millis(800));
    let started = Instant::now();
    let out = c.generate(&req(None, None)).await;
    assert!(started.elapsed() < Duration::from_secs(10), "bounded");
    assert!(
        matches!(out.result, Err(ImageError::Timeout(_))),
        "{:?}",
        out.result
    );
}

#[tokio::test]
async fn timeout_bounds_retries_too() {
    // Every attempt is fast but transient with a long retry-after: the whole
    // call must still end within the configured timeout.
    let server = MockServer::start(
        (0..10)
            .map(|_| oa_error(503, "x", "server_error", "overloaded").header("retry-after", "20"))
            .collect(),
    )
    .await;
    let c = OpenAiImages::new(KEY.into(), reqwest::Client::new())
        .with_base_url(server.base.clone())
        .with_timeout(Duration::from_secs(1));
    let started = Instant::now();
    let out = c.generate(&req(None, None)).await;
    assert!(started.elapsed() < Duration::from_secs(10), "bounded");
    assert!(out.result.is_err());
}

#[tokio::test]
async fn shares_connection_pool_across_clients() {
    // Two clients built from one reqwest::Client with different keys use
    // their own key each (tenant isolation at the client level).
    let server = MockServer::start(vec![ok(1, 0, 1), ok(1, 0, 1)]).await;
    let http = reqwest::Client::new();
    let a = OpenAiImages::new("sk-A-key-0000000000000000".into(), http.clone())
        .with_base_url(server.base.clone());
    let b = OpenAiImages::new("sk-B-key-1111111111111111".into(), http)
        .with_base_url(server.base.clone());
    let a = Arc::new(a);
    let r = req(None, None);
    let (ra, rb) = tokio::join!(a.generate(&r), b.generate(&r));
    assert!(ra.result.is_ok() && rb.result.is_ok());
    let auths: Vec<String> = server
        .requests()
        .iter()
        .map(|r| r.header("authorization").unwrap_or_default().to_owned())
        .collect();
    assert!(auths.contains(&"Bearer sk-A-key-0000000000000000".to_owned()));
    assert!(auths.contains(&"Bearer sk-B-key-1111111111111111".to_owned()));
}
