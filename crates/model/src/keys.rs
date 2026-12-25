//! Validation of API keys a tenant registers (tenant-byok-providers design
//! D6): `GET {base_url}/v1/models` against the key's provider.
//!
//! | Response                         | Result                    |
//! |----------------------------------|---------------------------|
//! | 2xx                              | [`KeyCheck::Valid`]       |
//! | 429 (authenticated, rate-limited)| [`KeyCheck::Valid`]       |
//! | 401 / 403                        | [`KeyCheck::Invalid`]     |
//! | other status, timeout, connection error | [`KeyCheck::Unavailable`] |
//!
//! Redirects are not followed (the key header must not be forwarded to
//! another host). Reasons are fixed texts plus the HTTP status, scrubbed of
//! the key as defense in depth; they never quote the response body.

use std::time::Duration;

use reqwest::header::{AUTHORIZATION, HeaderValue};

use crate::ProviderKind;
use crate::anthropic::ANTHROPIC_DEFAULT_BASE_URL;
use crate::openai::OPENAI_DEFAULT_BASE_URL;
use crate::request::ANTHROPIC_VERSION;
use crate::secret::{Secret, scrub};

/// Result of [`validate_key`]. Reasons are short diagnostic texts that never
/// contain the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyCheck {
    /// The provider accepted the key (also when it rate-limited the check:
    /// a 429 means the key authenticated).
    Valid,
    /// The provider rejected the key (401 / 403).
    Invalid(String),
    /// The key could not be checked now (5xx, timeout, connection error).
    Unavailable(String),
}

/// Where [`validate_key`] sends its request; `None` fields use the
/// provider's public endpoint. Tests point these at a fake server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyCheckEndpoints {
    pub anthropic_base_url: Option<String>,
    pub openai_base_url: Option<String>,
}

const TIMEOUT: Duration = Duration::from_secs(10);

/// Checks `key` against `provider` (`Anthropic` or `OpenAi`; `Bedrock`
/// keys are not tenant keys and yield [`KeyCheck::Invalid`]). Times out
/// after 10 seconds.
pub async fn validate_key(
    provider: ProviderKind,
    key: &str,
    endpoints: &KeyCheckEndpoints,
) -> KeyCheck {
    check(provider, key, endpoints, TIMEOUT).await
}

async fn check(
    provider: ProviderKind,
    key: &str,
    endpoints: &KeyCheckEndpoints,
    timeout: Duration,
) -> KeyCheck {
    // Checked as given: the caller stores exactly what was validated.
    let key = Secret::new(key.to_string());
    let scrubbed = |text: String| scrub(&text, &[key.expose()]);
    if key.expose().is_empty() {
        return KeyCheck::Invalid("the key is empty".into());
    }

    let (base, name, value) = match provider {
        ProviderKind::Anthropic => (
            endpoints
                .anthropic_base_url
                .as_deref()
                .unwrap_or(ANTHROPIC_DEFAULT_BASE_URL),
            reqwest::header::HeaderName::from_static("x-api-key"),
            HeaderValue::from_str(key.expose()),
        ),
        ProviderKind::OpenAi => (
            endpoints
                .openai_base_url
                .as_deref()
                .unwrap_or(OPENAI_DEFAULT_BASE_URL),
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", key.expose())),
        ),
        ProviderKind::Bedrock => {
            return KeyCheck::Invalid("Bedrock credentials cannot be registered as a key".into());
        }
    };
    let Ok(mut value) = value else {
        return KeyCheck::Invalid("the key contains characters that are not allowed".into());
    };
    value.set_sensitive(true);

    let http = match reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(http) => http,
        Err(_) => return KeyCheck::Unavailable("could not start the key check".into()),
    };
    let url = format!("{}/v1/models", base.trim_end_matches('/'));
    let mut req = http.get(url).header(name, value);
    if provider == ProviderKind::Anthropic {
        req = req.header("anthropic-version", ANTHROPIC_VERSION);
    }

    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(e) if e.is_timeout() => {
            return KeyCheck::Unavailable(scrubbed(format!(
                "the provider did not answer within {} seconds",
                timeout.as_secs()
            )));
        }
        Err(_) => {
            return KeyCheck::Unavailable("could not connect to the provider".into());
        }
    };
    let status = resp.status().as_u16();
    // The body is not needed; drop it without reading.
    drop(resp);
    match status {
        200..=299 | 429 => KeyCheck::Valid,
        401 => KeyCheck::Invalid(scrubbed(format!(
            "the provider rejected the key (HTTP {status})"
        ))),
        403 => KeyCheck::Invalid(scrubbed(format!(
            "the key lacks permission to use the API (HTTP {status})"
        ))),
        500..=599 => KeyCheck::Unavailable(scrubbed(format!(
            "the provider is temporarily unavailable (HTTP {status})"
        ))),
        _ => KeyCheck::Unavailable(scrubbed(format!(
            "unexpected response from the provider (HTTP {status})"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(|| async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            "late"
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoints = KeyCheckEndpoints {
            openai_base_url: Some(format!("http://{addr}")),
            ..Default::default()
        };
        let got = check(
            ProviderKind::OpenAi,
            "sk-test-FAKE-0123456789abcdef",
            &endpoints,
            Duration::from_millis(300),
        )
        .await;
        match got {
            KeyCheck::Unavailable(reason) => {
                assert!(reason.contains("did not answer"), "{reason}");
                assert!(!reason.contains("sk-test-FAKE"), "{reason}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }
}
