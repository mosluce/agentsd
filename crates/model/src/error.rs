//! Provider error classification (design D2; spec model-provider
//! "暫時性錯誤重試").

use std::time::Duration;

/// A failed model call. Messages are diagnostic text from the provider or the
/// transport and never contain credentials (provider error bodies are
/// scrubbed of the configured secrets before they are wrapped).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    /// Rate limit, overload, server error or broken connection; worth
    /// retrying. `retry_after` is the provider's suggested wait.
    #[error("transient model provider error: {message}")]
    Transient {
        retry_after: Option<Duration>,
        message: String,
    },
    /// Credentials missing, invalid or not permitted.
    #[error("model provider authentication failed: {0}")]
    Auth(String),
    /// Billing / credit / quota exhausted; retrying will not help.
    #[error("model provider quota exhausted: {0}")]
    QuotaExhausted(String),
    /// The request was rejected as malformed (including unknown models).
    #[error("invalid model request: {0}")]
    InvalidRequest(String),
    /// The prompt does not fit the model's context window.
    #[error("model context too long: {0}")]
    ContextTooLong(String),
    #[error("model provider error: {0}")]
    Other(String),
}

impl ProviderError {
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient { .. })
    }

    pub(crate) fn transient(message: impl Into<String>) -> Self {
        Self::Transient {
            retry_after: None,
            message: message.into(),
        }
    }

    /// Removes `secrets` from the message (defense in depth).
    pub(crate) fn scrubbed(self, secrets: &[&str]) -> Self {
        let s = |m: String| crate::secret::scrub(&m, secrets);
        match self {
            Self::Transient {
                retry_after,
                message,
            } => Self::Transient {
                retry_after,
                message: s(message),
            },
            Self::Auth(m) => Self::Auth(s(m)),
            Self::QuotaExhausted(m) => Self::QuotaExhausted(s(m)),
            Self::InvalidRequest(m) => Self::InvalidRequest(s(m)),
            Self::ContextTooLong(m) => Self::ContextTooLong(s(m)),
            Self::Other(m) => Self::Other(s(m)),
        }
    }
}

/// Maximum length of provider-supplied error text kept in a message.
const MAX_MESSAGE_LEN: usize = 500;

fn truncate(s: &str) -> String {
    if s.len() <= MAX_MESSAGE_LEN {
        return s.to_string();
    }
    let mut end = MAX_MESSAGE_LEN;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

fn is_context_too_long(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("prompt is too long")
        || m.contains("input is too long")
        || m.contains("context window")
        || m.contains("context length")
        || m.contains("too many input tokens")
}

fn is_quota(error_type: &str, message: &str) -> bool {
    let t = error_type.to_ascii_lowercase();
    let m = message.to_ascii_lowercase();
    t == "billing_error"
        || t.contains("servicequotaexceeded")
        || m.contains("credit balance")
        || m.contains("billing")
        || m.contains("quota exceeded")
        || m.contains("exceeded your quota")
        || m.contains("service quota")
}

/// `HTTP {status} {type}: {message}` (or `stream error …` without a
/// status), with the provider text truncated. `message` must already be
/// scrubbed of secrets.
pub(crate) fn labelled(status: Option<u16>, error_type: Option<&str>, message: &str) -> String {
    let label = match (status, error_type) {
        (Some(s), Some(t)) => format!("HTTP {s} {t}: "),
        (Some(s), None) => format!("HTTP {s}: "),
        (None, Some(t)) => format!("stream error {t}: "),
        (None, None) => "stream error: ".to_string(),
    };
    format!("{label}{}", truncate(message))
}

/// Classifies a provider failure.
///
/// `status` is the HTTP status (`None` for an SSE `error` event received
/// after a 200), `error_type` the `error.type` field when the body had one.
/// `message` must already be scrubbed of secrets.
pub(crate) fn classify(
    status: Option<u16>,
    error_type: Option<&str>,
    message: &str,
    retry_after: Option<Duration>,
) -> ProviderError {
    let et = error_type.unwrap_or("");
    let text = labelled(status, error_type, message);

    // Billing / quota first: Bedrock reports some quota errors as 429/400.
    if status == Some(402) || is_quota(et, message) {
        return ProviderError::QuotaExhausted(text);
    }
    match (status, et) {
        (_, "rate_limit_error") | (Some(429), _) => ProviderError::Transient {
            retry_after,
            message: text,
        },
        (_, "overloaded_error" | "api_error") | (Some(408 | 409 | 529), _) => {
            ProviderError::Transient {
                retry_after,
                message: text,
            }
        }
        (Some(s), _) if s >= 500 => ProviderError::Transient {
            retry_after,
            message: text,
        },
        (_, "authentication_error" | "permission_error") | (Some(401 | 403), _) => {
            ProviderError::Auth(text)
        }
        // 413 request_too_large: the history no longer fits a request;
        // treated like a context overflow so the loop starts a new
        // conversation instead of failing forever.
        (Some(413), _) | (_, "request_too_large") => ProviderError::ContextTooLong(text),
        (_, "invalid_request_error") | (Some(400 | 404 | 422), _) => {
            if is_context_too_long(message) {
                ProviderError::ContextTooLong(text)
            } else {
                ProviderError::InvalidRequest(text)
            }
        }
        _ => ProviderError::Other(text),
    }
}

/// Parses `retry-after-ms` / `retry-after` (seconds) headers.
pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(ms) = get("retry-after-ms").and_then(|v| v.trim().parse::<f64>().ok())
        && ms.is_finite()
        && ms >= 0.0
    {
        return Some(Duration::from_secs_f64(ms / 1000.0));
    }
    // HTTP-date values are not used by these providers and are ignored.
    get("retry-after")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64)
}

