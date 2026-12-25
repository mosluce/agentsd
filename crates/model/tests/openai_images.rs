//! OpenAI Images client against a local fake server (image-generation tasks
//! 3.1 / 3.2; spec image-generation "生圖的拒答與錯誤", model-provider
//! "模型憑證不離開平台" scenario "生圖錯誤不洩漏 Key").

mod common;

use std::time::{Duration, Instant};

use agents_model::{
    ImageError, ImageRequest, ImageUsage, InputImageBytes, OpenAiImages, ProviderError, RetryPolicy,
};
use common::{Captured, MockResponse, MockServer};
use serde_json::{Value, json};

const KEY: &str = "sk-test-FAKE-images-0123456789abcdef";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake-png-bytes\x00\xff";

fn fast_policy() -> RetryPolicy {
    RetryPolicy::deterministic(2, Duration::from_millis(1), Duration::from_millis(5))
}

fn client(server: &MockServer) -> OpenAiImages {
    OpenAiImages::new(KEY.into(), reqwest::Client::new())
        .with_base_url(format!("{}/", server.base))
        .with_retry_policy(fast_policy())
        .with_timeout(Duration::from_secs(20))
}

fn request() -> ImageRequest {
    ImageRequest {
        model: "gpt-image-2.6".into(),
        prompt: "a red bicycle".into(),
        size: Some("1024x1024".into()),
        quality: Some("high".into()),
    }
}

fn b64(data: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn ok_response(usage: Value) -> MockResponse {
    MockResponse {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: json!({
            "created": 1_700_000_000,
            "data": [{"b64_json": b64(PNG), "revised_prompt": "a shiny red bicycle"}],
            "usage": usage,
        })
        .to_string(),
    }
}

fn basic_usage() -> Value {
    json!({
        "input_tokens": 1100,
        "output_tokens": 4000,
        "total_tokens": 5100,
        "input_tokens_details": {"text_tokens": 100, "image_tokens": 1000}
    })
}

fn openai_error(status: u16, code: Option<&str>, ty: &str, message: &str) -> MockResponse {
    MockResponse {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: json!({"error": {"message": message, "type": ty, "param": null, "code": code}})
            .to_string(),
    }
}

/// A multipart part: (name, filename, content-type, body).
type MultipartPart = (String, Option<String>, Option<String>, Vec<u8>);

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Minimal multipart/form-data parser for assertions.
fn parse_multipart(req: &Captured) -> Vec<MultipartPart> {
    let ct = req.header("content-type").expect("content-type");
    assert!(ct.starts_with("multipart/form-data"), "{ct}");
    let boundary = ct.split("boundary=").nth(1).unwrap().trim_matches('"');
    let delim = format!("--{boundary}").into_bytes();
    let body = &req.raw_body;
    let mut parts = Vec::new();
    let mut pos = find(body, &delim, 0).unwrap() + delim.len();
    loop {
        if body[pos..].starts_with(b"--") {
            break;
        }
        pos += 2; // CRLF after the delimiter
        let head_end = find(body, b"\r\n\r\n", pos).unwrap();
        let head = String::from_utf8_lossy(&body[pos..head_end]).to_string();
        let next = find(body, &delim, head_end).unwrap();
        let content = body[head_end + 4..next - 2].to_vec();
        let mut name = String::new();
        let mut filename = None;
        let mut ctype = None;
        for line in head.split("\r\n") {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("content-disposition") {
                for attr in line.split(';').map(str::trim) {
                    if let Some(v) = attr.strip_prefix("name=") {
                        name = v.trim_matches('"').to_string();
                    } else if let Some(v) = attr.strip_prefix("filename=") {
                        filename = Some(v.trim_matches('"').to_string());
                    }
                }
            } else if lower.starts_with("content-type") {
                ctype = Some(line.split(':').nth(1).unwrap().trim().to_string());
            }
        }
        parts.push((name, filename, ctype, content));
        pos = next + delim.len();
    }
    parts
}

#[tokio::test]
async fn generate_sends_json_and_parses_image_and_usage() {
    let server = MockServer::start(vec![ok_response(basic_usage())]).await;
    let out = client(&server).generate(&request()).await;
    let img = out.result.unwrap();
    assert_eq!(img.png, PNG);
    assert_eq!(img.revised_prompt.as_deref(), Some("a shiny red bicycle"));
    assert_eq!(
        out.usage,
        vec![ImageUsage {
            text_input_tokens: 100,
            image_input_tokens: 1000,
            cached_text_input_tokens: 0,
            cached_image_input_tokens: 0,
            output_tokens: 4000,
        }]
    );

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/v1/images/generations");
    assert_eq!(r.header("authorization"), Some(&*format!("Bearer {KEY}")));
    assert!(
        r.header("content-type")
            .unwrap()
            .starts_with("application/json")
    );
    assert_eq!(
        r.json(),
        json!({
            "model": "gpt-image-2.6",
            "prompt": "a red bicycle",
            "n": 1,
            "size": "1024x1024",
            "quality": "high",
            "output_format": "png",
        })
    );
}

#[tokio::test]
async fn generate_omits_unset_size_and_quality() {
    let server = MockServer::start(vec![ok_response(basic_usage())]).await;
    let req = ImageRequest {
        size: None,
        quality: None,
        ..request()
    };
    client(&server).generate(&req).await.result.unwrap();
    let body = server.requests()[0].json();
    assert!(body.get("size").is_none(), "{body}");
    assert!(body.get("quality").is_none(), "{body}");
    assert_eq!(body["n"], 1);
}

#[tokio::test]
async fn edit_sends_multipart_with_one_part_per_image() {
    let server = MockServer::start(vec![ok_response(basic_usage())]).await;
    let images = vec![
        InputImageBytes {
            file_name: "a.png".into(),
            mime_type: "image/png".into(),
            bytes: b"png-one\x00\x01".to_vec(),
        },
        InputImageBytes {
            file_name: "b.jpg".into(),
            mime_type: "image/jpeg".into(),
            bytes: b"jpeg-two".to_vec(),
        },
    ];
    let out = client(&server).edit(&request(), &images).await;
    assert_eq!(out.result.unwrap().png, PNG);
    assert_eq!(out.usage.len(), 1);

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.path, "/v1/images/edits");
    assert_eq!(r.header("authorization"), Some(&*format!("Bearer {KEY}")));
    let parts = parse_multipart(r);
    let text = |n: &str| {
        parts
            .iter()
            .find(|p| p.0 == n)
            .map(|p| String::from_utf8(p.3.clone()).unwrap())
    };
    assert_eq!(text("model").as_deref(), Some("gpt-image-2.6"));
    assert_eq!(text("prompt").as_deref(), Some("a red bicycle"));
    assert_eq!(text("n").as_deref(), Some("1"));
    assert_eq!(text("size").as_deref(), Some("1024x1024"));
    assert_eq!(text("quality").as_deref(), Some("high"));
    let imgs: Vec<_> = parts.iter().filter(|p| p.0 == "image[]").collect();
    assert_eq!(imgs.len(), 2);
    assert_eq!(imgs[0].1.as_deref(), Some("a.png"));
    assert_eq!(imgs[0].2.as_deref(), Some("image/png"));
    assert_eq!(imgs[0].3, b"png-one\x00\x01");
    assert_eq!(imgs[1].1.as_deref(), Some("b.jpg"));
    assert_eq!(imgs[1].2.as_deref(), Some("image/jpeg"));
    assert_eq!(imgs[1].3, b"jpeg-two");
}

