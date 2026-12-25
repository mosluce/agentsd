//! The LINE Messaging API (only the calls the platform needs).
//!
//! [`LineApi`] is what everything else uses; [`HttpLineApi`] talks to LINE
//! (`https://api.line.me`, content from `https://api-data.line.me`), with
//! base URLs overridable for tests. The access token is only ever put in
//! the `Authorization` header: never in errors, logs or `Debug` output.

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use reqwest::StatusCode;
use serde_json::{Value, json};

/// Production API base.
pub const API_BASE: &str = "https://api.line.me";
/// Production content (data) API base.
pub const DATA_BASE: &str = "https://api-data.line.me";

/// One outgoing message object. Only text is used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineMessage {
    Text {
        text: String,
        /// Quotes the message with this quote token (groups, design D5).
        quote_token: Option<String>,
    },
}

impl LineMessage {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            quote_token: None,
        }
    }
}

/// `GET /v2/bot/info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotInfo {
    /// The bot's user id (`U...`); mentions of it carry `isSelf`.
    pub user_id: String,
    /// Basic id, e.g. `@123abcde` (add-friend links:
    /// `https://line.me/R/ti/p/<basic id>`).
    pub basic_id: String,
    pub display_name: String,
}

impl BotInfo {
    /// `https://line.me/R/ti/p/<basic id>` (percent-encoded `@`).
    pub fn add_friend_url(&self) -> String {
        format!(
            "https://line.me/R/ti/p/{}",
            self.basic_id.replace('@', "%40")
        )
    }
}

/// Who a loading animation is shown to: only 1:1 chats support it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadingTarget {
    pub user_id: String,
    /// 5..=60, multiples of 5 (LINE's rule); callers pass 60.
    pub seconds: u32,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum LineApiError {
    /// 401: the channel access token is invalid or revoked.
    #[error("the LINE channel access token is invalid")]
    InvalidToken,
    /// 400 on a reply: the reply token is invalid, used or expired.
    #[error("the reply token is invalid or expired")]
    InvalidReplyToken,
    /// 404: the group, user or message does not exist or is not reachable
    /// (e.g. the OA already left the group).
    #[error("not found")]
    NotFound,
    /// 429.
    #[error("rate limited by LINE")]
    RateLimited,
    /// The content is larger than the caller's limit.
    #[error("content too large")]
    TooLarge,
    /// Anything else (network, 5xx, unexpected response). The text never
    /// contains the token.
    #[error("LINE API error: {0}")]
    Other(String),
}

/// A content download: the stream of bytes and the size LINE announced.
pub struct Content {
    pub content_length: Option<u64>,
    pub content_type: Option<String>,
    pub body: BoxStream<'static, Result<Bytes, LineApiError>>,
}

impl std::fmt::Debug for Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Content")
            .field("content_length", &self.content_length)
            .field("content_type", &self.content_type)
            .finish_non_exhaustive()
    }
}

#[async_trait]
pub trait LineApi: Send + Sync {
    /// `GET /v2/bot/info`.
    async fn bot_info(&self) -> Result<BotInfo, LineApiError>;

    /// `GET /v2/bot/channel/webhook/endpoint`: the configured URL.
    async fn webhook_endpoint(&self) -> Result<String, LineApiError>;

    /// `POST /v2/bot/message/reply` with 1..=5 messages.
    async fn reply(&self, reply_token: &str, messages: &[LineMessage]) -> Result<(), LineApiError>;

    /// `POST /v2/bot/message/push` to a group or user id with 1..=5
    /// messages.
    async fn push(&self, to: &str, messages: &[LineMessage]) -> Result<(), LineApiError>;

    /// `POST /v2/bot/chat/loading/start`.
    async fn start_loading(&self, target: &LoadingTarget) -> Result<(), LineApiError>;

    /// `GET /v2/bot/group/{groupId}/summary`: the group's name.
    async fn group_name(&self, group_id: &str) -> Result<String, LineApiError>;

