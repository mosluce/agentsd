//! Model API client used by the platform's agent tool loop.
//!
//! One Messages implementation serves two Claude providers: the Anthropic
//! API (API key) and Claude in Amazon Bedrock (SigV4 or bearer token), which
//! exposes the same request/response shape. The OpenAI provider speaks the
//! Responses API and converts to and from the same Anthropic-shaped
//! request and response types (tenant-byok-providers design D1). See
//! `openspec/changes/agent-tool-loop/design.md` (D2, D3) and
//! `docs/model-provider.md`.
//!
//! The provider only does "send one Messages request, return one complete
//! response": requests are always streamed (`stream: true`) and the SSE
//! events are assembled back into a [`MessagesResponse`]. Transient failures
//! are retried inside the provider ([`RetryPolicy`]); every HTTP attempt that
//! reported usage is returned in [`CreateOutcome::attempts`] so the caller
//! can meter it.

mod anthropic;
mod bedrock;
pub mod catalog;
mod error;
mod http_client;
mod keys;
mod openai;
mod provider;
mod provider_set;
mod request;
mod response;
mod retry;
mod secret;
pub mod sse;

pub use anthropic::{ANTHROPIC_DEFAULT_BASE_URL, AnthropicProvider};
pub use bedrock::{
    BEDROCK_SIGNING_SERVICE, BedrockAuth, BedrockProvider, bedrock_default_base_url,
};
pub use catalog::{
    KNOWN_MODELS, MODELS, ModelFamily, ModelInfo, UnknownModel, family_models, model_family,
    model_info, provider_model_id, resolve_model, supports_adaptive_thinking, supports_image_input,
};
pub use error::ProviderError;
pub use http_client::shared_http_client;
pub use keys::{KeyCheck, KeyCheckEndpoints, validate_key};
pub use openai::images::{
    GeneratedImage, ImageError, ImageOutcome, ImageRequest, ImageUsage, InputImageBytes,
    OpenAiImages,
};
pub use openai::{
    OPENAI_DEFAULT_BASE_URL, OPENAI_REASONING_BLOCK, OpenAiProvider, ResponsesAccumulator,
    openai_tool_definition, openai_wire_body, parse_responses_stream,
};
pub use provider::{CreateOutcome, ModelProvider, ProviderKind};
pub use provider_set::ProviderSet;
pub use request::{
    ANTHROPIC_VERSION, COMPACTION_BETA, COMPACTION_BLOCK, CONTEXT_MANAGEMENT_BETA, Compaction,
    ContextEditing, DEFAULT_MAX_TOKENS, MessagesRequest, PLATFORM_IMAGE_BLOCK, is_compaction_block,
    wire_body,
};
pub use response::{AppliedEdit, MessagesResponse, StopReason, Usage};
pub use retry::RetryPolicy;
