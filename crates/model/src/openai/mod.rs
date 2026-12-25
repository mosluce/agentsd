//! OpenAI provider (tenant-byok-providers design D1, D2, D8, D9).
//!
//! Speaks the OpenAI Responses API (`POST {base_url}/v1/responses`,
//! `store: false`, `stream: true`, no `previous_response_id`) while the rest
//! of the platform keeps using Anthropic-shaped [`MessagesRequest`] /
//! [`MessagesResponse`] values: the request is converted on the way out and
//! the streamed events are assembled back into Anthropic-shaped content
//! blocks and a [`crate::StopReason`].
//!
//! - [`convert`]: request conversion (D1, D2, D5).
//! - [`sse`]: stream assembly, usage (D8) and error classification (D9).
//! - The HTTP attempt, retries (429 / 5xx / broken connections, honouring
//!   `retry-after` / `retry-after-ms`) and secret scrubbing are shared with
//!   the Claude providers (`http_client::create_with_retry`).
//!
//! Authentication is `Authorization: Bearer <key>` (developers.openai.com,
//! API reference "Create a model response", read 2026-11-04).

mod convert;
pub mod images;
mod sse;

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::Value;

use crate::http_client::{StreamAssembler, Transport, build_http_client, create_with_retry};
use crate::secret::Secret;
use crate::{
    CreateOutcome, MessagesRequest, ModelProvider, ProviderError, ProviderKind, RetryPolicy,
};

pub use convert::{openai_tool_definition, openai_wire_body};
pub use sse::{ResponsesAccumulator, parse_responses_stream};

pub const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com";

/// Content block type the provider stores an OpenAI `reasoning` output item
/// under (`{"type": "openai_reasoning", "item": {...}}`), so it can be sent
/// back unchanged on the next OpenAI call and dropped for Claude (D5).
pub const OPENAI_REASONING_BLOCK: &str = "openai_reasoning";

/// Calls `POST {base_url}/v1/responses` with an API key.
pub struct OpenAiProvider {
    api_key: Secret,
    base_url: String,
    retry: RetryPolicy,
    http: reqwest::Client,
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("api_key", &self.api_key)
            .field("base_url", &self.base_url)
            .field("retry", &self.retry)
            .finish()
    }
}

impl OpenAiProvider {
    pub fn new(api_key: String) -> Self {
        Self::with_http(api_key, build_http_client())
    }

    /// Like [`OpenAiProvider::new`] but sharing an existing connection pool
    /// (per-tenant providers are built per run, design D3).
    pub fn with_http(api_key: String, http: reqwest::Client) -> Self {
        Self {
            api_key: Secret::new(api_key),
            base_url: OPENAI_DEFAULT_BASE_URL.to_string(),
            retry: RetryPolicy::default(),
            http,
        }
    }

    /// Overrides the base URL (without `/v1/responses`), e.g. for tests.
    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

#[async_trait]
impl Transport for OpenAiProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAi
    }

    fn url(&self) -> String {
        format!("{}/v1/responses", self.base_url)
    }

    async fn headers(
        &self,
        _url: &str,
        _body: &[u8],
        _beta: Option<&str>,
    ) -> Result<(HeaderMap, Vec<String>), ProviderError> {
        let mut h = HeaderMap::new();
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", self.api_key.expose()))
            .map_err(|_| ProviderError::Auth("API key contains invalid characters".into()))?;
        auth.set_sensitive(true);
        h.insert(AUTHORIZATION, auth);
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        Ok((h, Vec::new()))
    }

    fn secrets(&self) -> Vec<String> {
        vec![self.api_key.expose().to_string()]
    }

    fn body(&self, req: &MessagesRequest) -> Result<Value, ProviderError> {
        convert::request_body(req)
    }

    fn assembler(&self) -> Box<dyn StreamAssembler> {
        Box::new(ResponsesAccumulator::new())
    }

    fn http_error(&self, status: u16, text: &str, retry_after: Option<Duration>) -> ProviderError {
        let (code, ty, message) = sse::parse_openai_error(text);
        sse::classify_openai(
            Some(status),
            code.as_deref(),
            ty.as_deref(),
            &message,
            retry_after,
        )
    }
}

#[async_trait]
impl ModelProvider for OpenAiProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAi
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        create_with_retry(&self.http, self, &self.retry, req).await
    }
}