/// Extracts `(error.type, error.message)` from a provider error body. Falls
/// back to the raw body text (and `type`/`message`/`Message` at top level,
/// which AWS-style errors use).
pub(crate) fn parse_error_body(body: &str) -> (Option<String>, String) {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        let err = v.get("error").unwrap_or(&v);
        let ty = err
            .get("type")
            .and_then(|t| t.as_str())
            .filter(|t| *t != "error")
            .or_else(|| v.get("__type").and_then(|t| t.as_str()))
            .map(str::to_string);
        let msg = err
            .get("message")
            .or_else(|| err.get("Message"))
            .and_then(|m| m.as_str())
            .map(str::to_string);
        if ty.is_some() || msg.is_some() {
            return (ty, msg.unwrap_or_default());
        }
    }
    (None, body.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(status: Option<u16>, ty: Option<&str>, msg: &str) -> ProviderError {
        classify(status, ty, msg, None)
    }

    #[test]
    fn transient_cases() {
        let ra = Some(Duration::from_secs(3));
        assert_eq!(
            classify(Some(429), Some("rate_limit_error"), "slow down", ra),
            ProviderError::Transient {
                retry_after: ra,
                message: "HTTP 429 rate_limit_error: slow down".into()
            }
        );
        assert!(c(Some(529), Some("overloaded_error"), "x").is_transient());
        assert!(c(Some(500), Some("api_error"), "x").is_transient());
        assert!(c(Some(503), None, "x").is_transient());
        assert!(c(None, Some("overloaded_error"), "x").is_transient());
        assert!(c(None, Some("api_error"), "x").is_transient());
        assert!(c(Some(429), Some("ThrottlingException"), "Too many tokens").is_transient());
    }

    #[test]
    fn auth_cases() {
        assert!(matches!(
            c(Some(401), Some("authentication_error"), "bad"),
            ProviderError::Auth(_)
        ));
        assert!(matches!(
            c(Some(403), None, "denied"),
            ProviderError::Auth(_)
        ));
    }

    #[test]
    fn quota_cases() {
        assert!(matches!(
            c(Some(402), Some("billing_error"), "pay"),
            ProviderError::QuotaExhausted(_)
        ));
        assert!(matches!(
            c(
                Some(400),
                Some("invalid_request_error"),
                "Your credit balance is too low to access the Anthropic API."
            ),
            ProviderError::QuotaExhausted(_)
        ));
        assert!(matches!(
            c(Some(400), Some("ServiceQuotaExceededException"), "limit"),
            ProviderError::QuotaExhausted(_)
        ));
    }

    #[test]
    fn invalid_and_context() {
        assert!(matches!(
            c(
                Some(400),
                Some("invalid_request_error"),
                "prompt is too long: 1000001 tokens > 1000000 maximum"
            ),
            ProviderError::ContextTooLong(_)
        ));
        assert!(matches!(
            c(Some(413), Some("request_too_large"), "too big"),
            ProviderError::ContextTooLong(_)
        ));
        assert!(matches!(
            c(
                Some(400),
                Some("invalid_request_error"),
                "messages: roles must alternate"
            ),
            ProviderError::InvalidRequest(_)
        ));
        assert!(matches!(
            c(Some(404), Some("not_found_error"), "model: x"),
            ProviderError::InvalidRequest(_)
        ));
        assert!(matches!(
            c(Some(418), None, "teapot"),
            ProviderError::Other(_)
        ));
    }

    #[test]
    fn long_messages_are_truncated() {
        let long = "é".repeat(1000);
        let ProviderError::Other(m) = c(Some(418), None, &long) else {
            panic!()
        };
        assert!(m.len() < 600);
    }

    #[test]
    fn parses_error_bodies() {
        assert_eq!(
            parse_error_body(
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
            ),
            (Some("overloaded_error".into()), "Overloaded".into())
        );
        assert_eq!(
            parse_error_body(r#"{"message":"Too many requests","__type":"ThrottlingException"}"#),
            (
                Some("ThrottlingException".into()),
                "Too many requests".into()
            )
        );
        assert_eq!(
            parse_error_body("gateway down"),
            (None, "gateway down".into())
        );
    }

    #[test]
    fn parses_retry_after() {
        let mut h = reqwest::header::HeaderMap::new();
        assert_eq!(parse_retry_after(&h), None);
        h.insert("retry-after", "2".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(2)));
        h.insert("retry-after-ms", "1500".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_millis(1500)));
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(
            "retry-after",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&h), None);
    }
}
