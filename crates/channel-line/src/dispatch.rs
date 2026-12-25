//! What each LINE event does (line-channel and line-direct-messages
//! specs). [`Dispatcher::handle_claimed`] does the quick, ordered part of an
//! event (resolution, codes, buffering, notices, reply-token bookkeeping)
//! and spawns the run itself, so the events of one chat keep their order
//! (an image followed by a mention) while runs proceed concurrently.
//!
//! Inbound messages handed to the tenant's [`InboundHandler`]:
//!
//! | chat  | `channel_key`  | `conversation_key` | route          | author id              |
//! |-------|----------------|--------------------|----------------|------------------------|
//! | group | group id       | group id           | `Bound`        | `line:<LINE user id>`  |
//! | 1:1   | [`crate::DM_CHANNEL_KEY`] | person id | `OwnerDirect` | person id |
//!
//! A 1:1 chat belongs to the person the LINE user is bound to
//! (console-line-login); for people who existed before accounts the person
//! id is their former Discord user id, so their 1:1 conversations go on.
//!
//! `message_id` is the LINE message id; attachments are
//! `line-content:<message id>` URLs (see [`crate::CONTENT_SCHEME`]).
//!
//! Platform notices (unclaimed group, unbound user, code results,
//! `/new` confirmations) are sent with the event's reply token only, never
//! pushed; [`NoticeLimiter`] keeps the unclaimed / unlinked notices to one
//! per chat per day.
//!
//! Saved events (inbound-ingress-split D3-D5): the webhook saves every
//! event to the inbound queue; the worker's consumer claims each one (per
//! chat, at most once), skips old ones, and hands the rest to the
//! [`InboundDispatch`] implementation of [`Dispatcher`], which parses the
//! saved payload and handles it with the time it waited, so a late event's
//! reply token is known to be old (reply first, push fallback). The
//! consumer also calls [`InboundDispatch::sweep`] about once a minute.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_core::TenantId;
use agents_core::channel::{
    Attachment, Author, ConversationRef, InboundHandler, InboundMessage, InboundRoute, MessageRef,
};
use agents_core::inbound::{DispatchOutcome, InboundDispatch, InboundEvent};
use agents_store::{DEFAULT_LINE_KEYWORD, GroupRedeem, Store, normalize_line_code};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::task::JoinHandle;

use crate::api::{LineApi, LineMessage};
use crate::buffer::{AttachmentBuffer, BufferKey, Buffered};
use crate::departures::Departures;
use crate::events::{
    AttachmentKind, EventKind, LineEvent, MessageContent, Source, parse_stored_event,
};
use crate::keyword::strip_keyword;
use crate::replies::{PendingReplies, PendingReply};
use crate::resolver::{LineResolver, UserResolution};

/// Interval between unclaimed-group / unlinked-user notices per chat.
pub const NOTICE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Fallback names when LINE does not tell (no consent, API error).
const UNKNOWN_USER_NAME: &str = "LINE user";
const UNKNOWN_GROUP_NAME: &str = "LINE group";

/// The tenant-scoped inbound handlers (the platform's chat handler).
pub trait TenantHandlers: Send + Sync {
    fn handler(&self, tenant: TenantId) -> Arc<dyn InboundHandler>;
}

/// At most one notice per key per interval.
#[derive(Debug)]
pub struct NoticeLimiter {
    interval: Duration,
    last: Mutex<HashMap<String, Instant>>,
}

impl NoticeLimiter {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: Mutex::new(HashMap::new()),
        }
    }

    /// `true` (and records `now`) if `key` had no notice within the
    /// interval.
    pub fn allow(&self, key: &str, now: Instant) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = last.get(key)
            && now.saturating_duration_since(*at) < self.interval
        {
            return false;
        }
        last.insert(key.to_owned(), now);
        true
    }

    /// Forgets keys whose last notice is older than the interval.
    pub(crate) fn sweep(&self, now: Instant) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        last.retain(|_, at| now.saturating_duration_since(*at) < self.interval);
    }
}

pub struct DispatchDeps {
    pub api: Arc<dyn LineApi>,
    pub store: Store,
    pub resolver: Arc<dyn LineResolver>,
    pub handlers: Arc<dyn TenantHandlers>,
    pub buffer: Arc<AttachmentBuffer>,
    pub replies: Arc<PendingReplies>,
    pub notices: Arc<NoticeLimiter>,
    pub departures: Arc<Departures>,
    /// `[line] max_groups`.
    pub max_groups: u32,
    /// `[line] max_groups_per_tenant`.
    pub max_groups_per_tenant: u32,
    /// Base URL of the console, for links in notices.
    pub console_url: String,
    /// Wall clock for code expiry and lockout (tests fix it). The time an
    /// event waited uses the real clock, like the ingress that saved it.
    pub now: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
}

pub struct Dispatcher {
    deps: DispatchDeps,
}

/// A message event's fields, unpacked.
struct Msg {
    message_id: String,
    reply_token: Option<String>,
    quote_token: Option<String>,
    content: MessageContent,
    /// How long ago the platform received the event: the reply token is
    /// that much older.
    waited: Duration,
}

/// Name of an event kind for logs.
fn event_kind_name(kind: &EventKind) -> &'static str {
    match kind {
        EventKind::Message { content, .. } => match content {
            MessageContent::Text { mentions_self, .. } if *mentions_self => "message:text+mention",
            MessageContent::Text { .. } => "message:text",
            MessageContent::Attachment { .. } => "message:attachment",
            MessageContent::Other => "message:other",
        },
        EventKind::Join { .. } => "join",
        EventKind::Leave => "leave",
        EventKind::Follow { .. } => "follow",
        EventKind::Unfollow => "unfollow",
        EventKind::Other => "other",
    }
}

#[async_trait]
impl InboundDispatch for Dispatcher {
    /// Parses the saved payload (format [`crate::webhook::PAYLOAD_V`]: the
    /// event's raw JSON) and handles it with the time it waited since the
    /// ingress saved it. The run, if any, stays spawned.
    async fn dispatch(&self, event: InboundEvent) -> DispatchOutcome {
        if event.payload_v != crate::webhook::PAYLOAD_V {
            tracing::warn!(
                id = %event.id,
                payload_v = event.payload_v,
                "LINE event with an unknown payload version; skipped"
            );
            return DispatchOutcome::Skipped("unknown_payload_version");
        }
        let line_event = match parse_stored_event(&event.payload) {
            Ok(e) => e,
            Err(reason) => {
                tracing::warn!(
                    id = %event.id,
                    reason,
                    "a saved LINE event could not be parsed; skipped"
                );
                return DispatchOutcome::Skipped("bad_payload");
            }
        };
        let waited = (Utc::now() - event.received_at)
            .to_std()
            .unwrap_or(Duration::ZERO);
        let _run = self.handle_claimed(line_event, waited).await;
        DispatchOutcome::Done
    }

    async fn sweep(&self) {
        self.sweep_at(Instant::now());
    }
}

impl Dispatcher {
    pub fn new(deps: DispatchDeps) -> Self {
        Self { deps }
    }

    /// Handles one event received just now. Returns the spawned run (a
    /// message handed to a tenant's handler, or a `/new` reset), if any;
    /// everything else is done before this returns.
    pub async fn handle(&self, event: LineEvent) -> Option<JoinHandle<()>> {
        self.handle_claimed(event, Duration::ZERO).await
    }

