//! OpenAI Images API client (image-generation design D4).
//!
//! - `POST {base_url}/v1/images/generations` (JSON) when there are no input
//!   images, `POST {base_url}/v1/images/edits` (multipart, one `image[]` part
//!   per input image) otherwise. One image per request (`n = 1`), PNG output,
//!   `b64_json` response.
//! - Retries transient failures (429 / 5xx / broken connections, honouring
//!   `retry-after` / `retry-after-ms`) with the same [`RetryPolicy`] and the
//!   same classification as the chat providers; never retries other errors.
//! - Content-policy rejections become [`ImageError::Refused`].
//! - Every error message is scrubbed of the API key.

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use crate::error::{labelled, parse_retry_after};
use crate::secret::Secret;
use crate::{ProviderError, RetryPolicy};

use super::OPENAI_DEFAULT_BASE_URL;
use super::sse::{classify_openai, parse_openai_error};

/// One image request. `size` / `quality` are passed through as given (the
/// caller validates them against the model's supported values).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRequest {
    pub model: String,
    pub prompt: String,
    /// e.g. `auto`, `1024x1024`; `None` omits the field.
    pub size: Option<String>,
    /// e.g. `auto`, `low`, `medium`, `high`; `None` omits the field.
    pub quality: Option<String>,
}

/// An input image for an edit request.
#[derive(Clone, PartialEq, Eq)]
pub struct InputImageBytes {
    /// File name sent with the multipart part (e.g. `photo.png`).
    pub file_name: String,
    /// `image/png`, `image/jpeg` or `image/webp`.
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for InputImageBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputImageBytes")
            .field("file_name", &self.file_name)
            .field("mime_type", &self.mime_type)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// Token usage reported by the Images API, as reported (not yet mapped to
/// usage-record columns; see image-generation D7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageUsage {
    /// `usage.input_tokens_details.text_tokens` (includes cached ones).
    pub text_input_tokens: u64,
    /// `usage.input_tokens_details.image_tokens` (includes cached ones).
    pub image_input_tokens: u64,
    /// Cached text input tokens, when reported (else 0).
    pub cached_text_input_tokens: u64,
    /// Cached image input tokens, when reported (else 0).
    pub cached_image_input_tokens: u64,
    /// `usage.output_tokens` (image output).
    pub output_tokens: u64,
}

/// A generated image.
#[derive(Clone, PartialEq, Eq)]
pub struct GeneratedImage {
    /// Decoded PNG bytes.
    pub png: Vec<u8>,
    /// The revised prompt, when the API returns one.
    pub revised_prompt: Option<String>,
}

impl fmt::Debug for GeneratedImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeneratedImage")
            .field("png_len", &self.png.len())
            .field("revised_prompt", &self.revised_prompt)
            .finish()
    }
}

/// A failed image request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImageError {
    /// Rejected by the provider's content policy (no retry).
    #[error("image request refused by the provider's content policy: {0}")]
    Refused(String),
    /// The request did not finish within the client's timeout.
    #[error("image request timed out after {0:?}")]
    Timeout(Duration),
    /// Any other provider failure, classified like chat calls (`Auth`,
    /// `QuotaExhausted`, `Transient` after retries, `InvalidRequest`, ...).
    #[error(transparent)]
    Provider(#[from] ProviderError),
}

/// The outcome of one image request: the result plus the usage of every
/// attempt that reported usage (normally only the successful one).
#[derive(Debug, Clone)]
pub struct ImageOutcome {
    pub result: Result<GeneratedImage, ImageError>,
    pub usage: Vec<ImageUsage>,
}

/// Calls the OpenAI Images API with one API key.
pub struct OpenAiImages {
    api_key: Secret,
    base_url: String,
    retry: RetryPolicy,
    timeout: Duration,
    http: reqwest::Client,
}

