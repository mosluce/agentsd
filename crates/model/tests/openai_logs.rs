//! OpenAI provider logs never contain the API key, and the retry is logged
//! (tenant-byok-providers tasks 2.2/2.3; spec model-provider "模型憑證不離開
//! 平台", "暫時性錯誤重試").
//!
//! This lives in its own test binary on purpose: it captures logs with a
//! thread-scoped subscriber (`tracing::subscriber::set_default`). When other
//! tests run in parallel in the same process without a subscriber, tracing's
//! process-wide per-callsite interest cache can record the retry warning's
//! callsite as "never" and the captured logs miss it. Keep exactly one
//! log-capturing test per binary.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_model::{MessagesRequest, ModelProvider, OpenAiProvider, RetryPolicy};
use common::{MockResponse, MockServer};
use serde_json::json;

const KEY: &str = "sk-test-FAKE-0123456789abcdef";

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

fn openai_error(status: u16, code: &str, ty: &str, message: &str) -> MockResponse {
    MockResponse {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: json!({"error": {"message": message, "type": ty, "param": null, "code": code}})
            .to_string(),
    }
}

#[tokio::test]
async fn logs_contain_no_key() {
    let buf = Buf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(subscriber);
    // Belt and braces: re-evaluate any callsite interest cached before the
    // scoped subscriber existed.
    tracing::callsite::rebuild_interest_cache();
    let server = MockServer::start(vec![
        openai_error(
            429,
            "rate_limit_exceeded",
            "requests",
            &format!("key {KEY} is rate limited"),
        ),
        openai_error(
            401,
            "invalid_api_key",
            "invalid_request_error",
            &format!("Incorrect API key provided: {KEY}"),
        ),
    ])
    .await;
    let provider = OpenAiProvider::new(KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(RetryPolicy::deterministic(
            3,
            Duration::from_millis(1),
            Duration::from_millis(5),
        ));
    let request = MessagesRequest::new("gpt-6.1-sol")
        .system(vec![json!({"type": "text", "text": "You are an agent."})])
        .messages(vec![json!({"role": "user", "content": "hi"})])
        .tools(vec![json!({"type": "bash_20250124", "name": "bash"})]);
    assert!(provider.create(&request).await.result.is_err());
    let logs = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("retrying"), "{logs}");
    assert!(!logs.contains(KEY), "key in logs: {logs}");
}