    /// `GET /v2/bot/group/{groupId}/members/count`.
    async fn group_member_count(&self, group_id: &str) -> Result<u32, LineApiError>;

    /// `GET /v2/bot/group/{groupId}/member/{userId}`: display name.
    async fn group_member_name(
        &self,
        group_id: &str,
        user_id: &str,
    ) -> Result<String, LineApiError>;

    /// `GET /v2/bot/profile/{userId}`: display name (users who added the OA).
    async fn user_name(&self, user_id: &str) -> Result<String, LineApiError>;

    /// `POST /v2/bot/group/{groupId}/leave`.
    async fn leave_group(&self, group_id: &str) -> Result<(), LineApiError>;

    /// `GET <data>/v2/bot/message/{messageId}/content`, streamed.
    async fn content(&self, message_id: &str) -> Result<Content, LineApiError>;
}

/// [`LineApi`] over HTTPS.
#[derive(Clone)]
pub struct HttpLineApi {
    pub(crate) client: reqwest::Client,
    pub(crate) token: String,
    pub(crate) api_base: String,
    pub(crate) data_base: String,
}

impl std::fmt::Debug for HttpLineApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpLineApi")
            .field("token", &"<redacted>")
            .field("api_base", &self.api_base)
            .field("data_base", &self.data_base)
            .finish()
    }
}

impl HttpLineApi {
    /// Production client.
    pub fn new(client: reqwest::Client, access_token: &str) -> Self {
        Self::with_bases(client, access_token, API_BASE, DATA_BASE)
    }

    /// Client against other base URLs (tests, the fake server).
    pub fn with_bases(
        client: reqwest::Client,
        access_token: &str,
        api_base: &str,
        data_base: &str,
    ) -> Self {
        Self {
            client,
            token: access_token.to_owned(),
            api_base: api_base.trim_end_matches('/').to_owned(),
            data_base: data_base.trim_end_matches('/').to_owned(),
        }
    }

    /// The `Authorization` header value for content downloads made outside
    /// this client ([`agents_core::channel::AttachmentAccess`]).
    pub fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    /// The content URL of `message_id`.
    pub fn content_url(&self, message_id: &str) -> String {
        format!("{}/v2/bot/message/{message_id}/content", self.data_base)
    }
}

/// Percent-encodes one path segment (LINE ids are alphanumeric; anything
/// else is escaped so it cannot change the path).
fn seg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn message_json(m: &LineMessage) -> Value {
    match m {
        LineMessage::Text { text, quote_token } => {
            let mut v = json!({ "type": "text", "text": text });
            if let Some(q) = quote_token {
                v["quoteToken"] = Value::String(q.clone());
            }
            v
        }
    }
}

fn messages_json(messages: &[LineMessage]) -> Vec<Value> {
    messages.iter().map(message_json).collect()
}

fn field_str(v: &Value, key: &str) -> Result<String, LineApiError> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| LineApiError::Other(format!("response without \"{key}\"")))
}

/// Longest error-message excerpt kept from a LINE error response.
const MAX_ERROR_TEXT: usize = 200;

impl HttpLineApi {
    fn api(&self, path: &str) -> String {
        format!("{}{path}", self.api_base)
    }

    /// Never includes the URL (or anything else that could carry the
    /// token) in the error.
    fn transport_error(&self, e: reqwest::Error) -> LineApiError {
        LineApiError::Other(self.redact(&format!("request failed: {}", e.without_url())))
    }

