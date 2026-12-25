//! Test helpers: [`FakeLineApi`] records every call and answers from
//! configurable state; [`sign`] and [`webhook_body`] build signed webhook
//! requests.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use async_trait::async_trait;
use base64::Engine;
use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::api::{BotInfo, Content, LineApi, LineApiError, LineMessage, LoadingTarget};

/// One recorded API call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    BotInfo,
    WebhookEndpoint,
    Reply {
        reply_token: String,
        messages: Vec<LineMessage>,
    },
    Push {
        to: String,
        messages: Vec<LineMessage>,
    },
    StartLoading(LoadingTarget),
    GroupName(String),
    GroupMemberCount(String),
    GroupMemberName {
        group_id: String,
        user_id: String,
    },
    UserName(String),
    LeaveGroup(String),
    Content(String),
}

/// Configurable answers of [`FakeLineApi`].
#[derive(Debug, Clone)]
pub struct FakeState {
    pub bot: BotInfo,
    pub webhook_endpoint: String,
    /// `bot_info` fails with this when set.
    pub bot_info_error: Option<LineApiError>,
    /// Reply tokens LINE refuses (`InvalidReplyToken`).
    pub refused_reply_tokens: HashSet<String>,
    /// Push fails with this when set.
    pub push_error: Option<LineApiError>,
    pub group_names: HashMap<String, String>,
    /// Missing: `NotFound`.
    pub member_counts: HashMap<String, u32>,
    /// (group, user) → name; missing: `NotFound`.
    pub member_names: HashMap<(String, String), String>,
    pub user_names: HashMap<String, String>,
    /// Groups whose leave fails with `Other` (others succeed; groups listed
    /// in `gone_groups` answer `NotFound`).
    pub failing_leaves: HashSet<String>,
    pub gone_groups: HashSet<String>,
    /// message id → bytes.
    pub contents: HashMap<String, Vec<u8>>,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            bot: BotInfo {
                user_id: "Ubot".to_owned(),
                basic_id: "@ohmyagent".to_owned(),
                display_name: "oh my agent".to_owned(),
            },
            webhook_endpoint: "https://agents.example.com/webhooks/line".to_owned(),
            bot_info_error: None,
            refused_reply_tokens: HashSet::new(),
            push_error: None,
            group_names: HashMap::new(),
            member_counts: HashMap::new(),
            member_names: HashMap::new(),
            user_names: HashMap::new(),
            failing_leaves: HashSet::new(),
            gone_groups: HashSet::new(),
            contents: HashMap::new(),
        }
    }
}

/// In-memory [`LineApi`].
#[derive(Debug, Default)]
pub struct FakeLineApi {
    pub state: Mutex<FakeState>,
    calls: Mutex<Vec<Call>>,
}

impl FakeLineApi {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_state(state: FakeState) -> Self {
        Self {
            state: Mutex::new(state),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Every call so far, in order.
    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// Forgets the recorded calls.
    pub fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }

    /// Text of every reply and push (in order), with how it was sent.
    pub fn sent_texts(&self) -> Vec<(SentVia, String)> {
        self.calls()
            .into_iter()
            .flat_map(|c| match c {
                Call::Reply { messages, .. } => messages
                    .into_iter()
                    .map(|m| (SentVia::Reply, text_of(&m)))
                    .collect::<Vec<_>>(),
                Call::Push { to, messages } => messages
                    .into_iter()
                    .map(|m| (SentVia::Push(to.clone()), text_of(&m)))
                    .collect(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// Number of push requests.
    pub fn push_count(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| matches!(c, Call::Push { .. }))
            .count()
    }

    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }
}

/// How a text was delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SentVia {
    Reply,
    Push(String),
}

fn text_of(m: &LineMessage) -> String {
    match m {
        LineMessage::Text { text, .. } => text.clone(),
    }
}

#[async_trait]
impl LineApi for FakeLineApi {
    async fn bot_info(&self) -> Result<BotInfo, LineApiError> {
        self.record(Call::BotInfo);
        let s = self.state.lock().unwrap();
        match &s.bot_info_error {
            Some(e) => Err(e.clone()),
            None => Ok(s.bot.clone()),
        }
    }

