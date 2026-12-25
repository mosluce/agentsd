//! Shared HTTP machinery: one streamed model call with retries. The Claude
//! providers only differ in URL and authentication headers ([`Transport`]);
//! the OpenAI provider also overrides the request body, the stream
//! assembler and the error classification, and reuses the retry loop,
//! `retry-after` handling and secret scrubbing.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::Value;

use crate::error::{classify, parse_error_body, parse_retry_after};
use crate::sse::{MessageAccumulator, SseDecoder, SseEvent};
use crate::{
    CreateOutcome, MessagesRequest, MessagesResponse, ProviderError, ProviderKind, RetryPolicy,
    Usage, wire_body,
};

/// How long a stream may stay silent before it is treated as broken. The
/// API sends `ping` events while the model is working.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Authentication and URL of one provider.
#[async_trait]
pub(crate) trait Transport: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn url(&self) -> String;
    /// All headers for one attempt with this body (built per attempt so that
    /// SigV4 timestamps and refreshed credentials are current), plus the
    /// secret values resolved for this attempt (e.g. the AWS secret access
    /// key and session token) that must be scrubbed from its errors.
    /// `beta` is the `anthropic-beta` value the request needs
    /// ([`MessagesRequest::anthropic_beta`]: context editing and/or
    /// compaction, context-editing D2 / conversation-compaction D5); the
    /// Claude providers send it, the OpenAI provider never gets one.
    async fn headers(
        &self,
        url: &str,
        body: &[u8],
        beta: Option<&str>,
    ) -> Result<(HeaderMap, Vec<String>), ProviderError>;
    /// Static secret values to scrub from any provider-supplied error text.
    fn secrets(&self) -> Vec<String>;

    /// The JSON request body (the Claude Messages body by default).
    fn body(&self, req: &MessagesRequest) -> Result<Value, ProviderError> {
        wire_body(self.kind(), req)
    }

    /// A fresh assembler for one attempt's event stream (the Claude
    /// Messages assembler by default).
    fn assembler(&self) -> Box<dyn StreamAssembler> {
        Box::new(MessageAccumulator::new())
    }

    /// Classifies a non-2xx response. `text` is the body, already scrubbed
    /// of secrets; `retry_after` comes from `retry-after(-ms)`.
    fn http_error(&self, status: u16, text: &str, retry_after: Option<Duration>) -> ProviderError {
        let (error_type, message) = parse_error_body(text);
        classify(Some(status), error_type.as_deref(), &message, retry_after)
    }
}

/// The `anthropic-beta` header value for `beta` (a comma-joined list of
/// platform constants, so always valid ASCII).
pub(crate) fn beta_header_value(beta: &str) -> Result<HeaderValue, ProviderError> {
    HeaderValue::from_str(beta)
        .map_err(|_| ProviderError::Other(format!("invalid anthropic-beta value: {beta}")))
}

/// Turns one attempt's SSE events into a [`MessagesResponse`].
pub(crate) trait StreamAssembler: Send {
    /// Applies one event; an error event becomes a classified error.
    fn apply_event(&mut self, ev: &SseEvent) -> Result<(), ProviderError>;
    /// Whether the terminal event was received (later events are ignored).
    fn is_complete(&self) -> bool;
    /// Usage reported so far, if any.
    fn usage(&self) -> Option<Usage>;
    /// The complete response; a transient error when the stream ended
    /// before its terminal event.
    fn finish(self: Box<Self>) -> Result<MessagesResponse, ProviderError>;
}

impl StreamAssembler for MessageAccumulator {
    fn apply_event(&mut self, ev: &SseEvent) -> Result<(), ProviderError> {
        MessageAccumulator::apply_event(self, ev)
    }

    fn is_complete(&self) -> bool {
        MessageAccumulator::is_complete(self)
    }

    fn usage(&self) -> Option<Usage> {
        MessageAccumulator::usage(self)
    }

    fn finish(self: Box<Self>) -> Result<MessagesResponse, ProviderError> {
        MessageAccumulator::finish(*self)
    }
}

/// A new HTTP client configured like the providers' own (connect timeout,
/// no overall timeout: streams may run long). Build one and hand it to
/// every provider built per run ([`crate::AnthropicProvider::with_http`],
/// [`crate::OpenAiProvider::with_http`]) so they share one connection pool.
pub fn shared_http_client() -> reqwest::Client {
    build_http_client()
}