    /// Handles one event the platform received `waited` ago (its reply
    /// token is that old: still tried first, pushed instead when refused).
    /// Like [`Dispatcher::handle`] otherwise.
    pub async fn handle_claimed(
        &self,
        event: LineEvent,
        waited: Duration,
    ) -> Option<JoinHandle<()>> {
        // Kind and chat type only: no user ids, no text.
        let kind = event_kind_name(&event.kind);
        let source = match &event.source {
            Source::User { .. } => "user",
            Source::Group { .. } => "group",
            Source::Room => "room",
        };
        tracing::debug!(
            kind,
            source,
            redelivery = event.is_redelivery,
            waited_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
            "LINE event"
        );
        match event.source {
            Source::Group { group_id, user_id } => match event.kind {
                EventKind::Join { reply_token } => {
                    self.group_joined(&group_id, reply_token).await;
                    None
                }
                EventKind::Leave => {
                    self.group_left(&group_id).await;
                    None
                }
                EventKind::Message {
                    message_id,
                    reply_token,
                    quote_token,
                    content,
                } => {
                    let msg = Msg {
                        message_id,
                        reply_token,
                        quote_token,
                        content,
                        waited,
                    };
                    self.group_message(&group_id, user_id.as_deref(), msg).await
                }
                _ => None,
            },
            Source::User { user_id } => match event.kind {
                EventKind::Follow { reply_token } => {
                    self.followed(&user_id, reply_token).await;
                    None
                }
                EventKind::Message {
                    message_id,
                    reply_token,
                    quote_token,
                    content,
                } => {
                    let msg = Msg {
                        message_id,
                        reply_token,
                        quote_token,
                        content,
                        waited,
                    };
                    self.direct_message(&user_id, msg).await
                }
                _ => None,
            },
            Source::Room => None,
        }
    }

    /// Expires buffered attachments, pending reply tokens and notice-limiter
    /// entries as of `now`.
    pub fn sweep_at(&self, now: Instant) {
        self.deps.buffer.sweep(now);
        self.deps.replies.sweep(now);
        self.deps.notices.sweep(now);
    }

    // ----- groups -------------------------------------------------------

    async fn group_joined(&self, group_id: &str, reply_token: Option<String>) {
        if self.deps.resolver.group_tenant(group_id).await.is_some() {
            return;
        }
        self.reply(reply_token.as_deref(), self.claim_instructions())
            .await;
    }

    async fn group_left(&self, group_id: &str) {
        match self
            .deps
            .store
            .operator()
            .remove_line_claim_by_group(group_id)
            .await
        {
            Ok(Some(_)) => tracing::info!(group_id, "LINE OA removed from a claimed group"),
            Ok(None) => {}
            Err(e) => tracing::warn!(group_id, error = %e, "removing a LINE group claim failed"),
        }
    }

    async fn group_message(
        &self,
        group_id: &str,
        user_id: Option<&str>,
        msg: Msg,
    ) -> Option<JoinHandle<()>> {
        let text = match msg.content {
            MessageContent::Attachment {
                kind,
                file_name,
                file_size,
            } => {
                // Attachments cannot trigger: keep it for the sender's next
                // trigger (only when LINE names the sender).
                if let Some(user_id) = user_id {
                    self.deps.buffer.push(
                        BufferKey {
                            chat_id: group_id.to_owned(),
                            sender: user_id.to_owned(),
                        },
                        Buffered {
                            message_id: msg.message_id,
                            kind,
                            file_name,
                            file_size,
                            received: Instant::now(),
                        },
                    );
                }
                return None;
            }
            MessageContent::Other => return None,
            MessageContent::Text {
                text,
                text_without_self_mention,
                mentions_self,
            } => {
                if mentions_self {
                    text_without_self_mention
                } else {
                    // The keyword of the group's tenant (`oma` while
                    // unclaimed; none for a suspended tenant). Text that does
                    // not start with it is never stored, logged or answered.
                    let keyword = self.deps.resolver.group_keyword(group_id).await?;
                    strip_keyword(&text, &keyword)?.to_owned()
                }
            }
        };
        let reply_token = msg.reply_token.as_deref();

        if normalize_line_code(&text).is_some() {
            self.claim(group_id, &text, reply_token).await;
            return None;
        }
        if !self.deps.resolver.group_claimed(group_id).await {
            if reply_token.is_some()
                && self
                    .deps
                    .notices
                    .allow(&format!("group:{group_id}"), Instant::now())
            {
                self.reply(reply_token, self.claim_instructions()).await;
            }
            return None;
        }
        // Claimed, but by a suspended or deleting tenant: silence.
        let tenant = self.deps.resolver.group_tenant(group_id).await?;
        let handler = self.deps.handlers.handler(tenant);
        let conversation = ConversationRef {
            channel_kind: crate::KIND.to_owned(),
            channel_key: group_id.to_owned(),
            conversation_key: group_id.to_owned(),
        };

        if is_new_command(&text) {
            let run = tokio::spawn(async move {
                if let Err(e) = handler.reset_conversation(conversation).await {
                    tracing::warn!(error = %e, "resetting a LINE group conversation failed");
                }
            });
            self.reply(reply_token, NEW_CONVERSATION.to_owned()).await;
            return Some(run);
        }

        let display_name = match user_id {
            Some(uid) => self
                .deps
                .api
                .group_member_name(group_id, uid)
                .await
                .unwrap_or_else(|_| UNKNOWN_USER_NAME.to_owned()),
            None => UNKNOWN_USER_NAME.to_owned(),
        };
        let attachments = match user_id {
            Some(uid) => self.take_attachments(group_id, uid),
            None => Vec::new(),
        };
        let inbound = InboundMessage {
            conversation,
            route: InboundRoute::Bound,
            message_id: msg.message_id.clone(),
            source: MessageRef {
                channel_kind: crate::KIND.to_owned(),
                channel_key: group_id.to_owned(),
                message_id: msg.message_id,
            },
            author: Author {
                id: format!("line:{}", user_id.unwrap_or("unknown")),
                display_name,
            },
            text,
            attachments,
        };
        self.put_reply(group_id, msg.reply_token, msg.quote_token, msg.waited);
        Some(agents_core::order::spawn_handle(handler, inbound))
    }

