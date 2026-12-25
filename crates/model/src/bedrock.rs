//! Claude in Amazon Bedrock provider.
//!
//! Endpoint `https://bedrock-mantle.{region}.api.aws/anthropic/v1/messages`
//! serves the first-party Messages API shape with standard SSE. Requests are
//! authenticated with SigV4 (service `bedrock-mantle`, credentials from the
//! standard AWS chain) or with a Bedrock bearer token sent in `x-api-key`
//! (source: platform.claude.com, "Claude in Amazon Bedrock", read
//! 2026-11-01).

use std::fmt;
use std::time::SystemTime;

use async_trait::async_trait;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
use aws_sigv4::sign::v4;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};

use crate::http_client::{Transport, beta_header_value, build_http_client, create_with_retry};
use crate::secret::Secret;
use crate::{
    ANTHROPIC_VERSION, CreateOutcome, MessagesRequest, ModelProvider, ProviderError, ProviderKind,
    RetryPolicy,
};

/// SigV4 signing service name of the Bedrock Messages endpoint.
pub const BEDROCK_SIGNING_SERVICE: &str = "bedrock-mantle";

/// Default base URL (without `/v1/messages`) for a region.
pub fn bedrock_default_base_url(region: &str) -> String {
    format!("https://bedrock-mantle.{region}.api.aws/anthropic")
}

/// How Bedrock requests are authenticated.
#[derive(Clone)]
pub enum BedrockAuth {
    /// SigV4 with credentials from an AWS credentials provider (usually the
    /// standard chain: env, profile, SSO, container / instance role).
    Sigv4(SharedCredentialsProvider),
    /// Bedrock bearer token (e.g. `AWS_BEARER_TOKEN_BEDROCK`), sent as
    /// `x-api-key`.
    Bearer(String),
}

impl fmt::Debug for BedrockAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sigv4(_) => f.write_str("Sigv4(..)"),
            Self::Bearer(_) => f.write_str("Bearer([REDACTED])"),
        }
    }
}

enum Auth {
    Sigv4(SharedCredentialsProvider),
    Bearer(Secret),
}

/// Calls the Bedrock Messages endpoint of one region.
pub struct BedrockProvider {
    region: String,
    base_url: String,
    auth: Auth,
    retry: RetryPolicy,
    http: reqwest::Client,
}

impl fmt::Debug for BedrockProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let auth = match &self.auth {
            Auth::Sigv4(_) => "sigv4",
            Auth::Bearer(_) => "bearer([REDACTED])",
        };
        f.debug_struct("BedrockProvider")
            .field("region", &self.region)
            .field("base_url", &self.base_url)
            .field("auth", &auth)
            .field("retry", &self.retry)
            .finish()
    }
}

impl BedrockProvider {
    pub fn new(region: impl Into<String>, auth: BedrockAuth) -> Self {
        let region = region.into();
        Self {
            base_url: bedrock_default_base_url(&region),
            region,
            auth: match auth {
                BedrockAuth::Sigv4(p) => Auth::Sigv4(p),
                BedrockAuth::Bearer(t) => Auth::Bearer(Secret::new(t)),
            },
            retry: RetryPolicy::default(),
            http: build_http_client(),
        }
    }