#[tokio::test]
async fn usage_with_cached_details() {
    let usage = json!({
        "input_tokens": 1300,
        "output_tokens": 2000,
        "input_tokens_details": {
            "text_tokens": 300,
            "image_tokens": 1000,
            "cached_tokens": 900,
            "cached_tokens_details": {"text_tokens": 100, "image_tokens": 800}
        }
    });
    let server = MockServer::start(vec![ok_response(usage)]).await;
    let out = client(&server).generate(&request()).await;
    out.result.unwrap();
    assert_eq!(
        out.usage,
        vec![ImageUsage {
            text_input_tokens: 300,
            image_input_tokens: 1000,
            cached_text_input_tokens: 100,
            cached_image_input_tokens: 800,
            output_tokens: 2000,
        }]
    );
}

#[tokio::test]
async fn usage_without_details_counts_all_input_as_text() {
    let server = MockServer::start(vec![ok_response(
        json!({"input_tokens": 42, "output_tokens": 7}),
    )])
    .await;
    let out = client(&server).generate(&request()).await;
    out.result.unwrap();
    assert_eq!(
        out.usage,
        vec![ImageUsage {
            text_input_tokens: 42,
            output_tokens: 7,
            ..ImageUsage::default()
        }]
    );
}

#[tokio::test]
async fn unauthorized_is_auth_without_retry() {
    let server = MockServer::start(vec![openai_error(
        401,
        Some("invalid_api_key"),
        "invalid_request_error",
        "Incorrect API key provided",
    )])
    .await;
    let out = client(&server).generate(&request()).await;
    assert!(
        matches!(
            out.result,
            Err(ImageError::Provider(ProviderError::Auth(_)))
        ),
        "{:?}",
        out.result
    );
    assert_eq!(server.requests().len(), 1);
    assert!(out.usage.is_empty());
}

