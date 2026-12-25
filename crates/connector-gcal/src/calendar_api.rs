//! Minimal Google Calendar API v3 client (base = `endpoints.calendar_api`).
//!
//! Every call takes the agent's access token explicitly; nothing here knows
//! about agents or stores. Calendar ids are always placed in the path as a
//! single percent-encoded segment. Error messages never contain the token.

use agents_google_oauth::transport;
use agents_store::SecretString;
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

/// A failed Calendar API request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ApiError {
    /// 401: the access token was rejected.
    #[error("Google rejected the access token")]
    Unauthorized,
    /// 403, with Google's error `reason` (e.g. `forbidden`,
    /// `rateLimitExceeded`) so a rate limit is never mistaken for a calendar
    /// that is gone (gcal-multi-calendar D6).
    #[error("Google denied access: {message}")]
    Forbidden {
        message: String,
        reason: Option<String>,
    },
    /// 404.
    #[error("not found")]
    NotFound,
    /// 400: the request was invalid (Google's message).
    #[error("Google rejected the request: {0}")]
    BadRequest(String),
    /// Anything else (transport error, 5xx, malformed response).
    #[error("Google Calendar request failed: {0}")]
    Other(String),
}

/// Google error reasons of a 403 that only mean "slow down": the calendar
/// is fine and must not be treated as gone (gcal-multi-calendar D6).
const RATE_LIMIT_REASONS: [&str; 3] = [
    "rateLimitExceeded",
    "userRateLimitExceeded",
    "quotaExceeded",
];

impl ApiError {
    /// A 403 caused by a rate limit or quota (temporary).
    pub(crate) fn is_rate_limited(&self) -> bool {
        matches!(self, Self::Forbidden { reason: Some(r), .. }
            if RATE_LIMIT_REASONS.contains(&r.as_str()))
    }

    /// 404, or a 403 that is not a rate limit: the calendar may be gone or
    /// no longer accessible (to be confirmed with `calendars.get`).
    pub(crate) fn may_mean_gone(&self) -> bool {
        match self {
            Self::NotFound => true,
            Self::Forbidden { .. } => !self.is_rate_limited(),
            _ => false,
        }
    }
}

/// A calendar as returned by `calendars.get` / `calendars.insert`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CalendarInfo {
    pub id: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub time_zone: Option<String>,
}

#[derive(Deserialize)]
struct GoogleErrorBody {
    error: GoogleErrorDetail,
}

#[derive(Deserialize)]
struct GoogleErrorDetail {
    #[serde(default)]
    message: String,
    /// Calendar API v3 style: `errors: [{domain, reason, message}]`.
    #[serde(default)]
    errors: Vec<GoogleErrorItem>,
    /// Newer style: `details: [{"@type": "…ErrorInfo", reason}]`.
    #[serde(default)]
    details: Vec<GoogleErrorItem>,
}

#[derive(Deserialize)]
struct GoogleErrorItem {
    #[serde(default)]
    reason: Option<String>,
}

/// Google's error message (at most 500 characters) and first error reason
/// from an error response body; empty / `None` when the body is not
/// Google's JSON error format.
fn parse_error_body(text: &str) -> (String, Option<String>) {
    let Ok(body) = serde_json::from_str::<GoogleErrorBody>(text) else {
        return (String::new(), None);
    };
    let reason = body
        .error
        .errors
        .iter()
        .chain(body.error.details.iter())
        .find_map(|e| e.reason.clone().filter(|r| !r.is_empty()))
        .map(|r| r.chars().take(100).collect());
    (body.error.message.chars().take(500).collect(), reason)
}

pub(crate) struct CalendarApi {
    http: reqwest::Client,
    base: Url,
}

impl CalendarApi {
    pub(crate) fn new(http: reqwest::Client, base: Url) -> Self {
        Self { http, base }
    }