    async fn webhook_endpoint(&self) -> Result<String, LineApiError> {
        self.record(Call::WebhookEndpoint);
        Ok(self.state.lock().unwrap().webhook_endpoint.clone())
    }

    async fn reply(&self, reply_token: &str, messages: &[LineMessage]) -> Result<(), LineApiError> {
        assert!(
            (1..=5).contains(&messages.len()),
            "reply with {} messages",
            messages.len()
        );
        let refused = self
            .state
            .lock()
            .unwrap()
            .refused_reply_tokens
            .contains(reply_token);
        if refused {
            // A refused reply delivers nothing; not recorded as sent.
            return Err(LineApiError::InvalidReplyToken);
        }
        self.record(Call::Reply {
            reply_token: reply_token.to_owned(),
            messages: messages.to_vec(),
        });
        Ok(())
    }

    async fn push(&self, to: &str, messages: &[LineMessage]) -> Result<(), LineApiError> {
        assert!(
            (1..=5).contains(&messages.len()),
            "push with {} messages",
            messages.len()
        );
        if let Some(e) = self.state.lock().unwrap().push_error.clone() {
            return Err(e);
        }
        self.record(Call::Push {
            to: to.to_owned(),
            messages: messages.to_vec(),
        });
        Ok(())
    }

    async fn start_loading(&self, target: &LoadingTarget) -> Result<(), LineApiError> {
        self.record(Call::StartLoading(target.clone()));
        Ok(())
    }

    async fn group_name(&self, group_id: &str) -> Result<String, LineApiError> {
        self.record(Call::GroupName(group_id.to_owned()));
        self.state
            .lock()
            .unwrap()
            .group_names
            .get(group_id)
            .cloned()
            .ok_or(LineApiError::NotFound)
    }

    async fn group_member_count(&self, group_id: &str) -> Result<u32, LineApiError> {
        self.record(Call::GroupMemberCount(group_id.to_owned()));
        self.state
            .lock()
            .unwrap()
            .member_counts
            .get(group_id)
            .copied()
            .ok_or(LineApiError::NotFound)
    }

    async fn group_member_name(
        &self,
        group_id: &str,
        user_id: &str,
    ) -> Result<String, LineApiError> {
        self.record(Call::GroupMemberName {
            group_id: group_id.to_owned(),
            user_id: user_id.to_owned(),
        });
        self.state
            .lock()
            .unwrap()
            .member_names
            .get(&(group_id.to_owned(), user_id.to_owned()))
            .cloned()
            .ok_or(LineApiError::NotFound)
    }

    async fn user_name(&self, user_id: &str) -> Result<String, LineApiError> {
        self.record(Call::UserName(user_id.to_owned()));
        self.state
            .lock()
            .unwrap()
            .user_names
            .get(user_id)
            .cloned()
            .ok_or(LineApiError::NotFound)
    }

    async fn leave_group(&self, group_id: &str) -> Result<(), LineApiError> {
        self.record(Call::LeaveGroup(group_id.to_owned()));
        let s = self.state.lock().unwrap();
        if s.failing_leaves.contains(group_id) {
            Err(LineApiError::Other("leave failed".into()))
        } else if s.gone_groups.contains(group_id) {
            Err(LineApiError::NotFound)
        } else {
            Ok(())
        }
    }

    async fn content(&self, message_id: &str) -> Result<Content, LineApiError> {
        self.record(Call::Content(message_id.to_owned()));
        let bytes = self
            .state
            .lock()
            .unwrap()
            .contents
            .get(message_id)
            .cloned()
            .ok_or(LineApiError::NotFound)?;
        let len = bytes.len() as u64;
        Ok(Content {
            content_length: Some(len),
            content_type: Some("application/octet-stream".to_owned()),
            body: Box::pin(futures::stream::once(async move { Ok(Bytes::from(bytes)) })),
        })
    }
}

/// `X-Line-Signature` of `body` under `secret`.
pub fn sign(secret: &[u8], body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("any key length");
    mac.update(body);
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

/// A webhook body with `events` (raw JSON event objects).
pub fn webhook_body(events: &[serde_json::Value]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "destination": "Ubot",
        "events": events,
    }))
    .expect("json")
}