impl fmt::Debug for OpenAiImages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiImages")
            .field("api_key", &self.api_key)
            .field("base_url", &self.base_url)
            .field("retry", &self.retry)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl OpenAiImages {
    /// A client for `api_key` sharing the `http` connection pool, with the
    /// default base URL, retry policy and a 180 s timeout per attempt.
    pub fn new(api_key: String, http: reqwest::Client) -> Self {
        Self {
            api_key: Secret::new(api_key),
            base_url: OPENAI_DEFAULT_BASE_URL.to_string(),
            retry: RetryPolicy::default(),
            timeout: Duration::from_secs(180),
            http,
        }
    }

    /// Overrides the base URL (without `/v1/...`), e.g. for tests.
    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Upper bound of one whole request including retries.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Text-to-image (`/v1/images/generations`).
    pub async fn generate(&self, req: &ImageRequest) -> ImageOutcome {
        let url = format!("{}/v1/images/generations", self.base_url);
        let mut body = serde_json::json!({
            "model": req.model,
            "prompt": req.prompt,
            "n": 1,
            "output_format": "png",
        });
        if let Some(size) = &req.size {
            body["size"] = Value::String(size.clone());
        }
        if let Some(quality) = &req.quality {
            body["quality"] = Value::String(quality.clone());
        }
        let body = match serde_json::to_vec(&body) {
            Ok(b) => Bytes::from(b),
            Err(e) => {
                return ImageOutcome {
                    result: Err(ProviderError::InvalidRequest(format!(
                        "cannot serialize request: {e}"
                    ))
                    .into()),
                    usage: Vec::new(),
                };
            }
        };
        self.run(&url, &|| {
            self.http
                .post(&url)
                .header(CONTENT_TYPE, "application/json")
                .body(body.clone())
        })
        .await
    }

    /// Image edit / composition from `images` (`/v1/images/edits`).
    pub async fn edit(&self, req: &ImageRequest, images: &[InputImageBytes]) -> ImageOutcome {
        let url = format!("{}/v1/images/edits", self.base_url);
        // Validate the MIME types once; the form itself is rebuilt per
        // attempt because `multipart::Form` is consumed by `send`.
        for img in images {
            if let Err(e) = Part::bytes(Vec::new()).mime_str(&img.mime_type) {
                return ImageOutcome {
                    result: Err(ProviderError::InvalidRequest(format!(
                        "invalid input image type {:?}: {e}",
                        img.mime_type
                    ))
                    .into()),
                    usage: Vec::new(),
                };
            }
        }
        self.run(&url, &|| {
            let mut form = Form::new()
                .text("model", req.model.clone())
                .text("prompt", req.prompt.clone())
                .text("n", "1");
            if let Some(size) = &req.size {
                form = form.text("size", size.clone());
            }
            if let Some(quality) = &req.quality {
                form = form.text("quality", quality.clone());
            }
            for img in images {
                let part = Part::bytes(img.bytes.clone()).file_name(img.file_name.clone());
                // Validated above.
                let part = match part.mime_str(&img.mime_type) {
                    Ok(p) => p,
                    Err(_) => Part::bytes(img.bytes.clone()).file_name(img.file_name.clone()),
                };
                form = form.part("image[]", part);
            }
            self.http.post(&url).multipart(form)
        })
        .await
    }

    /// Runs attempts built by `build` with retries; the whole call (all
    /// attempts and waits) is bounded by the configured timeout.
    async fn run(
        &self,
        url: &str,
        build: &(dyn Fn() -> reqwest::RequestBuilder + Sync),
    ) -> ImageOutcome {
        let secrets = [self.api_key.expose()];
        let mut usage = Vec::new();
        let result = match tokio::time::timeout(
            self.timeout,
            self.retry_loop(url, build, &secrets, &mut usage),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => {
                tracing::warn!(
                    provider = "openai",
                    url,
                    timeout_ms = self.timeout.as_millis() as u64,
                    "image request timed out"
                );
                Err(ImageError::Timeout(self.timeout))
            }
        };
        ImageOutcome { result, usage }
    }

    async fn retry_loop(
        &self,
        url: &str,
        build: &(dyn Fn() -> reqwest::RequestBuilder + Sync),
        secrets: &[&str],
        usage: &mut Vec<ImageUsage>,
    ) -> Result<GeneratedImage, ImageError> {
        let mut retry = 0u32;
        loop {
            let (result, attempt_usage) = self.attempt(build, secrets).await;
            if let Some(u) = attempt_usage {
                usage.push(u);
            }
            let err = match result {
                Ok(img) => return Ok(img),
                Err(AttemptError::Refused(m)) => {
                    let m = crate::secret::scrub(&m, secrets);
                    tracing::warn!(provider = "openai", url, error = %m, "image request refused");
                    return Err(ImageError::Refused(m));
                }
                Err(AttemptError::Provider(e)) => e.scrubbed(secrets),
            };
            let retry_after = match &err {
                ProviderError::Transient { retry_after, .. } if retry < self.retry.max_retries => {
                    *retry_after
                }
                _ => {
                    tracing::warn!(
                        provider = "openai",
                        url,
                        attempt = retry + 1,
                        error = %err,
                        "image request failed"
                    );
                    return Err(ImageError::Provider(err));
                }
            };
            let delay = self.retry.delay(retry, retry_after);
            tracing::warn!(
                provider = "openai",
                url,
                attempt = retry + 1,
                delay_ms = delay.as_millis() as u64,
                error = %err,
                "transient image request failure; retrying"
            );
            tokio::time::sleep(delay).await;
            retry += 1;
        }
    }

    /// One HTTP attempt: the result and the usage it reported, if any.
    /// Error texts are scrubbed of `secrets`.
    async fn attempt(
        &self,
        build: &(dyn Fn() -> reqwest::RequestBuilder + Sync),
        secrets: &[&str],
    ) -> (Result<GeneratedImage, AttemptError>, Option<ImageUsage>) {
        let provider_err = |e: ProviderError| (Err(AttemptError::Provider(e)), None);
        let Ok(mut auth) = HeaderValue::from_str(&format!("Bearer {}", self.api_key.expose()))
        else {
            return provider_err(ProviderError::Auth(
                "API key contains invalid characters".into(),
            ));
        };
        auth.set_sensitive(true);
        let resp = match build().header(AUTHORIZATION, auth).send().await {
            Ok(r) => r,
            Err(e) if e.is_builder() => {
                return provider_err(ProviderError::Other(crate::secret::scrub(
                    &format!("cannot build request: {e}"),
                    secrets,
                )));
            }
            Err(e) => {
                return provider_err(ProviderError::transient(crate::secret::scrub(
                    &format!("request failed: {e}"),
                    secrets,
                )));
            }
        };
        let status = resp.status();
        let retry_after = parse_retry_after(resp.headers());
        let text = match resp.text().await {
            Ok(t) => crate::secret::scrub(&t, secrets),
            Err(e) => {
                return provider_err(ProviderError::transient(crate::secret::scrub(
                    &format!("reading response failed: {e}"),
                    secrets,
                )));
            }
        };
        if !status.is_success() {
            return (Err(http_error(status.as_u16(), &text, retry_after)), None);
        }
        parse_success(&text)
    }
}