    fn redact(&self, text: &str) -> String {
        if self.token.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.token, "<redacted>")
        }
    }

    /// Sends with the bearer token and maps non-2xx statuses to errors.
    async fn send(
        &self,
        req: reqwest::RequestBuilder,
        is_reply: bool,
    ) -> Result<reqwest::Response, LineApiError> {
        let resp = req
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| self.transport_error(e))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        Err(match status {
            StatusCode::UNAUTHORIZED => LineApiError::InvalidToken,
            StatusCode::BAD_REQUEST if is_reply => LineApiError::InvalidReplyToken,
            StatusCode::NOT_FOUND => LineApiError::NotFound,
            StatusCode::TOO_MANY_REQUESTS => LineApiError::RateLimited,
            _ => {
                // LINE answers `{"message": "..."}`; keep only that text.
                let message = resp
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_owned))
                    .map(|m| m.chars().take(MAX_ERROR_TEXT).collect::<String>());
                let text = match message {
                    Some(m) => format!("HTTP {}: {m}", status.as_u16()),
                    None => format!("HTTP {}", status.as_u16()),
                };
                LineApiError::Other(self.redact(&text))
            }
        })
    }

    async fn get_json(&self, path: &str) -> Result<Value, LineApiError> {
        let resp = self.send(self.client.get(self.api(path)), false).await?;
        resp.json::<Value>()
            .await
            .map_err(|_| LineApiError::Other("invalid JSON in LINE response".to_owned()))
    }

    async fn post_json(
        &self,
        path: &str,
        body: &Value,
        is_reply: bool,
    ) -> Result<(), LineApiError> {
        self.send(self.client.post(self.api(path)).json(body), is_reply)
            .await
            .map(drop)
    }
}

#[async_trait]
impl LineApi for HttpLineApi {
    async fn bot_info(&self) -> Result<BotInfo, LineApiError> {
        let v = self.get_json("/v2/bot/info").await?;
        Ok(BotInfo {
            user_id: field_str(&v, "userId")?,
            basic_id: field_str(&v, "basicId")?,
            display_name: field_str(&v, "displayName")?,
        })
    }

    async fn webhook_endpoint(&self) -> Result<String, LineApiError> {
        let v = self.get_json("/v2/bot/channel/webhook/endpoint").await?;
        field_str(&v, "endpoint")
    }

    async fn reply(&self, reply_token: &str, messages: &[LineMessage]) -> Result<(), LineApiError> {
        let body = json!({ "replyToken": reply_token, "messages": messages_json(messages) });
        self.post_json("/v2/bot/message/reply", &body, true).await
    }

    async fn push(&self, to: &str, messages: &[LineMessage]) -> Result<(), LineApiError> {
        let body = json!({ "to": to, "messages": messages_json(messages) });
        self.post_json("/v2/bot/message/push", &body, false).await
    }

    async fn start_loading(&self, target: &LoadingTarget) -> Result<(), LineApiError> {
        let body = json!({ "chatId": target.user_id, "loadingSeconds": target.seconds });
        self.post_json("/v2/bot/chat/loading/start", &body, false)
            .await
    }

    async fn group_name(&self, group_id: &str) -> Result<String, LineApiError> {
        let v = self
            .get_json(&format!("/v2/bot/group/{}/summary", seg(group_id)))
            .await?;
        field_str(&v, "groupName")
    }

    async fn group_member_count(&self, group_id: &str) -> Result<u32, LineApiError> {
        let v = self
            .get_json(&format!("/v2/bot/group/{}/members/count", seg(group_id)))
            .await?;
        v.get("count")
            .and_then(Value::as_u64)
            .and_then(|c| u32::try_from(c).ok())
            .ok_or_else(|| LineApiError::Other("response without \"count\"".to_owned()))
    }

    async fn group_member_name(
        &self,
        group_id: &str,
        user_id: &str,
    ) -> Result<String, LineApiError> {
        let v = self
            .get_json(&format!(
                "/v2/bot/group/{}/member/{}",
                seg(group_id),
                seg(user_id)
            ))
            .await?;
        field_str(&v, "displayName")
    }

    async fn user_name(&self, user_id: &str) -> Result<String, LineApiError> {
        let v = self
            .get_json(&format!("/v2/bot/profile/{}", seg(user_id)))
            .await?;
        field_str(&v, "displayName")
    }

