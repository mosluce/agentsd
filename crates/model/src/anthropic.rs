//! Anthropic API provider (`x-api-key`).

use std::fmt;

use async_trait::async_trait;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};

use crate::http_client::{Transport, beta_header_value, build_http_client, create_with_retry};
use crate::secret::Secret;
use crate::{
    ANTHROPIC_VERSION, CreateOutcome, MessagesRequest, ModelProvider, ProviderError, ProviderKind,
    RetryPolicy,
};

pub const ANTHROPIC_DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Calls `POST {base_url}/v1/messages` with an API key.
pub struct AnthropicProvider {
    api_key: Secret,
    base_url: String,
    retry: RetryPolicy,
    http: reqwest::Client,
}

impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("api_key", &self.api_key)
            .field("base_url", &self.base_url)
            .field("retry", &self.retry)
            .finish()
    }
}

impl AnthropicProvider {
    pub fn new(api_key: String) -> Self {
        Self::with_http(api_key, build_http_client())
    }

    /// Like [`AnthropicProvider::new`] but sharing an existing connection
    /// pool (per-tenant providers are built per run, tenant-byok-providers
    /// design D3). See [`crate::shared_http_client`].
    pub fn with_http(api_key: String, http: reqwest::Client) -> Self {
        Self {
            api_key: Secret::new(api_key),
            base_url: ANTHROPIC_DEFAULT_BASE_URL.to_string(),
            retry: RetryPolicy::default(),
            http,
        }
    }

    /// Overrides the base URL (without `/v1/messages`), e.g. for tests.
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
impl Transport for AnthropicProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    fn url(&self) -> String {
        format!("{}/v1/messages", self.base_url)
    }

    async fn headers(
        &self,
        _url: &str,
        _body: &[u8],
        beta: Option<&str>,
    ) -> Result<(HeaderMap, Vec<String>), ProviderError> {
        let mut h = HeaderMap::new();
        let mut key = HeaderValue::from_str(self.api_key.expose())
            .map_err(|_| ProviderError::Auth("API key contains invalid characters".into()))?;
        key.set_sensitive(true);
        h.insert("x-api-key", key);
        h.insert(
            "anthropic-version",
            HeaderValue::from_static(ANTHROPIC_VERSION),
        );
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(beta) = beta {
            h.insert("anthropic-beta", beta_header_value(beta)?);
        }
        Ok((h, Vec::new()))
    }

    fn secrets(&self) -> Vec<String> {
        vec![self.api_key.expose().to_string()]
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        create_with_retry(&self.http, self, &self.retry, req).await
    }
}