/// `raw` (one event's JSON, as the [`json`] builders make it) as the
/// webhook saves it to the inbound queue, for tests that put events in the
/// store directly.
pub fn saved_event(raw: &serde_json::Value) -> agents_store::NewInboundEvent {
    let payload = raw.to_string();
    let event = crate::events::parse_stored_event(&payload).expect("a valid LINE event");
    crate::webhook::to_inbound(&event, &payload)
}

/// `raw` as the consumer hands it to the dispatcher: claimed, saved by the
/// ingress at `received_at`.
pub fn inbound(
    raw: &serde_json::Value,
    received_at: chrono::DateTime<chrono::Utc>,
) -> agents_core::inbound::InboundEvent {
    let saved = saved_event(raw);
    agents_core::inbound::InboundEvent {
        id: saved.id,
        kind: saved.kind,
        connection: saved.connection,
        chat_key: saved.chat_key,
        event_ts_ms: saved.event_ts_ms,
        received_at,
        payload_v: saved.payload_v,
        payload: saved.payload,
    }
}

/// Raw JSON builders for the events the platform handles, in LINE's
/// format (for webhook and dispatch tests).
pub mod json {
    use serde_json::{Value, json};

    /// `event` with its `timestamp` set to `timestamp_ms`.
    pub fn at(mut event: Value, timestamp_ms: i64) -> Value {
        event["timestamp"] = json!(timestamp_ms);
        event
    }

    fn base(id: &str, source: Value) -> Value {
        json!({
            "webhookEventId": id,
            "timestamp": 1_762_560_000_000_i64,
            "deliveryContext": { "isRedelivery": false },
            "mode": "active",
            "source": source,
        })
    }

    pub fn group_source(group_id: &str, user_id: &str) -> Value {
        json!({ "type": "group", "groupId": group_id, "userId": user_id })
    }

    pub fn user_source(user_id: &str) -> Value {
        json!({ "type": "user", "userId": user_id })
    }

    fn merge(mut a: Value, b: Value) -> Value {
        if let (Value::Object(a), Value::Object(b)) = (&mut a, b) {
            a.extend(b);
        }
        a
    }

    /// A text message; `mention_self_at` marks `@OA` at that (UTF-16)
    /// index and length as a mention of the bot (`isSelf`).
    pub fn text(
        id: &str,
        source: Value,
        message_id: &str,
        reply_token: &str,
        text: &str,
        mention_self_at: Option<(usize, usize)>,
    ) -> Value {
        let mut message = json!({
            "type": "text",
            "id": message_id,
            "quoteToken": format!("q-{message_id}"),
            "text": text,
        });
        if let Some((index, length)) = mention_self_at {
            message["mention"] = json!({
                "mentionees": [{
                    "index": index, "length": length, "type": "user",
                    "userId": "Ubot", "isSelf": true
                }]
            });
        }
        merge(
            base(id, source),
            json!({ "type": "message", "replyToken": reply_token, "message": message }),
        )
    }

    pub fn image(id: &str, source: Value, message_id: &str, reply_token: &str) -> Value {
        merge(
            base(id, source),
            json!({
                "type": "message", "replyToken": reply_token,
                "message": { "type": "image", "id": message_id, "quoteToken": format!("q-{message_id}"),
                             "contentProvider": { "type": "line" } }
            }),
        )
    }

    pub fn file(
        id: &str,
        source: Value,
        message_id: &str,
        reply_token: &str,
        name: &str,
        size: u64,
    ) -> Value {
        merge(
            base(id, source),
            json!({
                "type": "message", "replyToken": reply_token,
                "message": { "type": "file", "id": message_id, "fileName": name, "fileSize": size }
            }),
        )
    }

    pub fn join(id: &str, group_id: &str, reply_token: &str) -> Value {
        merge(
            base(id, json!({ "type": "group", "groupId": group_id })),
            json!({ "type": "join", "replyToken": reply_token }),
        )
    }

    pub fn leave(id: &str, group_id: &str) -> Value {
        merge(
            base(id, json!({ "type": "group", "groupId": group_id })),
            json!({ "type": "leave" }),
        )
    }

    pub fn follow(id: &str, user_id: &str, reply_token: &str) -> Value {
        merge(
            base(id, user_source(user_id)),
            json!({ "type": "follow", "replyToken": reply_token, "follow": { "isUnblocked": false } }),
        )
    }
}