/// Failure of one attempt, before retry handling.
#[derive(Debug)]
enum AttemptError {
    Refused(String),
    Provider(ProviderError),
}

/// Error codes / types OpenAI uses for content-policy rejections.
const REFUSAL_CODES: &[&str] = &[
    "moderation_blocked",
    "content_policy_violation",
    "content_filter",
    "safety_violation",
];

fn is_refusal(code: Option<&str>, error_type: Option<&str>, message: &str) -> bool {
    let hit = |v: Option<&str>| {
        v.is_some_and(|v| {
            let v = v.to_ascii_lowercase();
            REFUSAL_CODES.contains(&v.as_str())
                || v.contains("content_policy")
                || v.contains("moderation")
                || v.contains("safety")
        })
    };
    let m = message.to_ascii_lowercase();
    hit(code)
        || hit(error_type)
        || m.contains("safety system")
        || m.contains("content policy")
        || m.contains("moderation_blocked")
}

/// Classifies a non-2xx response (`text` already scrubbed). Content-policy
/// rejections (HTTP 400) are refusals; everything else is classified like
/// the OpenAI chat provider.
fn http_error(status: u16, text: &str, retry_after: Option<Duration>) -> AttemptError {
    let (code, ty, message) = parse_openai_error(text);
    if status == 400 && is_refusal(code.as_deref(), ty.as_deref(), &message) {
        return AttemptError::Refused(labelled(
            Some(status),
            code.as_deref().or(ty.as_deref()),
            &message,
        ));
    }
    AttemptError::Provider(classify_openai(
        Some(status),
        code.as_deref(),
        ty.as_deref(),
        &message,
        retry_after,
    ))
}

/// Parses a 200 body: the first image and the reported usage.
fn parse_success(text: &str) -> (Result<GeneratedImage, AttemptError>, Option<ImageUsage>) {
    let other = |m: String| Err(AttemptError::Provider(ProviderError::Other(m)));
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return (other(format!("invalid image response: {e}")), None),
    };
    let usage = v.get("usage").and_then(parse_usage);
    let first = v.get("data").and_then(|d| d.get(0));
    let Some(b64) = first
        .and_then(|d| d.get("b64_json"))
        .and_then(Value::as_str)
    else {
        return (
            other("image response has no data[0].b64_json".into()),
            usage,
        );
    };
    let Some(png) = decode_base64(b64) else {
        return (
            other("image response data[0].b64_json is not valid base64".into()),
            usage,
        );
    };
    let revised_prompt = first
        .and_then(|d| d.get("revised_prompt"))
        .and_then(Value::as_str)
        .map(str::to_string);
    (
        Ok(GeneratedImage {
            png,
            revised_prompt,
        }),
        usage,
    )
}

