//! The provider abstraction the agent loop talks to.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{MessagesRequest, MessagesResponse, ProviderError, Usage};

/// Which platform-level provider serves model calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// Anthropic API (`api.anthropic.com`, API key).
    Anthropic,
    /// Claude in Amazon Bedrock (`bedrock-mantle.{region}.api.aws`).
    Bedrock,
    /// OpenAI API (`api.openai.com`, API key, Responses API).
    #[serde(rename = "openai")]
    OpenAi,
}

impl ProviderKind {
    /// Stable lowercase name (`anthropic` / `bedrock` / `openai`), e.g. for
    /// metering and the price table.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Bedrock => "bedrock",
            Self::OpenAi => "openai",
        }
    }

    /// The model family this provider serves.
    pub fn family(self) -> crate::ModelFamily {
        match self {
            Self::Anthropic | Self::Bedrock => crate::ModelFamily::Claude,
            Self::OpenAi => crate::ModelFamily::OpenAi,
        }
    }
}

/// Result of [`ModelProvider::create`].
#[derive(Debug, Clone, PartialEq)]
pub struct CreateOutcome {
    /// The final response, or the error after retries were exhausted / a
    /// non-retryable error occurred.
    pub result: Result<MessagesResponse, ProviderError>,
    /// One entry per HTTP attempt that reported usage, in order — including
    /// attempts that failed mid-stream and were retried. On success the last
    /// entry equals `result.usage`. The caller meters every entry.
    pub attempts: Vec<Usage>,
}

/// Sends one Messages request and returns one complete response.
///
/// Implementations stream the request, assemble the response, and retry
/// transient failures according to their [`crate::RetryPolicy`]. Dropping the
/// returned future cancels the in-flight HTTP request.
#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    async fn create(&self, req: &MessagesRequest) -> CreateOutcome;
}