pub(crate) fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Runs a model call with retries.
pub(crate) async fn create_with_retry(
    http: &reqwest::Client,
    transport: &dyn Transport,
    policy: &RetryPolicy,
    req: &MessagesRequest,
) -> CreateOutcome {
    let kind = transport.kind();
    let body = match transport.body(req).and_then(|v| {
        serde_json::to_vec(&v)
            .map_err(|e| ProviderError::InvalidRequest(format!("cannot serialize request: {e}")))
    }) {
        Ok(b) => Bytes::from(b),
        Err(e) => {
            return CreateOutcome {
                result: Err(e),
                attempts: Vec::new(),
            };
        }
    };
    let url = transport.url();
    let beta = match kind {
        ProviderKind::OpenAi => None,
        _ => req.anthropic_beta(),
    };
    let secrets_owned = transport.secrets();
    let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();

    let mut attempts = Vec::new();
    let mut retry = 0u32;
    loop {
        let (result, usage) = attempt(
            http,
            transport,
            &url,
            body.clone(),
            beta.as_deref(),
            &secrets,
        )
        .await;
        if let Some(u) = usage {
            attempts.push(u);
        }
        let err = match result {
            Ok(resp) => {
                return CreateOutcome {
                    result: Ok(resp),
                    attempts,
                };
            }
            Err(e) => e.scrubbed(&secrets),
        };
        let retry_after = match &err {
            ProviderError::Transient { retry_after, .. } if retry < policy.max_retries => {
                *retry_after
            }
            _ => {
                tracing::warn!(provider = kind.as_str(), attempt = retry + 1, error = %err, "model call failed");
                return CreateOutcome {
                    result: Err(err),
                    attempts,
                };
            }
        };
        let delay = policy.delay(retry, retry_after);
        tracing::warn!(
            provider = kind.as_str(),
            attempt = retry + 1,
            delay_ms = delay.as_millis() as u64,
            error = %err,
            "transient model call failure; retrying"
        );
        tokio::time::sleep(delay).await;
        retry += 1;
    }
}

/// One HTTP attempt: the result and the usage it reported, if any. Errors
/// are scrubbed of the static secrets and of those resolved for this attempt.
async fn attempt(
    http: &reqwest::Client,
    transport: &dyn Transport,
    url: &str,
    body: Bytes,
    beta: Option<&str>,
    secrets: &[&str],
) -> (Result<MessagesResponse, ProviderError>, Option<Usage>) {
    let (headers, attempt_secrets) = match transport.headers(url, &body, beta).await {
        Ok(h) => h,
        Err(e) => return (Err(e.scrubbed(secrets)), None),
    };
    let mut all_secrets: Vec<&str> = secrets.to_vec();
    all_secrets.extend(attempt_secrets.iter().map(String::as_str));
    let (result, usage) = send_and_read(http, transport, url, headers, body, &all_secrets).await;
    (result.map_err(|e| e.scrubbed(&all_secrets)), usage)
}

/// Sends one request and reads the streamed response.
async fn send_and_read(
    http: &reqwest::Client,
    transport: &dyn Transport,
    url: &str,
    headers: HeaderMap,
    body: Bytes,
    secrets: &[&str],
) -> (Result<MessagesResponse, ProviderError>, Option<Usage>) {
    let resp = match http.post(url).headers(headers).body(body).send().await {
        Ok(r) => r,
        Err(e) if e.is_builder() => {
            return (
                Err(ProviderError::Other(format!("cannot build request: {e}"))),
                None,
            );
        }
        Err(e) => {
            return (
                Err(ProviderError::transient(format!("request failed: {e}"))),
                None,
            );
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let retry_after = parse_retry_after(resp.headers());
        let text = resp.text().await.unwrap_or_default();
        let text = crate::secret::scrub(&text, secrets);
        return (
            Err(transport.http_error(status.as_u16(), &text, retry_after)),
            None,
        );
    }

    let mut decoder = SseDecoder::new();
    let mut acc = transport.assembler();
    let mut stream = resp.bytes_stream();
    loop {
        let next = match tokio::time::timeout(STREAM_IDLE_TIMEOUT, stream.next()).await {
            Ok(n) => n,
            Err(_) => {
                return (
                    Err(ProviderError::transient("stream idle timeout")),
                    acc.usage(),
                );
            }
        };
        let (events, end) = match next {
            Some(Ok(chunk)) => (decoder.push(&chunk), false),
            Some(Err(e)) => {
                return (
                    Err(ProviderError::transient(format!("stream interrupted: {e}"))),
                    acc.usage(),
                );
            }
            None => (decoder.finish().into_iter().collect(), true),
        };
        for ev in &events {
            // Anything after the terminal event (message_stop /
            // response.completed, even in the same chunk) is ignored so a
            // completed response is never turned into an error.
            if acc.is_complete() {
                break;
            }
            if let Err(e) = acc.apply_event(ev) {
                return (Err(e), acc.usage());
            }
        }
        // Stop at message_stop or at the end of the body; anything after
        // message_stop is ignored.
        if end || acc.is_complete() {
            break;
        }
    }
    let usage = acc.usage();
    (acc.finish(), usage)
}