#[tokio::test]
async fn payment_required_and_insufficient_quota_are_quota_exhausted() {
    let server = MockServer::start(vec![
        openai_error(402, None, "billing_error", "Payment required"),
        openai_error(
            429,
            Some("insufficient_quota"),
            "insufficient_quota",
            "You exceeded your current quota, please check your plan and billing details.",
        ),
    ])
    .await;
    let c = client(&server);
    let a = c.generate(&request()).await;
    assert!(
        matches!(
            a.result,
            Err(ImageError::Provider(ProviderError::QuotaExhausted(_)))
        ),
        "{:?}",
        a.result
    );
    let b = c.generate(&request()).await;
    assert!(
        matches!(
            b.result,
            Err(ImageError::Provider(ProviderError::QuotaExhausted(_)))
        ),
        "{:?}",
        b.result
    );
    // Neither was retried.
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn rate_limit_then_success_honours_retry_after_ms() {
    let server = MockServer::start(vec![
        openai_error(
            429,
            Some("rate_limit_exceeded"),
            "requests",
            "Rate limit reached",
        )
        .header("retry-after-ms", "300"),
        ok_response(basic_usage()),
    ])
    .await;
    let started = Instant::now();
    let out = client(&server).generate(&request()).await;
    let elapsed = started.elapsed();
    assert_eq!(out.result.unwrap().png, PNG);
    assert_eq!(server.requests().len(), 2);
    // The policy alone would wait at most 5 ms.
    assert!(elapsed >= Duration::from_millis(300), "{elapsed:?}");
    assert_eq!(out.usage.len(), 1);
}

#[tokio::test]
async fn server_errors_exhaust_retries_as_transient() {
    let max = fast_policy().max_retries as usize;
    let responses = (0..=max)
        .map(|_| openai_error(500, Some("server_error"), "server_error", "boom"))
        .collect();
    let server = MockServer::start(responses).await;
    let out = client(&server).generate(&request()).await;
    assert!(
        matches!(
            out.result,
            Err(ImageError::Provider(ProviderError::Transient { .. }))
        ),
        "{:?}",
        out.result
    );
    assert_eq!(server.requests().len(), max + 1);
    assert!(out.usage.is_empty());
}

#[tokio::test]
async fn moderation_block_is_refused_without_retry() {
    let server = MockServer::start(vec![
        openai_error(
            400,
            Some("moderation_blocked"),
            "image_generation_user_error",
            "Your request was rejected by the safety system.",
        ),
        ok_response(basic_usage()),
    ])
    .await;
    let out = client(&server)
        .edit(
            &request(),
            &[InputImageBytes {
                file_name: "a.png".into(),
                mime_type: "image/png".into(),
                bytes: vec![1, 2, 3],
            }],
        )
        .await;
    match out.result {
        Err(ImageError::Refused(m)) => assert!(m.contains("moderation_blocked"), "{m}"),
        other => panic!("expected Refused, got {other:?}"),
    }
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn plain_invalid_request_is_not_a_refusal() {
    let server = MockServer::start(vec![openai_error(
        400,
        Some("invalid_value"),
        "invalid_request_error",
        "Invalid size '7x7'.",
    )])
    .await;
    let out = client(&server).generate(&request()).await;
    assert!(
        matches!(
            out.result,
            Err(ImageError::Provider(ProviderError::InvalidRequest(_)))
        ),
        "{:?}",
        out.result
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn whole_call_is_bounded_by_timeout() {
    let app = axum::Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_secs(30)).await;
        "late"
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let timeout = Duration::from_millis(300);
    let c = OpenAiImages::new(KEY.into(), reqwest::Client::new())
        .with_base_url(format!("http://{addr}"))
        .with_retry_policy(fast_policy())
        .with_timeout(timeout);
    let started = Instant::now();
    let out = c.generate(&request()).await;
    assert_eq!(out.result, Err(ImageError::Timeout(timeout)));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn timeout_also_bounds_retry_waits() {
    // A long retry-after must not stretch the call past the timeout.
    let server = MockServer::start(vec![
        openai_error(429, Some("rate_limit_exceeded"), "requests", "slow down")
            .header("retry-after", "30"),
    ])
    .await;
    let timeout = Duration::from_millis(300);
    let started = Instant::now();
    let out = client(&server)
        .with_timeout(timeout)
        .generate(&request())
        .await;
    assert_eq!(out.result, Err(ImageError::Timeout(timeout)));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn error_body_echoing_the_key_is_masked() {
    let echo = format!("Incorrect API key provided: {KEY}. You can find your API key at ...");
    let server = MockServer::start(vec![
        openai_error(401, Some("invalid_api_key"), "invalid_request_error", &echo),
        openai_error(
            400,
            Some("moderation_blocked"),
            "image_generation_user_error",
            &format!("blocked for key {KEY}"),
        ),
        MockResponse {
            status: 503,
            headers: vec![],
            body: format!("upstream error for {KEY}"),
        },
    ])
    .await;
    let c = client(&server).with_retry_policy(RetryPolicy::none());
    for _ in 0..3 {
        let out = c.generate(&request()).await;
        let err = out.result.unwrap_err();
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains(KEY), "{shown}");
        assert!(shown.contains("[REDACTED]"), "{shown}");
    }
    // Debug of the client never shows the key either.
    assert!(!format!("{c:?}").contains(KEY));
}

#[tokio::test]
async fn image_calls_are_send() {
    fn assert_send<T: Send>(_: &T) {}
    let server = MockServer::start(vec![ok_response(basic_usage())]).await;
    let c = client(&server);
    let req = request();
    let fut = c.generate(&req);
    assert_send(&fut);
    fut.await.result.unwrap();
    let fut = c.edit(&req, &[]);
    assert_send(&fut);
}