/// Parses `usage`. Without `input_tokens_details` all input counts as text.
/// Cached tokens use `cached_tokens_details` when present; a bare
/// `cached_tokens` is attributed to text first (up to the text tokens), the
/// rest to image input.
fn parse_usage(u: &Value) -> Option<ImageUsage> {
    if !u.is_object() {
        return None;
    }
    let n = |v: Option<&Value>| v.and_then(Value::as_u64);
    let input = n(u.get("input_tokens")).unwrap_or(0);
    let output = n(u.get("output_tokens")).unwrap_or(0);
    let details = u.get("input_tokens_details").filter(|d| d.is_object());
    let (text, image) = match details {
        Some(d) => match (n(d.get("text_tokens")), n(d.get("image_tokens"))) {
            (Some(t), Some(i)) => (t, i),
            (Some(t), None) => (t, input.saturating_sub(t)),
            (None, Some(i)) => (input.saturating_sub(i), i),
            (None, None) => (input, 0),
        },
        None => (input, 0),
    };
    let cached_details = details
        .and_then(|d| d.get("cached_tokens_details"))
        .filter(|d| d.is_object());
    let (cached_text, cached_image) = match cached_details {
        Some(cd) => (
            n(cd.get("text_tokens")).unwrap_or(0).min(text),
            n(cd.get("image_tokens")).unwrap_or(0).min(image),
        ),
        None => {
            let c = details.and_then(|d| n(d.get("cached_tokens"))).unwrap_or(0);
            let ct = c.min(text);
            (ct, (c - ct).min(image))
        }
    };
    Some(ImageUsage {
        text_input_tokens: text,
        image_input_tokens: image,
        cached_text_input_tokens: cached_text,
        cached_image_input_tokens: cached_image,
        output_tokens: output,
    })
}

/// Standard base64 (RFC 4648, `+/`, optional `=` padding; whitespace
/// ignored). `None` on an invalid character or length.
fn decode_base64(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some(u32::from(c - b'A')),
            b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    let data = match clean.iter().position(|&c| c == b'=') {
        Some(p) => {
            if clean[p..].iter().any(|&c| c != b'=')
                || clean.len() - p > 2
                || !clean.len().is_multiple_of(4)
            {
                return None;
            }
            &clean[..p]
        }
        None => &clean[..],
    };
    if data.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3 + 2);
    for chunk in data.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= val(c)? << (18 - 6 * i);
        }
        out.extend_from_slice(&acc.to_be_bytes()[1..chunk.len()]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decodes() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("Zg==").unwrap(), b"f");
        assert_eq!(decode_base64("Zm8=").unwrap(), b"fo");
        assert_eq!(decode_base64("Zm9v").unwrap(), b"foo");
        assert_eq!(decode_base64("Zm9vYg").unwrap(), b"foob");
        assert_eq!(decode_base64("iVBO\nRw0K").unwrap(), b"\x89PNG\r\n");
        assert_eq!(decode_base64("+/8=").unwrap(), [0xfb, 0xff]);
        assert!(decode_base64("Zm9v!").is_none());
        assert!(decode_base64("Z").is_none());
        assert!(decode_base64("Zg=a").is_none());
        assert!(decode_base64("Zg===").is_none());
    }

    #[test]
    fn usage_without_details_is_all_text() {
        let u = parse_usage(&serde_json::json!({"input_tokens": 50, "output_tokens": 7})).unwrap();
        assert_eq!(
            u,
            ImageUsage {
                text_input_tokens: 50,
                output_tokens: 7,
                ..ImageUsage::default()
            }
        );
    }

    #[test]
    fn bare_cached_tokens_go_to_text_first() {
        let u = parse_usage(&serde_json::json!({
            "input_tokens": 110, "output_tokens": 1,
            "input_tokens_details": {"text_tokens": 10, "image_tokens": 100, "cached_tokens": 30}
        }))
        .unwrap();
        assert_eq!(u.cached_text_input_tokens, 10);
        assert_eq!(u.cached_image_input_tokens, 20);
    }

    #[test]
    fn refusal_detection() {
        assert!(is_refusal(Some("moderation_blocked"), None, "x"));
        assert!(is_refusal(
            None,
            Some("image_generation_user_error"),
            "Your request was rejected as a result of our safety system."
        ));
        assert!(!is_refusal(Some("invalid_value"), None, "bad size"));
    }
}