    /// `base` + the given path segments (each percent-encoded as one segment).
    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("calendar API base is a hierarchical URL")
            .pop_if_empty()
            .extend(segments);
        url
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        token: &SecretString,
        body: Option<&Value>,
    ) -> Result<Option<Value>, ApiError> {
        let mut req = self
            .http
            .request(method, url)
            .bearer_auth(token.expose())
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ApiError::Other(transport(&e)))?;
        let status = resp.status();
        if status.is_success() {
            if status == StatusCode::NO_CONTENT {
                return Ok(None);
            }
            let text = resp
                .text()
                .await
                .map_err(|e| ApiError::Other(transport(&e)))?;
            if text.trim().is_empty() {
                return Ok(None);
            }
            return serde_json::from_str(&text)
                .map(Some)
                .map_err(|_| ApiError::Other("malformed response from Google".into()));
        }
        let text = resp.text().await.unwrap_or_default();
        let (message, reason) = parse_error_body(&text);
        Err(match status {
            StatusCode::UNAUTHORIZED => ApiError::Unauthorized,
            StatusCode::FORBIDDEN => ApiError::Forbidden { message, reason },
            StatusCode::NOT_FOUND | StatusCode::GONE => ApiError::NotFound,
            StatusCode::BAD_REQUEST => ApiError::BadRequest(message),
            s if message.is_empty() => ApiError::Other(format!("Google returned {s}")),
            s => ApiError::Other(format!("Google returned {s}: {message}")),
        })
    }

    fn parse<T: serde::de::DeserializeOwned>(v: Option<Value>) -> Result<T, ApiError> {
        serde_json::from_value(v.unwrap_or(Value::Null))
            .map_err(|_| ApiError::Other("malformed response from Google".into()))
    }

    /// `calendars.get`.
    pub(crate) async fn get_calendar(
        &self,
        token: &SecretString,
        calendar_id: &str,
    ) -> Result<CalendarInfo, ApiError> {
        let v = self
            .send(
                Method::GET,
                self.url(&["calendars", calendar_id]),
                token,
                None,
            )
            .await?;
        Self::parse(v)
    }

    /// `calendars.insert`: a new secondary calendar in the user's account.
    pub(crate) async fn insert_calendar(
        &self,
        token: &SecretString,
        summary: &str,
        time_zone: &str,
    ) -> Result<CalendarInfo, ApiError> {
        let body = json!({ "summary": summary, "timeZone": time_zone });
        let v = self
            .send(Method::POST, self.url(&["calendars"]), token, Some(&body))
            .await?;
        Self::parse(v)
    }

    /// `calendars.patch`: rename a calendar the app created (allowed by
    /// `calendar.app.created`; connectors-to-console D4).
    pub(crate) async fn patch_calendar(
        &self,
        token: &SecretString,
        calendar_id: &str,
        summary: &str,
    ) -> Result<CalendarInfo, ApiError> {
        let body = json!({ "summary": summary });
        let v = self
            .send(
                Method::PATCH,
                self.url(&["calendars", calendar_id]),
                token,
                Some(&body),
            )
            .await?;
        Self::parse(v)
    }

    /// `events.list` on `calendar_id` with the given query parameters.
    pub(crate) async fn list_events(
        &self,
        token: &SecretString,
        calendar_id: &str,
        query: &[(&str, &str)],
    ) -> Result<Value, ApiError> {
        let mut url = self.url(&["calendars", calendar_id, "events"]);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(self
            .send(Method::GET, url, token, None)
            .await?
            .unwrap_or(Value::Null))
    }

    /// `events.insert` (never notifies anyone: `sendUpdates=none`).
    pub(crate) async fn insert_event(
        &self,
        token: &SecretString,
        calendar_id: &str,
        event: &Value,
    ) -> Result<Value, ApiError> {
        let mut url = self.url(&["calendars", calendar_id, "events"]);
        url.query_pairs_mut().append_pair("sendUpdates", "none");
        Ok(self
            .send(Method::POST, url, token, Some(event))
            .await?
            .unwrap_or(Value::Null))
    }

    /// `events.patch` (only the given fields change; `sendUpdates=none`).
    pub(crate) async fn patch_event(
        &self,
        token: &SecretString,
        calendar_id: &str,
        event_id: &str,
        patch: &Value,
    ) -> Result<Value, ApiError> {
        let mut url = self.url(&["calendars", calendar_id, "events", event_id]);
        url.query_pairs_mut().append_pair("sendUpdates", "none");
        Ok(self
            .send(Method::PATCH, url, token, Some(patch))
            .await?
            .unwrap_or(Value::Null))
    }

    /// `events.delete` (`sendUpdates=none`).
    pub(crate) async fn delete_event(
        &self,
        token: &SecretString,
        calendar_id: &str,
        event_id: &str,
    ) -> Result<(), ApiError> {
        let mut url = self.url(&["calendars", calendar_id, "events", event_id]);
        url.query_pairs_mut().append_pair("sendUpdates", "none");
        self.send(Method::DELETE, url, token, None).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_ids_are_one_encoded_segment() {
        let api = CalendarApi::new(
            reqwest::Client::new(),
            Url::parse("http://127.0.0.1:9/g/calendar/v3/").unwrap(),
        );
        let u = api.url(&[
            "calendars",
            "abc@group.calendar.google.com/../x?y#z",
            "events",
        ]);
        assert_eq!(
            u.as_str(),
            "http://127.0.0.1:9/g/calendar/v3/calendars/abc@group.calendar.google.com%2F..%2Fx%3Fy%23z/events"
        );
        assert!(u.query().is_none());
    }

    fn forbidden(body: &str) -> ApiError {
        let (message, reason) = parse_error_body(body);
        ApiError::Forbidden { message, reason }
    }

    fn v3_body(reason: &str) -> String {
        json!({"error": {"code": 403, "message": "Some message",
            "errors": [{"domain": "usageLimits", "reason": reason, "message": "Some message"}]}})
        .to_string()
    }

    #[test]
    fn rate_limit_reasons_are_recognised() {
        for reason in [
            "rateLimitExceeded",
            "userRateLimitExceeded",
            "quotaExceeded",
        ] {
            let e = forbidden(&v3_body(reason));
            assert!(e.is_rate_limited(), "{reason}");
            assert!(!e.may_mean_gone(), "{reason}");
        }
    }

    #[test]
    fn plain_forbidden_may_mean_gone() {
        let e = forbidden(&v3_body("forbidden"));
        assert_eq!(
            e,
            ApiError::Forbidden {
                message: "Some message".into(),
                reason: Some("forbidden".into())
            }
        );
        assert!(!e.is_rate_limited());
        assert!(e.may_mean_gone());
        // No reason at all, or not Google's JSON: not a rate limit.
        for body in [
            json!({"error": {"code": 403, "message": "Forbidden"}}).to_string(),
            "<html>denied</html>".to_owned(),
            String::new(),
        ] {
            let e = forbidden(&body);
            assert!(!e.is_rate_limited(), "{body}");
            assert!(e.may_mean_gone(), "{body}");
        }
        assert!(ApiError::NotFound.may_mean_gone());
        assert!(!ApiError::Unauthorized.may_mean_gone());
        assert!(!ApiError::Other("x".into()).may_mean_gone());
    }

    #[test]
    fn reason_from_error_info_details() {
        let body = json!({"error": {"code": 403, "message": "Quota exceeded",
            "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "rateLimitExceeded"}]}})
        .to_string();
        assert!(forbidden(&body).is_rate_limited());
    }
}