    async fn claim(&self, group_id: &str, input: &str, reply_token: Option<&str>) {
        let group_name = self
            .deps
            .api
            .group_name(group_id)
            .await
            .unwrap_or_else(|_| UNKNOWN_GROUP_NAME.to_owned());
        let outcome = self
            .deps
            .store
            .operator()
            .redeem_group_code(
                input,
                group_id,
                &group_name,
                self.deps.max_groups,
                self.deps.max_groups_per_tenant,
                (self.deps.now)(),
            )
            .await;
        let outcome = match outcome {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(group_id, error = %e, "redeeming a LINE claim code failed");
                self.reply(reply_token, TRY_LATER.to_owned()).await;
                return;
            }
        };
        let (text, leave) = match outcome {
            GroupRedeem::Claimed { tenant } => {
                let name = self.workspace_name(tenant).await;
                let kw = self.tenant_keyword(tenant).await;
                (
                    format!(
                        "認領成功：這個群組已連結到工作區「{name}」。在群組中 @ 我，\
                         或以「{kw} 」開頭傳訊息（例如「{kw} 你好」），就能使用工作區的 Agent。\n\
                         Claimed: this group is now connected to the workspace \"{name}\". \
                         Mention me, or start a message with \"{kw} \", to talk to the workspace's agent."
                    ),
                    false,
                )
            }
            GroupRedeem::AlreadyOwned { tenant } => {
                let name = self.workspace_name(tenant).await;
                (
                    format!(
                        "這個群組已經連結到工作區「{name}」。\n\
                         This group is already connected to the workspace \"{name}\"."
                    ),
                    false,
                )
            }
            GroupRedeem::TakenByOther => (
                "這個群組已由其他工作區使用，無法認領。\n\
                 This group is already used by another workspace."
                    .to_owned(),
                false,
            ),
            GroupRedeem::TenantLimit { .. } => (
                "這個工作區認領的群組已達上限，我將離開這個群組。\n\
                 This workspace has reached its group limit; leaving this group."
                    .to_owned(),
                true,
            ),
            GroupRedeem::Capacity => (
                "平台目前的群組名額已滿，我將離開這個群組。\n\
                 The platform has no group slots left; leaving this group."
                    .to_owned(),
                true,
            ),
            GroupRedeem::Invalid => (
                format!(
                    "認領碼無效或已過期，請到 console 的 LINE 頁面重新產生。\n{}\n\
                     The claim code is invalid or expired; generate a new one on the console's LINE page.",
                    self.deps.console_url
                ),
                false,
            ),
            GroupRedeem::Locked => (
                "嘗試次數過多，請 15 分鐘後再試。\n\
                 Too many attempts; try again in 15 minutes."
                    .to_owned(),
                false,
            ),
        };
        self.reply(reply_token, text).await;
        if leave && let Err(e) = self.deps.api.leave_group(group_id).await {
            tracing::warn!(group_id, error = %e, "leaving a LINE group after a refused claim failed");
        }
    }

    fn claim_instructions(&self) -> String {
        format!(
            "這個群組還沒有連結到工作區。請工作區的管理者到 console 的 LINE 頁面產生認領碼，\
             再在群組中 @ 我並附上認領碼，或傳送「{kw} 認領碼」（例如「{kw} ABCD-EFGH」）。\n{}\n\
             This group is not connected to a workspace yet: an admin generates a claim code \
             on the console's LINE page, then mentions me here with the code, or sends \
             \"{kw} <code>\".",
            self.deps.console_url,
            kw = DEFAULT_LINE_KEYWORD,
        )
    }

    /// The tenant's group trigger keyword; the default on a lookup error
    /// (only used in replies).
    async fn tenant_keyword(&self, tenant: TenantId) -> String {
        match self.deps.store.tenant(tenant).line_trigger_keyword().await {
            Ok(k) => k.unwrap_or_else(|| DEFAULT_LINE_KEYWORD.to_owned()),
            Err(e) => {
                tracing::warn!(%tenant, error = %e, "line: trigger keyword lookup failed");
                DEFAULT_LINE_KEYWORD.to_owned()
            }
        }
    }

    // ----- 1:1 ----------------------------------------------------------

    async fn followed(&self, user_id: &str, reply_token: Option<String>) {
        if self.deps.resolver.user(user_id).await == UserResolution::Unlinked {
            self.unlinked_notice(user_id, reply_token.as_deref()).await;
        }
    }

    async fn direct_message(&self, user_id: &str, msg: Msg) -> Option<JoinHandle<()>> {
        let reply_token = msg.reply_token.as_deref();
        // Link codes are retired (console-line-login): a code is an
        // ordinary message now.
        let (tenant, person) = match self.deps.resolver.user(user_id).await {
            UserResolution::Owner { tenant, person } => (tenant, person),
            UserResolution::Unlinked => {
                self.unlinked_notice(user_id, reply_token).await;
                return None;
            }
            UserResolution::Inactive => return None,
            UserResolution::NotOwner => {
                if reply_token.is_some()
                    && self
                        .deps
                        .notices
                        .allow(&format!("not-owner:{user_id}"), Instant::now())
                {
                    self.reply(reply_token, NO_PERMISSION.to_owned()).await;
                }
                return None;
            }
            UserResolution::NeedsChoice => {
                if reply_token.is_some()
                    && self
                        .deps
                        .notices
                        .allow(&format!("choose:{user_id}"), Instant::now())
                {
                    let text = format!(
                        "你是多個工作區的 owner，請先到 console 的工作區清單選擇私訊工作區。\n{}/console/workspaces#dm-workspace\n\
                         You own several workspaces: choose the one for direct messages on the console first.",
                        self.deps.console_url.trim_end_matches('/')
                    );
                    self.reply(reply_token, text).await;
                }
                return None;
            }
        };

        let text = match msg.content {
            MessageContent::Attachment {
                kind,
                file_name,
                file_size,
            } => {
                // Carried by the owner's next text message.
                self.deps.buffer.push(
                    BufferKey {
                        chat_id: user_id.to_owned(),
                        sender: user_id.to_owned(),
                    },
                    Buffered {
                        message_id: msg.message_id,
                        kind,
                        file_name,
                        file_size,
                        received: Instant::now(),
                    },
                );
                return None;
            }
            MessageContent::Other => return None,
            MessageContent::Text { text, .. } => text,
        };

        let handler = self.deps.handlers.handler(tenant);
        let author = Author {
            id: person.clone(),
            display_name: self
                .deps
                .api
                .user_name(user_id)
                .await
                .unwrap_or_else(|_| UNKNOWN_USER_NAME.to_owned()),
        };
        let conversation = ConversationRef {
            channel_kind: crate::KIND.to_owned(),
            channel_key: crate::DM_CHANNEL_KEY.to_owned(),
            conversation_key: person,
        };

        if is_new_command(&text) {
            let run = tokio::spawn(async move {
                if let Err(e) = handler
                    .reset_direct_conversation(&author, conversation)
                    .await
                {
                    tracing::warn!(error = %e, "resetting a LINE 1:1 conversation failed");
                }
            });
            self.reply(reply_token, NEW_CONVERSATION.to_owned()).await;
            return Some(run);
        }

        let inbound = InboundMessage {
            conversation,
            route: InboundRoute::OwnerDirect,
            message_id: msg.message_id.clone(),
            source: MessageRef {
                channel_kind: crate::KIND.to_owned(),
                channel_key: crate::DM_CHANNEL_KEY.to_owned(),
                message_id: msg.message_id,
            },
            author,
            text: text.trim().to_owned(),
            attachments: self.take_attachments(user_id, user_id),
        };
        self.put_reply(user_id, msg.reply_token, msg.quote_token, msg.waited);
        Some(agents_core::order::spawn_handle(handler, inbound))
    }

    async fn unlinked_notice(&self, user_id: &str, reply_token: Option<&str>) {
        if reply_token.is_none()
            || !self
                .deps
                .notices
                .allow(&format!("user:{user_id}"), Instant::now())
        {
            return;
        }
        let text = format!(
            "我是工作區的 AI 同事。要在一對一聊天中交辦，請用 LINE 登入 console（或在帳號頁綁定 LINE）；\
             團隊也可以在已認領的群組中 @ 我。\n{}\n\
             I am a workspace's AI coworker. To hand me work here, sign in to the console with LINE \
             (or bind LINE on your account page).",
            self.deps.console_url
        );
        self.reply(reply_token, text).await;
    }

    // ----- shared -------------------------------------------------------

    fn take_attachments(&self, chat_id: &str, sender: &str) -> Vec<Attachment> {
        let key = BufferKey {
            chat_id: chat_id.to_owned(),
            sender: sender.to_owned(),
        };
        self.deps
            .buffer
            .take(&key, Instant::now())
            .into_iter()
            .map(to_attachment)
            .collect()
    }

    /// Remembers the event's reply token. A replayed event's token is as old
    /// as the event (`waited`); it is still tried first, and pushed instead
    /// when LINE refuses it (line-reply-first).
    fn put_reply(
        &self,
        chat_id: &str,
        reply_token: Option<String>,
        quote_token: Option<String>,
        waited: Duration,
    ) {
        if let Some(reply_token) = reply_token {
            let now = Instant::now();
            self.deps.replies.put(
                chat_id,
                PendingReply {
                    reply_token,
                    quote_token,
                    received: now.checked_sub(waited).unwrap_or(now),
                },
            );
        }
    }

    async fn workspace_name(&self, tenant: TenantId) -> String {
        match self.deps.store.operator().tenant(tenant).await {
            Ok(Some(t)) => t.name,
            Ok(None) => "?".to_owned(),
            Err(e) => {
                tracing::warn!(error = %e, "looking up a workspace name failed");
                "?".to_owned()
            }
        }
    }

    /// Sends a platform notice with the event's reply token; without one,
    /// nothing is sent (notices are never pushed).
    async fn reply(&self, reply_token: Option<&str>, text: String) {
        let Some(token) = reply_token else {
            return;
        };
        if let Err(e) = self.deps.api.reply(token, &[LineMessage::text(text)]).await {
            tracing::warn!(error = %e, "sending a LINE notice failed");
        }
    }
}

const NEW_CONVERSATION: &str = "已開始新的對話，之後的訊息不會包含先前的內容。\n\
                                Started a new conversation.";