    async fn leave_group(&self, group_id: &str) -> Result<(), LineApiError> {
        let url = self.api(&format!("/v2/bot/group/{}/leave", seg(group_id)));
        // LINE answers 411 Length Required to a POST without a body (dev
        // E2E 2026-11-08): send an explicit empty body (`Content-Length: 0`).
        let req = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_LENGTH, "0")
            .body(Vec::<u8>::new());
        self.send(req, false).await.map(drop)
    }

    async fn content(&self, message_id: &str) -> Result<Content, LineApiError> {
        let resp = self
            .send(self.client.get(self.content_url(&seg(message_id))), false)
            .await?;
        let content_length = resp.content_length();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = resp
            .bytes_stream()
            .map(|chunk| {
                chunk.map_err(|e| {
                    LineApiError::Other(format!("content download failed: {}", e.without_url()))
                })
            })
            .boxed();
        Ok(Content {
            content_length,
            content_type,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::{HeaderMap, Method, Uri};
    use axum::response::{IntoResponse, Response};

    use super::*;

    const TOKEN: &str = "tok-SECRET-1234567890";

    #[derive(Debug, Clone)]
    struct Recorded {
        method: Method,
        path: String,
        auth: Option<String>,
        /// `Content-Length` as sent (LINE answers 411 to a POST without it).
        content_length: Option<String>,
        body: Option<Value>,
    }

    /// (status, content type, body).
    type Answer = (u16, &'static str, Vec<u8>);

    #[derive(Default)]
    struct Server {
        /// path → answer.
        answers: Mutex<HashMap<String, Answer>>,
        requests: Mutex<Vec<Recorded>>,
    }

    impl Server {
        fn answer(&self, path: &str, status: u16, body: Value) {
            self.answers.lock().unwrap().insert(
                path.to_owned(),
                (
                    status,
                    "application/json",
                    serde_json::to_vec(&body).unwrap(),
                ),
            );
        }

        fn answer_raw(&self, path: &str, status: u16, ct: &'static str, body: Vec<u8>) {
            self.answers
                .lock()
                .unwrap()
                .insert(path.to_owned(), (status, ct, body));
        }

        fn requests(&self) -> Vec<Recorded> {
            self.requests.lock().unwrap().clone()
        }
    }

    async fn handler(
        State(s): State<Arc<Server>>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let path = uri.path().to_owned();
        s.requests.lock().unwrap().push(Recorded {
            method,
            path: path.clone(),
            auth: headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            content_length: headers
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            body: serde_json::from_slice(&body).ok(),
        });
        match s.answers.lock().unwrap().get(&path).cloned() {
            Some((status, ct, body)) => (
                axum::http::StatusCode::from_u16(status).unwrap(),
                [("content-type", ct)],
                body,
            )
                .into_response(),
            None => (
                axum::http::StatusCode::OK,
                [("content-type", "application/json")],
                "{}",
            )
                .into_response(),
        }
    }

    async fn start() -> (Arc<Server>, HttpLineApi) {
        let server = Arc::new(Server::default());
        let app = axum::Router::new()
            .fallback(handler)
            .with_state(server.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let base = format!("http://{addr}");
        let api = HttpLineApi::with_bases(
            reqwest::Client::new(),
            TOKEN,
            &format!("{base}/"),
            &format!("{base}/data"),
        );
        (server, api)
    }

    fn assert_no_token(e: &LineApiError) {
        let shown = format!("{e} {e:?}");
        assert!(!shown.contains(TOKEN), "token leaked: {shown}");
    }

    #[tokio::test]
    async fn reply_and_push_bodies() {
        let (server, api) = start().await;
        api.reply(
            "rt-1",
            &[
                LineMessage::text("hello"),
                LineMessage::Text {
                    text: "quoted".into(),
                    quote_token: Some("qt".into()),
                },
            ],
        )
        .await
        .unwrap();
        api.push("Cgroup", &[LineMessage::text("pushed")])
            .await
            .unwrap();
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, Method::POST);
        assert_eq!(reqs[0].path, "/v2/bot/message/reply");
        assert_eq!(reqs[0].auth.as_deref(), Some(&*format!("Bearer {TOKEN}")));
        assert_eq!(
            reqs[0].body,
            Some(json!({
                "replyToken": "rt-1",
                "messages": [
                    { "type": "text", "text": "hello" },
                    { "type": "text", "text": "quoted", "quoteToken": "qt" }
                ]
            }))
        );
        assert_eq!(reqs[1].path, "/v2/bot/message/push");
        assert_eq!(
            reqs[1].body,
            Some(json!({ "to": "Cgroup", "messages": [{ "type": "text", "text": "pushed" }] }))
        );
    }

    #[tokio::test]
    async fn loading_and_leave() {
        let (server, api) = start().await;
        api.start_loading(&LoadingTarget {
            user_id: "U1".into(),
            seconds: 60,
        })
        .await
        .unwrap();
        api.leave_group("C9").await.unwrap();
        let reqs = server.requests();
        assert_eq!(reqs[0].path, "/v2/bot/chat/loading/start");
        assert_eq!(
            reqs[0].body,
            Some(json!({ "chatId": "U1", "loadingSeconds": 60 }))
        );
        assert_eq!(reqs[1].method, Method::POST);
        assert_eq!(reqs[1].path, "/v2/bot/group/C9/leave");
        // LINE rejects a bodyless POST without Content-Length (411).
        assert_eq!(reqs[1].content_length.as_deref(), Some("0"));
        // Every POST carries a Content-Length.
        assert!(
            reqs.iter()
                .filter(|r| r.method == Method::POST)
                .all(|r| r.content_length.is_some())
        );
        assert!(
            reqs.iter()
                .all(|r| r.auth.as_deref() == Some(&*format!("Bearer {TOKEN}")))
        );
    }

    #[tokio::test]
    async fn getters_parse_fields() {
        let (server, api) = start().await;
        server.answer(
            "/v2/bot/info",
            200,
            json!({ "userId": "Ubot", "basicId": "@abc", "displayName": "Bot", "chatMode": "bot" }),
        );
        server.answer(
            "/v2/bot/channel/webhook/endpoint",
            200,
            json!({ "endpoint": "https://x/webhooks/line", "active": true }),
        );
        server.answer(
            "/v2/bot/group/C1/summary",
            200,
            json!({ "groupId": "C1", "groupName": "團隊" }),
        );
        server.answer("/v2/bot/group/C1/members/count", 200, json!({ "count": 7 }));
        server.answer(
            "/v2/bot/group/C1/member/U2",
            200,
            json!({ "displayName": "Amy", "userId": "U2" }),
        );
        server.answer(
            "/v2/bot/profile/U3",
            200,
            json!({ "displayName": "Ben", "userId": "U3" }),
        );

        assert_eq!(
            api.bot_info().await.unwrap(),
            BotInfo {
                user_id: "Ubot".into(),
                basic_id: "@abc".into(),
                display_name: "Bot".into()
            }
        );
        assert_eq!(
            api.webhook_endpoint().await.unwrap(),
            "https://x/webhooks/line"
        );
        assert_eq!(api.group_name("C1").await.unwrap(), "團隊");
        assert_eq!(api.group_member_count("C1").await.unwrap(), 7);
        assert_eq!(api.group_member_name("C1", "U2").await.unwrap(), "Amy");
        assert_eq!(api.user_name("U3").await.unwrap(), "Ben");
        assert!(server.requests().iter().all(|r| r.method == Method::GET));
        // A response without the field is an error, not a panic.
        assert!(matches!(
            api.user_name("U404").await,
            Err(LineApiError::Other(_))
        ));
    }

    #[tokio::test]
    async fn path_segments_are_escaped() {
        let (server, api) = start().await;
        let _ = api.user_name("../info").await;
        assert_eq!(server.requests()[0].path, "/v2/bot/profile/..%2Finfo");
    }

    #[tokio::test]
    async fn content_streams_bytes() {
        use futures::TryStreamExt;
        let (server, api) = start().await;
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        server.answer_raw(
            "/data/v2/bot/message/m1/content",
            200,
            "image/jpeg",
            data.clone(),
        );
        let content = api.content("m1").await.unwrap();
        assert_eq!(content.content_length, Some(data.len() as u64));
        assert_eq!(content.content_type.as_deref(), Some("image/jpeg"));
        let chunks: Vec<Bytes> = content.body.try_collect().await.unwrap();
        assert_eq!(chunks.concat(), data);
        let req = &server.requests()[0];
        assert_eq!(req.path, "/data/v2/bot/message/m1/content");
        assert_eq!(req.auth.as_deref(), Some(&*api.bearer()));
        assert_eq!(
            api.content_url("m1"),
            format!("{}/v2/bot/message/m1/content", api.data_base)
        );

        server.answer(
            "/data/v2/bot/message/gone/content",
            404,
            json!({ "message": "Not found" }),
        );
        assert_eq!(
            api.content("gone").await.unwrap_err(),
            LineApiError::NotFound
        );
    }

    #[tokio::test]
    async fn error_mapping() {
        let (server, api) = start().await;
        let msg = [LineMessage::text("x")];

        server.answer(
            "/v2/bot/message/reply",
            400,
            json!({ "message": "Invalid reply token" }),
        );
        assert_eq!(
            api.reply("bad", &msg).await.unwrap_err(),
            LineApiError::InvalidReplyToken
        );

        // 400 elsewhere is not a reply-token problem.
        server.answer(
            "/v2/bot/message/push",
            400,
            json!({ "message": "bad request" }),
        );
        let e = api.push("U", &msg).await.unwrap_err();
        assert_eq!(e, LineApiError::Other("HTTP 400: bad request".into()));

        server.answer(
            "/v2/bot/info",
            401,
            json!({ "message": "Authentication failed" }),
        );
        assert_eq!(
            api.bot_info().await.unwrap_err(),
            LineApiError::InvalidToken
        );

        server.answer(
            "/v2/bot/group/C1/summary",
            404,
            json!({ "message": "Not found" }),
        );
        assert_eq!(
            api.group_name("C1").await.unwrap_err(),
            LineApiError::NotFound
        );

        server.answer(
            "/v2/bot/group/C1/leave",
            429,
            json!({ "message": "Too many" }),
        );
        assert_eq!(
            api.leave_group("C1").await.unwrap_err(),
            LineApiError::RateLimited
        );

        // A server that echoes the token back: the error still hides it.
        server.answer(
            "/v2/bot/chat/loading/start",
            500,
            json!({ "message": format!("boom Bearer {TOKEN}") }),
        );
        let e = api
            .start_loading(&LoadingTarget {
                user_id: "U".into(),
                seconds: 5,
            })
            .await
            .unwrap_err();
        assert!(matches!(&e, LineApiError::Other(t) if t.starts_with("HTTP 500")));
        assert_no_token(&e);

        server.answer_raw(
            "/v2/bot/profile/U5",
            502,
            "text/html",
            b"<html>bad gateway</html>".to_vec(),
        );
        let e = api.user_name("U5").await.unwrap_err();
        assert_eq!(e, LineApiError::Other("HTTP 502".into()));

        server.answer_raw(
            "/v2/bot/profile/U6",
            200,
            "application/json",
            b"not json".to_vec(),
        );
        let e = api.user_name("U6").await.unwrap_err();
        assert!(matches!(e, LineApiError::Other(_)));
        assert_no_token(&e);
    }

    #[tokio::test]
    async fn transport_errors_hide_token_and_url() {
        // Bind and drop a listener to get a port nothing listens on.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let base = format!("http://127.0.0.1:{port}");
        let api = HttpLineApi::with_bases(reqwest::Client::new(), TOKEN, &base, &base);
        let e = api.bot_info().await.unwrap_err();
        assert!(matches!(&e, LineApiError::Other(_)));
        assert_no_token(&e);
        assert!(!format!("{e}").contains(&base), "url leaked: {e}");
        let e = api.content("m1").await.unwrap_err();
        assert_no_token(&e);
        assert!(!format!("{api:?}").contains(TOKEN));
    }
}
