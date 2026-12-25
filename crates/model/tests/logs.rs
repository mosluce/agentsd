//! Provider logs never contain credentials (task 3.4; spec "模型憑證不離開平台").

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_model::{
    AnthropicProvider, BedrockProvider, MessagesRequest, ModelProvider, RetryPolicy,
};
use common::{MockResponse, MockServer, fixture};
use serde_json::json;

const API_KEY: &str = "sk-ant-api03-LOGSECRET-0123456789";
const BEARER: &str = "bedrock-LOGSECRET-token-ABCDEFGH";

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

#[tokio::test]
async fn retry_and_failure_logs_contain_no_credentials() {
    let buf = Buf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(subscriber);

    let server = MockServer::start(vec![
        MockResponse::error(
            429,
            "rate_limit_error",
            &format!("key {API_KEY} is rate limited"),
        ),
        MockResponse::sse(fixture("text.sse")),
        MockResponse::error(401, "authentication_error", &format!("bad token {BEARER}")),
    ])
    .await;
    let policy = RetryPolicy::deterministic(3, Duration::from_millis(1), Duration::from_millis(1));
    let req = MessagesRequest::new("claude-opus-5-5")
        .messages(vec![json!({"role": "user", "content": "hi"})]);

    let a = AnthropicProvider::new(API_KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(policy.clone());
    assert!(a.create(&req).await.result.is_ok());
    let b = BedrockProvider::bearer("us-east-1", BEARER.into())
        .with_base_url(&server.base)
        .with_retry_policy(policy);
    assert!(b.create(&req).await.result.is_err());

    let logs = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("retrying"),
        "expected a retry log line: {logs}"
    );
    assert!(
        logs.contains("model call failed"),
        "expected a failure log line: {logs}"
    );
    assert!(!logs.contains(API_KEY), "API key in logs: {logs}");
    assert!(!logs.contains(BEARER), "bearer token in logs: {logs}");
}