const NO_PERMISSION: &str = "你目前不是任何工作區的 owner，沒有權限使用 1:1 對話。\n\
                             You have no permission: only workspace owners can chat here.";
const TRY_LATER: &str = "暫時無法處理，請稍後再試。\nSomething went wrong; please try again later.";

/// `/new`, trimmed, any case.
fn is_new_command(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("/new")
}

fn kind_name(kind: AttachmentKind) -> &'static str {
    match kind {
        AttachmentKind::Image => "image",
        AttachmentKind::Video => "video",
        AttachmentKind::Audio => "audio",
        AttachmentKind::File => "file",
    }
}

fn to_attachment(b: Buffered) -> Attachment {
    let filename = b.file_name.clone().unwrap_or_else(|| {
        format!(
            "{}-{}.{}",
            kind_name(b.kind),
            b.message_id,
            b.kind.default_extension()
        )
    });
    Attachment {
        filename,
        url: format!("{}{}", crate::CONTENT_SCHEME, b.message_id),
        size: b.file_size.unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use agents_core::TenantRole;
    use agents_core::channel::ChannelError;
    use agents_store::LineCodeKind;
    use async_trait::async_trait;
    use serde_json::Value;

    use super::*;
    use crate::events::parse_events;
    use crate::resolver::StoreLineResolver;
    use crate::testing::{Call, FakeLineApi, FakeState, inbound, json as j, webhook_body};

    const CONSOLE: &str = "https://agents.example.com";

    fn t0() -> DateTime<Utc> {
        "2026-11-08T10:00:00Z".parse().unwrap()
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Seen {
        Handle(TenantId, InboundMessage),
        Reset(TenantId, ConversationRef),
        ResetDirect(TenantId, Author, ConversationRef),
    }

    #[derive(Default)]
    struct Recorder {
        seen: StdMutex<Vec<Seen>>,
    }

    impl Recorder {
        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    struct TenantHandler {
        tenant: TenantId,
        rec: Arc<Recorder>,
    }

    #[async_trait]
    impl InboundHandler for TenantHandler {
        async fn handle(&self, msg: InboundMessage) {
            self.rec
                .seen
                .lock()
                .unwrap()
                .push(Seen::Handle(self.tenant, msg));
        }

        async fn reset_direct_conversation(
            &self,
            owner: &Author,
            conversation: ConversationRef,
        ) -> Result<(), ChannelError> {
            self.rec.seen.lock().unwrap().push(Seen::ResetDirect(
                self.tenant,
                owner.clone(),
                conversation,
            ));
            Ok(())
        }

        async fn reset_conversation(
            &self,
            conversation: ConversationRef,
        ) -> Result<(), ChannelError> {
            self.rec
                .seen
                .lock()
                .unwrap()
                .push(Seen::Reset(self.tenant, conversation));
            Ok(())
        }
    }

    struct Handlers(Arc<Recorder>);

    impl TenantHandlers for Handlers {
        fn handler(&self, tenant: TenantId) -> Arc<dyn InboundHandler> {
            Arc::new(TenantHandler {
                tenant,
                rec: self.0.clone(),
            })
        }
    }

    struct Env {
        store: Store,
        api: Arc<FakeLineApi>,
        rec: Arc<Recorder>,
        buffer: Arc<AttachmentBuffer>,
        replies: Arc<PendingReplies>,
        d: Dispatcher,
    }

    async fn env_with(per_tenant: u32) -> Env {
        env_on(Store::open_in_memory().await.unwrap(), per_tenant)
    }

    fn env_on(store: Store, per_tenant: u32) -> Env {
        let mut state = FakeState::default();
        state.group_names.insert("G1".into(), "Team G1".into());
        state
            .member_names
            .insert(("G1".into(), "Uu".into()), "Alice".into());
        state
            .user_names
            .insert("Uowner".into(), "Owner LINE".into());
        let api = Arc::new(FakeLineApi::with_state(state));
        let rec = Arc::new(Recorder::default());
        let buffer = Arc::new(AttachmentBuffer::new(
            crate::buffer::BUFFER_TTL,
            crate::buffer::BUFFER_MAX_PER_KEY,
        ));
        let replies = Arc::new(PendingReplies::new(Duration::from_secs(50)));
        let d = Dispatcher::new(DispatchDeps {
            api: api.clone(),
            store: store.clone(),
            resolver: Arc::new(StoreLineResolver::new(store.clone())),
            handlers: Arc::new(Handlers(rec.clone())),
            buffer: buffer.clone(),
            replies: replies.clone(),
            notices: Arc::new(NoticeLimiter::new(NOTICE_INTERVAL)),
            departures: Arc::new(Departures::new(store.clone(), api.clone())),
            max_groups: 100,
            max_groups_per_tenant: per_tenant,
            console_url: CONSOLE.to_owned(),
            now: Arc::new(t0),
        });
        Env {
            store,
            api,
            rec,
            buffer,
            replies,
            d,
        }
    }

    async fn env() -> Env {
        env_with(20).await
    }

    fn ev(v: Value) -> LineEvent {
        let mut events = parse_events(&webhook_body(&[v])).unwrap();
        assert_eq!(events.len(), 1);
        events.remove(0)
    }

    impl Env {
        async fn tenant(&self, name: &str, owner: &str) -> TenantId {
            self.store
                .operator()
                .create_tenant(name, owner)
                .await
                .unwrap()
                .id
        }

        async fn code(&self, t: TenantId, kind: LineCodeKind, by: &str) -> String {
            self.store
                .tenant(t)
                .create_line_code(kind, by, t0())
                .await
                .unwrap()
                .code
        }

        /// Handles `v` and waits for the spawned run, if any.
        async fn send(&self, v: Value) -> bool {
            match self.d.handle(ev(v)).await {
                Some(run) => {
                    run.await.unwrap();
                    true
                }
                None => false,
            }
        }

        /// (reply token, text) of every reply.
        fn replies_sent(&self) -> Vec<(String, String)> {
            self.api
                .calls()
                .into_iter()
                .filter_map(|c| match c {
                    Call::Reply {
                        reply_token,
                        messages,
                    } => {
                        let LineMessage::Text { text, .. } = &messages[0];
                        Some((reply_token, text.clone()))
                    }
                    _ => None,
                })
                .collect()
        }

        fn no_push(&self) {
            assert_eq!(self.api.push_count(), 0);
        }

        async fn claimed_by(&self, group: &str) -> Option<TenantId> {
            self.store
                .operator()
                .line_group_owner(group)
                .await
                .unwrap()
                .map(|(t, _)| t)
        }

        async fn claim(&self, t: TenantId, group: &str) {
            let code = self.code(t, LineCodeKind::Group, "owner-a").await;
            let r = self
                .store
                .operator()
                .redeem_group_code(&code, group, "n", 100, 20, t0())
                .await
                .unwrap();
            assert!(matches!(r, GroupRedeem::Claimed { .. }), "{r:?}");
        }

        async fn link(&self, _t: TenantId, by: &str, line_user: &str) {
            agents_store::testing::bind_line(&self.store, by, line_user, "n").await;
        }
    }

    fn gsrc(group: &str, user: &str) -> Value {
        j::group_source(group, user)
    }

    fn mention(id: &str, group: &str, user: &str, mid: &str, rt: &str, rest: &str) -> Value {
        j::text(
            id,
            gsrc(group, user),
            mid,
            rt,
            &format!("@OA {rest}"),
            Some((0, 3)),
        )
    }

    fn dm(id: &str, user: &str, mid: &str, rt: &str, text: &str) -> Value {
        j::text(id, j::user_source(user), mid, rt, text, None)
    }

    fn handled(seen: &Seen) -> &InboundMessage {
        match seen {
            Seen::Handle(_, m) => m,
            other => panic!("not a handled message: {other:?}"),
        }
    }

    // ----- limiter --------------------------------------------------------

    #[test]
    fn limiter_allows_once_per_interval_per_key() {
        let l = NoticeLimiter::new(Duration::from_secs(100));
        let now = Instant::now();
        assert!(l.allow("a", now));
        assert!(!l.allow("a", now + Duration::from_secs(99)));
        assert!(l.allow("b", now + Duration::from_secs(1)));
        assert!(l.allow("a", now + Duration::from_secs(100)));
        l.sweep(now + Duration::from_secs(1_000));
        assert!(l.allow("b", now + Duration::from_secs(1_000)));
    }

    // ----- claims ---------------------------------------------------------

    #[tokio::test]
    async fn claim_success_names_the_workspace() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        let code = e.code(a, LineCodeKind::Group, "owner-a").await;
        assert!(!e.send(mention("E1", "G1", "Uu", "m1", "r1", &code)).await);
        assert_eq!(e.claimed_by("G1").await, Some(a));
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, "r1");
        assert!(replies[0].1.contains("Acme"), "{}", replies[0].1);
        assert!(!replies[0].1.contains(&a.to_string()));
        let claims = e.store.tenant(a).line_group_claims().await.unwrap();
        assert_eq!(claims[0].group_name, "Team G1");
        assert!(e.rec.seen().is_empty());
        e.no_push();

        // The same code again: invalid (used), claim unchanged.
        e.api.clear_calls();
        e.send(mention("E2", "G1", "Uu", "m2", "r2", &code)).await;
        assert!(e.replies_sent()[0].1.contains("無效"));
        assert_eq!(e.claimed_by("G1").await, Some(a));

        // A fresh code of the same tenant: already owned.
        e.api.clear_calls();
        let again = e.code(a, LineCodeKind::Group, "owner-a").await;
        e.send(mention("E3", "G1", "Uu", "m3", "r3", &again)).await;
        assert!(e.replies_sent()[0].1.contains("已經連結"));
        assert!(e.rec.seen().is_empty());
    }

    #[tokio::test]
    async fn claim_of_group_held_by_other_tenant_reveals_nothing() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        let b = e.tenant("Beta", "owner-b").await;
        e.claim(a, "G1").await;
        let code = e.code(b, LineCodeKind::Group, "owner-b").await;
        e.send(mention("E1", "G1", "Uu", "m1", "r1", &code)).await;
        let text = &e.replies_sent()[0].1;
        assert!(text.contains("another workspace"), "{text}");
        assert!(!text.contains("Acme") && !text.contains("Beta"));
        assert_eq!(e.claimed_by("G1").await, Some(a));
        // B's code stays usable.
        e.send(mention("E2", "G2", "Uu", "m2", "r2", &code)).await;
        assert_eq!(e.claimed_by("G2").await, Some(b));
    }

    #[tokio::test]
    async fn claim_over_tenant_limit_replies_then_leaves() {
        let e = env_with(1).await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G0").await;
        let code = e.code(a, LineCodeKind::Group, "owner-a").await;
        e.send(mention("E1", "G1", "Uu", "m1", "r1", &code)).await;
        assert_eq!(e.claimed_by("G1").await, None);
        let calls = e.api.calls();
        let reply_at = calls
            .iter()
            .position(|c| matches!(c, Call::Reply { reply_token, .. } if reply_token == "r1"))
            .expect("reply");
        let leave_at = calls
            .iter()
            .position(|c| c == &Call::LeaveGroup("G1".into()))
            .expect("leave");
        assert!(reply_at < leave_at);
        assert!(e.replies_sent()[0].1.contains("上限"));
    }

    #[tokio::test]
    async fn claim_attempts_lock_out_after_failures() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        for i in 0..5 {
            e.send(mention(&format!("E{i}"), "G1", "Uu", "m", "r", "ABCD-EFGH"))
                .await;
        }
        let code = e.code(a, LineCodeKind::Group, "owner-a").await;
        e.api.clear_calls();
        e.send(mention("E9", "G1", "Uu", "m9", "r9", &code)).await;
        let replies = e.replies_sent();
        assert!(replies[0].1.contains("15 分鐘"), "{replies:?}");
        assert_eq!(e.claimed_by("G1").await, None);
    }

    // ----- join / leave / unclaimed ---------------------------------------

    #[tokio::test]
    async fn join_of_unclaimed_group_replies_instructions_once() {
        let e = env().await;
        assert!(!e.send(j::join("E1", "G1", "rj")).await);
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, "rj");
        assert!(replies[0].1.contains("認領碼") && replies[0].1.contains(CONSOLE));
        e.no_push();

        // A claimed group (re-join) gets nothing.
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G2").await;
        e.api.clear_calls();
        e.send(j::join("E2", "G2", "rj2")).await;
        assert!(e.replies_sent().is_empty());
    }

    #[tokio::test]
    async fn leave_removes_the_claim() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        e.send(j::leave("E1", "G1")).await;
        assert_eq!(e.claimed_by("G1").await, None);
        assert!(e.api.calls().is_empty());
    }

    #[tokio::test]
    async fn unclaimed_group_mentions_get_one_notice_and_no_run() {
        let e = env().await;
        for i in 0..3 {
            let v = mention(&format!("E{i}"), "G1", "Uu", "m", &format!("r{i}"), "hi");
            assert!(!e.send(v).await);
        }
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, "r0");
        assert!(e.rec.seen().is_empty());
        e.no_push();
    }

    #[tokio::test]
    async fn suspended_tenant_group_is_silent() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        assert!(e.store.operator().suspend(a).await.unwrap());
        assert!(!e.send(mention("E1", "G1", "Uu", "m1", "r1", "hi")).await);
        assert!(e.api.calls().is_empty());
        assert!(e.rec.seen().is_empty());
    }

    // ----- group runs -----------------------------------------------------

    #[tokio::test]
    async fn only_mentions_trigger_with_exact_message() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;

        // Plain text: ignored, nothing called.
        let plain = j::text("E0", gsrc("G1", "Uu"), "m0", "r0", "hello", None);
        assert!(!e.send(plain).await);
        assert!(e.api.calls().is_empty());

        assert!(
            e.send(mention("E1", "G1", "Uu", "m1", "r1", "幫我整理今天的待辦"))
                .await
        );
        assert_eq!(
            e.rec.seen(),
            vec![Seen::Handle(
                a,
                InboundMessage {
                    conversation: ConversationRef {
                        channel_kind: "line".into(),
                        channel_key: "G1".into(),
                        conversation_key: "G1".into(),
                    },
                    route: InboundRoute::Bound,
                    message_id: "m1".into(),
                    source: MessageRef {
                        channel_kind: "line".into(),
                        channel_key: "G1".into(),
                        message_id: "m1".into(),
                    },
                    author: Author {
                        id: "line:Uu".into(),
                        display_name: "Alice".into(),
                    },
                    text: "幫我整理今天的待辦".into(),
                    attachments: vec![],
                }
            )]
        );
        // The reply token waits for the result; no notice was sent.
        assert!(e.replies_sent().is_empty());
        let pending = e.replies.take("G1").unwrap();
        assert_eq!(pending.reply_token, "r1");
        assert_eq!(pending.quote_token.as_deref(), Some("q-m1"));
    }

    #[tokio::test]
    async fn unknown_member_name_falls_back() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        e.send(mention("E1", "G1", "Ux", "m1", "r1", "hi")).await;
        let seen = e.rec.seen();
        let msg = handled(&seen[0]);
        assert_eq!(msg.author.id, "line:Ux");
        assert_eq!(msg.author.display_name, "LINE user");
    }

    #[tokio::test]
    async fn image_then_mention_carries_attachment_for_same_sender_only() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        assert!(!e.send(j::image("E1", gsrc("G1", "Uu"), "img1", "ri")).await);
        let file = j::file("E2", gsrc("G1", "Uu"), "f1", "rf", "plan.pdf", 1234);
        assert!(!e.send(file).await);
        assert!(!e.send(j::image("E3", gsrc("G1", "Uv"), "img2", "rv")).await);
        assert_eq!(e.buffer.len(), 3);
        assert!(e.rec.seen().is_empty());

        // Another sender's mention does not take Uu's attachments.
        e.send(mention("E4", "G1", "Uw", "m4", "r4", "hi")).await;
        e.send(mention("E5", "G1", "Uu", "m5", "r5", "幫我看這張"))
            .await;
        let seen = e.rec.seen();
        assert!(handled(&seen[0]).attachments.is_empty());
        assert_eq!(
            handled(&seen[1]).attachments,
            vec![
                Attachment {
                    filename: "image-img1.jpg".into(),
                    url: "line-content:img1".into(),
                    size: 0,
                },
                Attachment {
                    filename: "plan.pdf".into(),
                    url: "line-content:f1".into(),
                    size: 1234,
                },
            ]
        );
        // Uv's image is still waiting.
        assert_eq!(e.buffer.len(), 1);
        assert!(e.replies_sent().is_empty());
    }

    #[tokio::test]
    async fn group_new_resets_and_confirms() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        assert!(e.send(mention("E1", "G1", "Uu", "m1", "r1", "/NEW ")).await);
        assert_eq!(
            e.rec.seen(),
            vec![Seen::Reset(
                a,
                ConversationRef {
                    channel_kind: "line".into(),
                    channel_key: "G1".into(),
                    conversation_key: "G1".into(),
                }
            )]
        );
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, "r1");
        assert!(replies[0].1.contains("新的對話"));
        assert!(e.replies.take("G1").is_none());
    }

    // ----- trigger keyword (line-group-keyword-trigger) ---------------

    fn said(id: &str, group: &str, user: &str, mid: &str, rt: &str, text: &str) -> Value {
        j::text(id, gsrc(group, user), mid, rt, text, None)
    }

    async fn set_keyword(e: &Env, t: TenantId, k: Option<&str>) {
        e.store
            .tenant(t)
            .set_line_trigger_keyword(k, "owner-a", t0())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn default_keyword_triggers_with_stripped_text() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        assert!(
            e.send(said("E1", "G1", "Uu", "m1", "r1", "OMA 幫我整理今天的待辦"))
                .await
        );
        let seen = e.rec.seen();
        assert_eq!(seen.len(), 1);
        let msg = handled(&seen[0]);
        assert_eq!(msg.text, "幫我整理今天的待辦");
        assert_eq!(msg.author.display_name, "Alice");
        assert_eq!(msg.route, InboundRoute::Bound);
        let pending = e.replies.take("G1").unwrap();
        assert_eq!(pending.reply_token, "r1");
    }

    #[tokio::test]
    async fn non_keyword_text_is_ignored_without_any_call() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        for (i, text) in ["oma幫我查", "omaha 好玩嗎", "我覺得 oma 很好用", "hello"]
            .into_iter()
            .enumerate()
        {
            let v = said(&format!("E{i}"), "G1", "Uu", "m", "r", text);
            assert!(!e.send(v).await, "{text}");
        }
        assert!(e.api.calls().is_empty());
        assert!(e.rec.seen().is_empty());
        assert!(e.replies.take("G1").is_none());
    }

    #[tokio::test]
    async fn custom_keyword_replaces_default_and_clearing_restores_it() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        set_keyword(&e, a, Some("小花")).await;
        assert!(!e.send(said("E1", "G1", "Uu", "m1", "r1", "oma 你好")).await);
        assert!(
            e.send(said("E2", "G1", "Uu", "m2", "r2", "小花 你好"))
                .await
        );
        // @OA always works.
        assert!(e.send(mention("E3", "G1", "Uu", "m3", "r3", "嗨")).await);
        set_keyword(&e, a, None).await;
        assert!(e.send(said("E4", "G1", "Uu", "m4", "r4", "oma 再見")).await);
        let texts: Vec<String> = e
            .rec
            .seen()
            .iter()
            .map(|s| handled(s).text.clone())
            .collect();
        assert_eq!(texts, ["你好", "嗨", "再見"]);
    }

    #[tokio::test]
    async fn suspended_tenant_keyword_is_silent() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        assert!(e.store.operator().suspend(a).await.unwrap());
        assert!(!e.send(said("E1", "G1", "Uu", "m1", "r1", "oma hi")).await);
        assert!(e.api.calls().is_empty());
        assert!(e.rec.seen().is_empty());
    }

    #[tokio::test]
    async fn keyword_new_resets_and_image_is_carried() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        assert!(e.send(said("E1", "G1", "Uu", "m1", "r1", "oma /new")).await);
        assert!(matches!(e.rec.seen()[0], Seen::Reset(t, _) if t == a));
        assert!(e.replies_sent()[0].1.contains("新的對話"));

        assert!(!e.send(j::image("E2", gsrc("G1", "Uu"), "img1", "ri")).await);
        assert!(
            e.send(said("E3", "G1", "Uu", "m3", "r3", "oma 幫我看這張"))
                .await
        );
        let seen = e.rec.seen();
        let msg = handled(&seen[1]);
        assert_eq!(msg.text, "幫我看這張");
        assert_eq!(msg.attachments.len(), 1);
        assert_eq!(msg.attachments[0].url, "line-content:img1");
    }

    #[tokio::test]
    async fn default_keyword_claims_unclaimed_group_and_names_keyword() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        set_keyword(&e, a, Some("小花")).await;
        let code = e.code(a, LineCodeKind::Group, "owner-a").await;
        // A custom keyword means nothing before the claim.
        assert!(
            !e.send(said("E0", "G1", "Uu", "m0", "r0", &format!("小花 {code}")))
                .await
        );
        assert_eq!(e.claimed_by("G1").await, None);
        assert!(e.api.calls().is_empty());

        assert!(
            !e.send(said("E1", "G1", "Uu", "m1", "r1", &format!("oma {code}")))
                .await
        );
        assert_eq!(e.claimed_by("G1").await, Some(a));
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].1.contains("Acme"), "{}", replies[0].1);
        assert!(replies[0].1.contains("「小花 」"), "{}", replies[0].1);
    }

    #[tokio::test]
    async fn claim_reply_names_the_default_keyword() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        let code = e.code(a, LineCodeKind::Group, "owner-a").await;
        e.send(mention("E1", "G1", "Uu", "m1", "r1", &code)).await;
        assert!(e.replies_sent()[0].1.contains("「oma 」"));
    }

    #[tokio::test]
    async fn unclaimed_group_keyword_shares_the_notice_limit() {
        let e = env().await;
        assert!(!e.send(said("E1", "G1", "Uu", "m1", "r1", "oma 你好")).await);
        assert!(!e.send(mention("E2", "G1", "Uu", "m2", "r2", "hi")).await);
        assert!(!e.send(said("E3", "G1", "Uu", "m3", "r3", "oma 在嗎")).await);
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, "r1");
        assert!(replies[0].1.contains("oma ABCD-EFGH"), "{}", replies[0].1);
        assert!(e.rec.seen().is_empty());
    }

    #[tokio::test]
    async fn room_events_are_ignored() {
        let e = env().await;
        let v = j::text(
            "E1",
            serde_json::json!({ "type": "room", "roomId": "R1", "userId": "Uu" }),
            "m1",
            "r1",
            "@OA hi",
            Some((0, 3)),
        );
        assert!(!e.send(v).await);
        assert!(e.api.calls().is_empty());
    }

    // ----- 1:1 ------------------------------------------------------------

    #[tokio::test]
    async fn owner_of_two_workspaces_needs_a_choice_then_uses_it() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        let b = e.tenant("Beta", "owner-a").await;
        e.link(a, "owner-a", "Uowner").await;
        // Two owned workspaces, none chosen: a notice with the console link,
        // no run.
        assert!(!e.send(dm("E1", "Uowner", "m1", "r1", "hello")).await);
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].1.contains("dm-workspace"), "{}", replies[0].1);
        assert!(e.rec.seen().is_empty());
        // Chosen on the console: Beta answers, as the owner's person.
        e.store
            .accounts()
            .set_dm_workspace(&agents_store::PersonId::from_stored("owner-a"), b, t0())
            .await
            .unwrap();
        e.send(dm("E2", "Uowner", "m2", "r2", "hello")).await;
        let seen = e.rec.seen();
        assert_eq!(seen.len(), 1);
        assert!(
            matches!(&seen[0], Seen::Handle(t, m) if *t == b && m.author.id == "owner-a"),
            "{seen:?}"
        );
        e.no_push();
    }

    #[tokio::test]
    async fn a_former_link_code_is_an_ordinary_message() {
        let e = env().await;
        // Unbound user: the code gets the unbound notice, nothing else.
        e.send(dm("E1", "Ux", "m1", "r1", "ABCD-EFGH")).await;
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].1.contains("LINE"), "{}", replies[0].1);
        assert!(!replies[0].1.contains("無效"));
        // A bound owner's code is handed to the agent like any text.
        let a = e.tenant("Acme", "owner-a").await;
        e.link(a, "owner-a", "Uowner").await;
        assert!(e.send(dm("E2", "Uowner", "m2", "r2", "ABCD-EFGH")).await);
        assert!(
            matches!(&e.rec.seen()[..], [Seen::Handle(t, m)] if *t == a && m.text == "ABCD-EFGH")
        );
    }

    #[tokio::test]
    async fn unlinked_user_gets_one_notice() {
        let e = env().await;
        assert!(!e.send(j::follow("E0", "Ux", "rf")).await);
        for i in 1..=3 {
            assert!(!e.send(dm(&format!("E{i}"), "Ux", "m", "r", "hi")).await);
        }
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, "rf");
        assert!(replies[0].1.contains("LINE") && replies[0].1.contains(CONSOLE));
        assert!(e.rec.seen().is_empty());
        e.no_push();
    }

    #[tokio::test]
    async fn linked_owner_follow_says_nothing() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.link(a, "owner-a", "Uowner").await;
        e.send(j::follow("E0", "Uowner", "rf")).await;
        assert!(e.replies_sent().is_empty());
    }

    #[tokio::test]
    async fn owner_message_runs_with_owner_direct_route() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.link(a, "owner-a", "Uowner").await;
        assert!(
            e.send(dm("E1", "Uowner", "m1", "r1", " 今天有什麼事 "))
                .await
        );
        assert_eq!(
            e.rec.seen(),
            vec![Seen::Handle(
                a,
                InboundMessage {
                    conversation: ConversationRef {
                        channel_kind: "line".into(),
                        channel_key: "dm".into(),
                        conversation_key: "owner-a".into(),
                    },
                    route: InboundRoute::OwnerDirect,
                    message_id: "m1".into(),
                    source: MessageRef {
                        channel_kind: "line".into(),
                        channel_key: "dm".into(),
                        message_id: "m1".into(),
                    },
                    author: Author {
                        id: "owner-a".into(),
                        display_name: "Owner LINE".into(),
                    },
                    text: "今天有什麼事".into(),
                    attachments: vec![],
                }
            )]
        );
        assert!(e.replies_sent().is_empty());
        let pending = e.replies.take("Uowner").unwrap();
        assert_eq!(pending.reply_token, "r1");
    }

    #[tokio::test]
    async fn owner_attachment_waits_for_text() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.link(a, "owner-a", "Uowner").await;
        let image = j::image("E1", j::user_source("Uowner"), "img", "ri");
        assert!(!e.send(image).await);
        assert!(e.rec.seen().is_empty());
        assert!(e.replies_sent().is_empty());
        assert!(e.send(dm("E2", "Uowner", "m2", "r2", "這張是什麼")).await);
        let seen = e.rec.seen();
        assert_eq!(seen.len(), 1);
        let m = handled(&seen[0]);
        assert_eq!(m.attachments.len(), 1);
        assert_eq!(m.attachments[0].url, "line-content:img");
        assert!(e.buffer.is_empty());
    }

    #[tokio::test]
    async fn direct_new_resets_and_confirms() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.link(a, "owner-a", "Uowner").await;
        assert!(e.send(dm("E1", "Uowner", "m1", "r1", "/new")).await);
        assert_eq!(
            e.rec.seen(),
            vec![Seen::ResetDirect(
                a,
                Author {
                    id: "owner-a".into(),
                    display_name: "Owner LINE".into(),
                },
                ConversationRef {
                    channel_kind: "line".into(),
                    channel_key: "dm".into(),
                    conversation_key: "owner-a".into(),
                }
            )]
        );
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, "r1");
    }

    #[tokio::test]
    async fn former_owner_gets_no_permission_and_no_run() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.store
            .tenant(a)
            .add_member("owner-2", TenantRole::Owner)
            .await
            .unwrap();
        e.link(a, "owner-2", "Uowner").await;
        assert!(
            e.store
                .tenant(a)
                .set_member_role("owner-2", TenantRole::Admin)
                .await
                .unwrap()
        );
        assert!(!e.send(dm("E1", "Uowner", "m1", "r1", "hi")).await);
        assert!(!e.send(dm("E2", "Uowner", "m2", "r2", "hi")).await);
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].1.contains("permission"));
        assert!(e.rec.seen().is_empty());
    }

    #[tokio::test]
    async fn suspended_workspace_is_no_candidate() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.link(a, "owner-a", "Uowner").await;
        e.store.operator().suspend(a).await.unwrap();
        // No active owned workspace left: no permission, no run.
        assert!(!e.send(dm("E1", "Uowner", "m1", "r1", "hi")).await);
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].1.contains("permission"));
        assert!(e.rec.seen().is_empty());
    }

    // ----- claimed events (inbound-ingress-split) ------------------------

    fn ago(secs: i64) -> DateTime<Utc> {
        Utc::now() - chrono::TimeDelta::seconds(secs)
    }

    impl Env {
        /// Hands `raw` to the dispatcher as the consumer does, saved by the
        /// ingress at `received_at`.
        async fn dispatch(&self, raw: &Value, received_at: DateTime<Utc>) -> DispatchOutcome {
            self.d.dispatch(inbound(raw, received_at)).await
        }

        fn texts(&self) -> Vec<String> {
            self.rec
                .seen()
                .iter()
                .map(|s| handled(s).text.clone())
                .collect()
        }

        async fn wait_seen(&self, n: usize) {
            for _ in 0..400 {
                if self.rec.seen().len() >= n {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("expected {n} handled events, got {:?}", self.rec.seen());
        }
    }

    #[tokio::test]
    async fn dispatched_group_mention_runs_for_the_groups_tenant() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        let outcome = e
            .dispatch(&mention("E1", "G1", "Uu", "m1", "r1", "hello"), ago(1))
            .await;
        assert_eq!(outcome, DispatchOutcome::Done);
        e.wait_seen(1).await;
        let seen = e.rec.seen();
        let Seen::Handle(tenant, msg) = &seen[0] else {
            panic!("{seen:?}");
        };
        assert_eq!(*tenant, a);
        assert_eq!(msg.text, "hello");
        assert_eq!(msg.route, InboundRoute::Bound);
        assert_eq!(msg.conversation.channel_key, "G1");
        assert_eq!(msg.author.display_name, "Alice");
        // The reply token is as old as the event.
        let reply = e.replies.take("G1").unwrap();
        assert_eq!(reply.reply_token, "r1");
        assert!(reply.received.elapsed() >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn dispatched_direct_message_goes_to_the_owner() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.link(a, "owner-a", "Uowner").await;
        let outcome = e
            .dispatch(&dm("D1", "Uowner", "m1", "r1", "during restart"), ago(90))
            .await;
        assert_eq!(outcome, DispatchOutcome::Done);
        e.wait_seen(1).await;
        let seen = e.rec.seen();
        let Seen::Handle(tenant, msg) = &seen[0] else {
            panic!("{seen:?}");
        };
        assert_eq!(*tenant, a);
        assert_eq!(msg.route, InboundRoute::OwnerDirect);
        assert_eq!(msg.conversation.channel_key, crate::DM_CHANNEL_KEY);
        assert_eq!(msg.text, "during restart");
    }

    #[tokio::test]
    async fn dispatched_attachment_then_mention_carries_the_attachment() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        let image = j::image("E1", gsrc("G1", "Uu"), "img", "ri");
        assert_eq!(e.dispatch(&image, ago(2)).await, DispatchOutcome::Done);
        assert!(e.rec.seen().is_empty());
        let look = mention("E2", "G1", "Uu", "m2", "r2", "look");
        assert_eq!(e.dispatch(&look, ago(1)).await, DispatchOutcome::Done);
        e.wait_seen(1).await;
        let seen = e.rec.seen();
        assert_eq!(
            handled(&seen[0]).attachments,
            vec![Attachment {
                filename: "image-img.jpg".into(),
                url: "line-content:img".into(),
                size: 0,
            }]
        );
    }

    #[tokio::test]
    async fn dispatched_claim_code_claims_the_group() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        let code = e.code(a, LineCodeKind::Group, "owner-a").await;
        let outcome = e
            .dispatch(&mention("E1", "G1", "Uu", "m1", "r1", &code), ago(3))
            .await;
        assert_eq!(outcome, DispatchOutcome::Done);
        assert_eq!(e.claimed_by("G1").await, Some(a));
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, "r1");
        assert!(replies[0].1.contains("Acme"), "{}", replies[0].1);
        assert!(e.rec.seen().is_empty());
    }

    #[tokio::test]
    async fn dispatched_new_resets_and_confirms() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        let outcome = e
            .dispatch(&mention("E1", "G1", "Uu", "m1", "r1", "/new"), ago(1))
            .await;
        assert_eq!(outcome, DispatchOutcome::Done);
        e.wait_seen(1).await;
        assert!(matches!(&e.rec.seen()[0], Seen::Reset(t, c) if *t == a && c.channel_key == "G1"));
        let replies = e.replies_sent();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0], ("r1".to_owned(), NEW_CONVERSATION.to_owned()));
    }

    #[tokio::test]
    async fn unknown_payload_version_and_bad_payload_are_skipped() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        let raw = mention("E1", "G1", "Uu", "m1", "r1", "hi");
        let mut v2 = inbound(&raw, ago(1));
        v2.payload_v = 2;
        assert_eq!(
            e.d.dispatch(v2).await,
            DispatchOutcome::Skipped("unknown_payload_version")
        );
        for payload in ["not json", "{}", r#"{"type":"message"}"#] {
            let mut bad = inbound(&raw, ago(1));
            bad.payload = payload.to_owned();
            assert_eq!(
                e.d.dispatch(bad).await,
                DispatchOutcome::Skipped("bad_payload"),
                "{payload}"
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(e.rec.seen().is_empty());
        assert!(e.api.calls().is_empty());
    }

    #[tokio::test]
    async fn dispatch_logs_carry_no_content() {
        let logs = capture_logs();
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        e.dispatch(
            &mention("E1", "G1", "Usecret", "m1", "rtsecret", "private words"),
            ago(30),
        )
        .await;
        let mut bad = inbound(&mention("E2", "G1", "Usecret", "m2", "rt2", "x"), ago(1));
        bad.payload = "{\"private words\": 1".to_owned();
        e.d.dispatch(bad).await;
        e.wait_seen(1).await;
        assert_eq!(e.texts(), ["private words"]);
        let text = logs.text();
        assert!(text.contains("waited_ms="), "{text}");
        for content in ["private words", "Usecret", "rtsecret"] {
            assert!(!text.contains(content), "{content} logged: {text}");
        }
    }

    #[tokio::test]
    async fn sweep_expires_buffers_and_reply_tokens() {
        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        e.dispatch(&j::image("E1", gsrc("G1", "Uu"), "img", "ri"), ago(1))
            .await;
        e.dispatch(&mention("E2", "G1", "Uv", "m2", "r2", "hi"), ago(1))
            .await;
        e.wait_seen(1).await;
        assert_eq!(e.buffer.len(), 1);
        e.d.sweep_at(Instant::now() + Duration::from_secs(24 * 60 * 60));
        assert_eq!(e.buffer.len(), 0);
        assert!(e.replies.take("G1").is_none());
        // The trait's sweep runs the same sweeps (as of now: nothing new to
        // expire).
        InboundDispatch::sweep(&e.d).await;
    }

    #[tokio::test]
    async fn late_event_tries_its_old_token_then_pushes_when_refused() {
        use agents_core::channel::{ChannelAdapter, OutboundMessage, OutboundTarget};

        use crate::adapter::{LineShared, TenantLineChannel};

        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        // Saved ten minutes ago (reply window: 50 s), during a restart.
        let outcome = e
            .dispatch(&mention("E1", "G1", "Uu", "m1", "r-old", "late"), ago(600))
            .await;
        assert_eq!(outcome, DispatchOutcome::Done);
        e.wait_seen(1).await;
        let conversation = handled(&e.rec.seen()[0]).conversation.clone();
        e.api.clear_calls();
        // LINE no longer accepts a ten-minute-old token.
        e.api
            .state
            .lock()
            .unwrap()
            .refused_reply_tokens
            .insert("r-old".into());

        let shared = Arc::new(LineShared::new(
            e.api.clone(),
            e.store.clone(),
            e.replies.clone(),
        ));
        TenantLineChannel::new(a, shared)
            .send(
                OutboundTarget::Conversation(conversation),
                OutboundMessage {
                    text: "result".to_owned(),
                },
            )
            .await
            .unwrap();
        let calls = e.api.calls();
        // The old token is tried first (line-reply-first); the fake records
        // only accepted replies, so a refused one leaves just the push.
        assert!(
            !calls.iter().any(|c| matches!(c, Call::Reply { .. })),
            "{calls:?}"
        );
        assert_eq!(e.api.push_count(), 1, "{calls:?}");
    }

    #[tokio::test]
    async fn late_event_still_replies_when_the_token_is_accepted() {
        use agents_core::channel::{ChannelAdapter, OutboundMessage, OutboundTarget};

        use crate::adapter::{LineShared, TenantLineChannel};

        let e = env().await;
        let a = e.tenant("Acme", "owner-a").await;
        e.claim(a, "G1").await;
        e.dispatch(&mention("E1", "G1", "Uu", "m1", "r-old", "late"), ago(600))
            .await;
        e.wait_seen(1).await;
        let conversation = handled(&e.rec.seen()[0]).conversation.clone();
        e.api.clear_calls();
        let shared = Arc::new(LineShared::new(
            e.api.clone(),
            e.store.clone(),
            e.replies.clone(),
        ));
        TenantLineChannel::new(a, shared)
            .send(
                OutboundTarget::Conversation(conversation),
                OutboundMessage {
                    text: "result".to_owned(),
                },
            )
            .await
            .unwrap();
        assert_eq!(e.replies_sent().len(), 1);
        e.no_push();
    }

    #[derive(Clone, Default)]
    struct LogSink(Arc<StdMutex<Vec<u8>>>);

    impl LogSink {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    thread_local! {
        static LOG_SINK: std::cell::RefCell<Option<LogSink>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Writes into the current thread's [`LOG_SINK`], if any.
    struct ThreadWriter;

    impl std::io::Write for ThreadWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            LOG_SINK.with(|sink| {
                if let Some(sink) = &*sink.borrow() {
                    sink.0.lock().unwrap().extend_from_slice(buf);
                }
            });
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Captures every log line of this thread (the tests' current-thread
    /// runtime runs the spawned tasks here too). A global subscriber (set
    /// once) avoids the callsite-interest races of per-thread subscribers
    /// between tests running in parallel.
    fn capture_logs() -> LogSink {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_ansi(false)
                .with_writer(|| ThreadWriter)
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
            tracing::callsite::rebuild_interest_cache();
        });
        let sink = LogSink::default();
        LOG_SINK.with(|s| *s.borrow_mut() = Some(sink.clone()));
        sink
    }
}