    /// SigV4 with credentials resolved through the standard AWS chain.
    /// Credentials are resolved lazily per request; call
    /// [`Self::check_credentials`] at startup to fail fast.
    pub async fn sigv4_from_env(region: impl Into<String>) -> Result<Self, ProviderError> {
        let region = region.into();
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region.clone()))
            .load()
            .await;
        let creds = config.credentials_provider().ok_or_else(|| {
            ProviderError::Auth("no AWS credentials provider is configured".into())
        })?;
        Ok(Self::new(region, BedrockAuth::Sigv4(creds)))
    }

    /// Bearer-token authentication.
    pub fn bearer(region: impl Into<String>, token: String) -> Self {
        Self::new(region, BedrockAuth::Bearer(token))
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

    pub fn region(&self) -> &str {
        &self.region
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Verifies credentials can be obtained (SigV4) or are non-empty
    /// (bearer), without calling the model. The error names what is missing
    /// and never contains credential values.
    pub async fn check_credentials(&self) -> Result<(), ProviderError> {
        match &self.auth {
            Auth::Sigv4(p) => p
                .provide_credentials()
                .await
                .map(|_| ())
                .map_err(credentials_error),
            Auth::Bearer(t) if t.expose().trim().is_empty() => {
                Err(ProviderError::Auth("Bedrock bearer token is empty".into()))
            }
            Auth::Bearer(_) => Ok(()),
        }
    }
}

fn credentials_error(e: CredentialsError) -> ProviderError {
    match e {
        CredentialsError::ProviderTimedOut(_) => {
            ProviderError::transient(format!("resolving AWS credentials timed out: {e}"))
        }
        other => ProviderError::Auth(format!("cannot resolve AWS credentials: {other}")),
    }
}

#[async_trait]
impl Transport for BedrockProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Bedrock
    }

    fn url(&self) -> String {
        format!("{}/v1/messages", self.base_url)
    }

    async fn headers(
        &self,
        url: &str,
        body: &[u8],
        beta: Option<&str>,
    ) -> Result<(HeaderMap, Vec<String>), ProviderError> {
        let mut h = HeaderMap::new();
        let mut attempt_secrets = Vec::new();
        h.insert(
            "anthropic-version",
            HeaderValue::from_static(ANTHROPIC_VERSION),
        );
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(beta) = beta {
            h.insert("anthropic-beta", beta_header_value(beta)?);
        }
        match &self.auth {
            Auth::Bearer(token) => {
                let mut v = HeaderValue::from_str(token.expose()).map_err(|_| {
                    ProviderError::Auth("Bedrock bearer token contains invalid characters".into())
                })?;
                v.set_sensitive(true);
                h.insert("x-api-key", v);
            }
            Auth::Sigv4(provider) => {
                let creds = provider
                    .provide_credentials()
                    .await
                    .map_err(credentials_error)?;
                // The resolved credentials may rotate between attempts;
                // scrub exactly the ones used for this attempt.
                attempt_secrets.push(creds.secret_access_key().to_string());
                if let Some(token) = creds.session_token() {
                    attempt_secrets.push(token.to_string());
                }
                let identity = creds.into();
                let params = v4::SigningParams::builder()
                    .identity(&identity)
                    .region(&self.region)
                    .name(BEDROCK_SIGNING_SERVICE)
                    .time(SystemTime::now())
                    .settings(SigningSettings::default())
                    .build()
                    .map_err(|e| ProviderError::Other(format!("SigV4 parameters: {e}")))?
                    .into();
                let mut signed_headers = vec![
                    ("content-type", "application/json"),
                    ("anthropic-version", ANTHROPIC_VERSION),
                ];
                if let Some(beta) = beta {
                    signed_headers.push(("anthropic-beta", beta));
                }
                let signable = SignableRequest::new(
                    "POST",
                    url,
                    signed_headers.into_iter(),
                    SignableBody::Bytes(body),
                )
                .map_err(|e| ProviderError::Other(format!("SigV4 request: {e}")))?;
                let (instructions, _signature) = sign(signable, &params)
                    .map_err(|e| ProviderError::Other(format!("SigV4 signing failed: {e}")))?
                    .into_parts();
                let (headers, _params) = instructions.into_parts();
                for header in headers {
                    let name = HeaderName::from_bytes(header.name().as_bytes())
                        .map_err(|e| ProviderError::Other(format!("SigV4 header: {e}")))?;
                    let mut value = HeaderValue::from_str(header.value())
                        .map_err(|e| ProviderError::Other(format!("SigV4 header: {e}")))?;
                    if header.sensitive() || name == "authorization" {
                        value.set_sensitive(true);
                    }
                    h.insert(name, value);
                }
            }
        }
        Ok((h, attempt_secrets))
    }

    fn secrets(&self) -> Vec<String> {
        match &self.auth {
            Auth::Bearer(t) => vec![t.expose().to_string()],
            // SigV4 credentials are resolved per attempt and returned by
            // `headers` for scrubbing.
            Auth::Sigv4(_) => Vec::new(),
        }
    }
}

#[async_trait]
impl ModelProvider for BedrockProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Bedrock
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        create_with_retry(&self.http, self, &self.retry, req).await
    }
}
