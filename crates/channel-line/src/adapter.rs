//! The [`ChannelAdapter`] of one tenant on the shared OA (design D2, D5,
//! D9, D12).
//!
//! Outbound text goes through [`crate::format::to_plain_text`] and
//! [`crate::format::split_for_line`], in requests of at most
//! [`crate::format::MAX_OBJECTS_PER_REQUEST`] objects. The first request
//! uses the chat's pending reply token while it is fresh (groups quote the
//! trigger); a refused reply is retried as a push of the same request;
//! later requests and messages without a fresh token are pushed, and every
//! push is recorded in `line_push_usage` (reason from the
//! [`OutboundContext`]: `Reply` → `run_timeout`, `Schedule` → `schedule`,
//! `Proposal` → `proposal`, `Notice` → `system`; group member count from a
//! one-hour cache, `None` when LINE does not tell). The agent recorded is
//! the context's, else the group's binding or the tenant's default agent.
//!
//! Every target is checked against the tenant first: a group must be
//! claimed by it, a 1:1 conversation key must be one of its linked owners.
//! Anything else fails without calling LINE.
//!
//! Targets: `Conversation` (group, or 1:1 by the owner's Discord id),
//! `NewConversation` (a scheduled result into a group: pushed, returned
//! conversation key `sched:<uuid>` so it never joins the group's
//! conversation), `DirectMessage` (not supported on LINE: error).
//!
//! `indicate_working` starts LINE's loading animation (60 s) in 1:1 chats,
//! at most once per 50 s per chat (the platform calls it every few
//! seconds); groups do nothing. No reactions, no progress messages.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, OutboundContext,
    OutboundMessage, OutboundPurpose, OutboundTarget,
};
use agents_core::{AgentKey, TenantId, TenantRole};
use agents_store::{
    IdentityKind, LinePushReason, LineTargetKind, NewLinePush, PersonId, Store, TenantStore,
};
use async_trait::async_trait;

use crate::api::{LineApi, LineApiError, LineMessage, LoadingTarget};
use crate::format::{LINE_TEXT_LIMIT, MAX_OBJECTS_PER_REQUEST, split_for_line, to_plain_text};
use crate::replies::PendingReplies;

/// Minimum interval between loading-animation calls per chat.
pub const LOADING_REFRESH: Duration = Duration::from_secs(50);
/// Lifetime of a cached group member count.
pub const MEMBER_COUNT_TTL: Duration = Duration::from_secs(3600);

/// Prefix of the conversation keys of scheduled results in a group.
const SCHED_PREFIX: &str = "sched:";
/// Seconds of loading animation requested (LINE's maximum).
const LOADING_SECONDS: u32 = 60;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every update leaves the maps consistent, so a poisoned lock is fine.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// State shared by every tenant's channel.
pub struct LineShared {
    api: Arc<dyn LineApi>,
    store: Store,
    replies: Arc<PendingReplies>,
    /// Group id → (member count, fetched at).
    member_counts: Mutex<HashMap<String, (Option<u32>, Instant)>>,
    /// LINE user id → last loading call.
    loading: Mutex<HashMap<String, Instant>>,
    /// Every push record written (tests read the reason from here).
    #[cfg(test)]
    recorded: Mutex<Vec<NewLinePush>>,
}

impl std::fmt::Debug for LineShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LineShared").finish_non_exhaustive()
    }
}

impl LineShared {
    pub fn new(api: Arc<dyn LineApi>, store: Store, replies: Arc<PendingReplies>) -> Self {
        Self {
            api,
            store,
            replies,
            member_counts: Mutex::new(HashMap::new()),
            loading: Mutex::new(HashMap::new()),
            #[cfg(test)]
            recorded: Mutex::new(Vec::new()),
        }
    }

    /// The group's member count, from the cache while it is younger than
    /// [`MEMBER_COUNT_TTL`]; `None` when LINE does not tell.
    async fn member_count(&self, group_id: &str) -> Option<u32> {
        let now = Instant::now();
        if let Some((count, at)) = lock(&self.member_counts).get(group_id)
            && now.saturating_duration_since(*at) < MEMBER_COUNT_TTL
        {
            return *count;
        }
        let count = match self.api.group_member_count(group_id).await {
            Ok(n) => Some(n),
            Err(e) => {
                tracing::debug!(error = %e, "line: group member count unavailable");
                None
            }
        };
        let mut cache = lock(&self.member_counts);
        cache.retain(|_, (_, at)| now.saturating_duration_since(*at) < MEMBER_COUNT_TTL);
        cache.insert(group_id.to_owned(), (count, now));
        count
    }

    /// Whether a loading call for `user_id` is due at `now`; records `now`
    /// when it is.
    fn loading_due(&self, user_id: &str, now: Instant) -> bool {
        let mut loading = lock(&self.loading);
        if let Some(last) = loading.get(user_id)
            && now.saturating_duration_since(*last) < LOADING_REFRESH
        {
            return false;
        }
        loading.retain(|_, last| now.saturating_duration_since(*last) < LOADING_REFRESH);
        loading.insert(user_id.to_owned(), now);
        true
    }
}

/// A LINE chat of the tenant, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Chat {
    Group(String),
    /// A linked owner's LINE user id.
    User(String),
}

impl Chat {
    fn id(&self) -> &str {
        match self {
            Self::Group(id) | Self::User(id) => id,
        }
    }

    fn target_kind(&self) -> LineTargetKind {
        match self {
            Self::Group(_) => LineTargetKind::Group,
            Self::User(_) => LineTargetKind::User,
        }
    }
}

fn err(text: impl Into<String>) -> ChannelError {
    ChannelError::Other(text.into())
}

fn api_err(what: &str, e: &LineApiError) -> ChannelError {
    err(format!("LINE {what} failed: {e}"))
}

fn store_err(e: &agents_store::StoreError) -> ChannelError {
    err(format!("LINE target lookup failed: {e}"))
}

fn push_reason(purpose: OutboundPurpose) -> LinePushReason {
    match purpose {
        OutboundPurpose::Reply => LinePushReason::RunTimeout,
        OutboundPurpose::Schedule => LinePushReason::Schedule,
        OutboundPurpose::Proposal => LinePushReason::Proposal,
        OutboundPurpose::Notice => LinePushReason::System,
    }
}

/// One tenant's LINE channel.
#[derive(Debug, Clone)]
pub struct TenantLineChannel {
    tenant: TenantId,
    shared: Arc<LineShared>,
}

impl TenantLineChannel {
    pub fn new(tenant: TenantId, shared: Arc<LineShared>) -> Self {
        Self { tenant, shared }
    }

    pub fn tenant(&self) -> TenantId {
        self.tenant
    }

    fn store(&self) -> TenantStore {
        self.shared.store.tenant(self.tenant)
    }

    /// `group_id` if this tenant holds it.
    async fn group_chat(&self, group_id: &str) -> Result<Chat, ChannelError> {
        match self.store().line_group_claim(group_id).await {
            Ok(Some(_)) => Ok(Chat::Group(group_id.to_owned())),
            Ok(None) => Err(err("the LINE group is not claimed by this workspace")),
            Err(e) => Err(store_err(&e)),
        }
    }

    /// The LINE identity of `person` (a person id), who must be an owner of
    /// this tenant. Never the person id itself (console-line-login D1).
    async fn user_chat(&self, person: &str) -> Result<Chat, ChannelError> {
        let identity = self
            .shared
            .store
            .accounts()
            .identity_of(&PersonId::from_stored(person), IdentityKind::Line)
            .await
            .map_err(|e| store_err(&e))?
            .ok_or_else(|| err("this person has no LINE identity"))?;
        match self.store().member(person).await {
            Ok(Some(m)) if m.role == TenantRole::Owner => Ok(Chat::User(identity.ext_id)),
            Ok(_) => Err(err("the person is not an owner of this workspace")),
            Err(e) => Err(store_err(&e)),
        }
    }

    /// The chat of an existing conversation, checked against the tenant.
    async fn conversation_chat(&self, c: &ConversationRef) -> Result<Chat, ChannelError> {
        if c.channel_kind != crate::KIND {
            return Err(err("not a LINE conversation"));
        }
        if c.channel_key == crate::DM_CHANNEL_KEY {
            return self.user_chat(&c.conversation_key).await;
        }
        if c.conversation_key != c.channel_key && !c.conversation_key.starts_with(SCHED_PREFIX) {
            return Err(err("unknown LINE conversation"));
        }
        self.group_chat(&c.channel_key).await
    }

    /// The agent a push is recorded under when the context names none.
    async fn fallback_agent(&self, chat: &Chat) -> Option<AgentKey> {
        let store = self.store();
        let found = match chat {
            Chat::Group(group) => store
                .channel_binding(crate::KIND, group)
                .await
                .map(|b| b.map(|b| b.agent_key)),
            Chat::User(_) => store.default_agent().await,
        };
        found.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "line: agent lookup for push usage failed");
            None
        })
    }

    async fn record_push(
        &self,
        chat: &Chat,
        context: OutboundContext,
        agent: &mut Option<Option<AgentKey>>,
        objects: usize,
    ) {
        let agent_key = match (context.agent, &agent) {
            (Some(a), _) => Some(a),
            (None, Some(found)) => *found,
            (None, None) => {
                let found = self.fallback_agent(chat).await;
                *agent = Some(found);
                found
            }
        };
        let group_members = match chat {
            Chat::Group(group) => self.shared.member_count(group).await,
            Chat::User(_) => None,
        };
        let push = NewLinePush {
            agent_key,
            target_kind: chat.target_kind(),
            reason: push_reason(context.purpose),
            message_objects: u8::try_from(objects).unwrap_or(u8::MAX),
            group_members,
            at: chrono::Utc::now(),
        };
        if let Err(e) = self.store().record_line_push(&push).await {
            tracing::warn!(tenant = %self.tenant, error = %e, "line: recording push usage failed");
        }
        #[cfg(test)]
        lock(&self.shared.recorded).push(push);
    }

    /// Sends `text` (already plain) to `chat`: the first request by reply
    /// when `use_reply` and a token is held (whatever its age; a refused
    /// one is pushed instead), everything else pushed.
    async fn deliver(
        &self,
        chat: &Chat,
        text: &str,
        use_reply: bool,
        context: OutboundContext,
    ) -> Result<(), ChannelError> {
        let messages: Vec<LineMessage> = split_for_line(text, LINE_TEXT_LIMIT)
            .into_iter()
            .map(LineMessage::text)
            .collect();
        // A message from the OA ends LINE's loading animation, so the next
        // run in this chat must start it again at once instead of waiting
        // out the refresh throttle (dev E2E 2026-11-08: a new message 16 s
        // after the previous answer got its animation 16 s late).
        if let Chat::User(user_id) = chat {
            lock(&self.shared.loading).remove(user_id);
        }
        let pending = if use_reply {
            self.shared.replies.take(chat.id())
        } else {
            None
        };
        let api = &self.shared.api;
        let mut agent = None;
        for (i, batch) in messages.chunks(MAX_OBJECTS_PER_REQUEST).enumerate() {
            let mut batch = batch.to_vec();
            if i == 0
                && let Some(p) = &pending
            {
                if let Chat::Group(_) = chat
                    && let Some(quote) = &p.quote_token
                {
                    let LineMessage::Text { quote_token, .. } = &mut batch[0];
                    *quote_token = Some(quote.clone());
                }
                // Every held token is tried, however old (line-reply-first):
                // LINE decides whether it is still valid, and a refusal
                // falls back to push below.
                match api.reply(&p.reply_token, &batch).await {
                    Ok(()) => {
                        let now = Instant::now();
                        if self.shared.replies.is_late(p, now) {
                            // Tells how long LINE really accepts a token.
                            tracing::info!(
                                tenant = %self.tenant,
                                age_ms = u64::try_from(p.received.elapsed().as_millis()).unwrap_or(u64::MAX),
                                window_secs = self.shared.replies.window().as_secs(),
                                "line: late reply accepted"
                            );
                        }
                        continue;
                    }
                    Err(LineApiError::InvalidReplyToken) => {
                        // At warn with the token's age: tells LINE's real
                        // reply-token lifetime.
                        tracing::warn!(
                            tenant = %self.tenant,
                            age_ms = u64::try_from(p.received.elapsed().as_millis()).unwrap_or(u64::MAX),
                            window_secs = self.shared.replies.window().as_secs(),
                            "line: reply token refused; pushing instead"
                        );
                    }
                    Err(e) => return Err(api_err("reply", &e)),
                }
            }
            api.push(chat.id(), &batch)
                .await
                .map_err(|e| api_err("push", &e))?;
            self.record_push(chat, context, &mut agent, batch.len())
                .await;
        }
        Ok(())
    }
}

#[async_trait]
impl ChannelAdapter for TenantLineChannel {
    fn kind(&self) -> &'static str {
        crate::KIND
    }

    /// Inbound events arrive through the webhook, not through the adapter:
    /// returns at once.
    async fn run(&self, _handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        Ok(())
    }

    async fn send(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        self.send_with(target, msg, OutboundContext::default())
            .await
    }

    async fn send_with(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
        context: OutboundContext,
    ) -> Result<ConversationRef, ChannelError> {
        let (chat, conversation, use_reply, title) = match target {
            OutboundTarget::Conversation(c) => {
                let chat = self.conversation_chat(&c).await?;
                // Scheduled results never take the group's reply token.
                // Neither do proposal notices: they are sent while the run
                // is still going, and the token (one per trigger) is kept
                // for the run's answer, which always follows (dev E2E
                // 2026-11-08: the notice used the token and the answer was
                // pushed, recorded as `run_timeout`).
                let use_reply = !c.conversation_key.starts_with(SCHED_PREFIX)
                    && context.purpose != OutboundPurpose::Proposal;
                (chat, c, use_reply, None)
            }
            OutboundTarget::NewConversation {
                channel_kind,
                channel_key,
                title,
            } => {
                if channel_kind != crate::KIND {
                    return Err(err("not a LINE channel"));
                }
                if channel_key == crate::DM_CHANNEL_KEY {
                    return Err(err("new conversations are only supported in LINE groups"));
                }
                let chat = self.group_chat(&channel_key).await?;
                let conversation = ConversationRef {
                    channel_kind: crate::KIND.to_owned(),
                    conversation_key: format!("{SCHED_PREFIX}{}", TenantId::random()),
                    channel_key,
                };
                (chat, conversation, false, Some(title))
            }
            OutboundTarget::DirectMessage { .. } => {
                return Err(err("direct messages are not supported on LINE"));
            }
        };
        let body = to_plain_text(&msg.text);
        if body.trim().is_empty() {
            // Nothing to send, but this result still answers its trigger:
            // drop its token so the next result takes its own (tokens are
            // queued per chat in trigger order, line-reply-first).
            if use_reply {
                let chat_id = chat.id().to_owned();
                self.shared.replies.take(&chat_id);
            }
            return Ok(conversation);
        }
        let text = match title.as_deref().map(str::trim) {
            Some(t) if !t.is_empty() => format!("{t}\n{body}"),
            _ => body,
        };
        self.deliver(&chat, &text, use_reply, context).await?;
        Ok(conversation)
    }

    async fn indicate_working(&self, conversation: &ConversationRef) -> Result<(), ChannelError> {
        if conversation.channel_kind != crate::KIND
            || conversation.channel_key != crate::DM_CHANNEL_KEY
        {
            return Ok(());
        }
        let chat = self.user_chat(&conversation.conversation_key).await?;
        let user_id = chat.id();
        if !self.shared.loading_due(user_id, Instant::now()) {
            return Ok(());
        }
        let target = LoadingTarget {
            user_id: user_id.to_owned(),
            seconds: LOADING_SECONDS,
        };
        if let Err(e) = self.shared.api.start_loading(&target).await {
            // The platform's typing loop logs failures only at debug level
            // (and in another crate): say it here, it is the only trace.
            tracing::warn!(tenant = %self.tenant, error = %e, "line: loading animation failed");
            // Let the next call try again.
            lock(&self.shared.loading).remove(user_id);
            return Err(api_err("loading", &e));
        }
        tracing::debug!(tenant = %self.tenant, "line: loading animation started");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replies::PendingReply;
    use crate::testing::{Call, FakeLineApi, SentVia};
    use agents_core::testing::{TEST_TENANT_ID, agent_spec};
    use agents_store::LineCodeKind;
    use agents_store::testing::register_test_agents;
    use chrono::Utc;

    const WINDOW: Duration = Duration::from_secs(50);

    struct Fixture {
        store: Store,
        api: Arc<FakeLineApi>,
        replies: Arc<PendingReplies>,
        channel: TenantLineChannel,
        agent: AgentKey,
        other: TenantId,
    }

    async fn claim(store: &Store, t: TenantId, by: &str, group: &str) {
        let now = Utc::now();
        let code = store
            .tenant(t)
            .create_line_code(LineCodeKind::Group, by, now)
            .await
            .unwrap()
            .code;
        let r = store
            .operator()
            .redeem_group_code(&code, group, "g", 100, 100, now)
            .await
            .unwrap();
        assert!(matches!(r, agents_store::GroupRedeem::Claimed { .. }));
    }

    async fn link(store: &Store, _t: TenantId, owner: &str, line_user: &str) {
        agents_store::testing::bind_line(store, owner, line_user, "name").await;
    }

    /// Test tenant: owner `o1` linked as `U1`, group `G` (7 members) bound
    /// to agent `helper`, which is also the default agent. Other tenant:
    /// owner `ob` linked as `UB`, group `GB`.
    async fn fixture() -> Fixture {
        let store = Store::open_in_memory().await.unwrap();
        let spec = agent_spec("helper");
        register_test_agents(&store, std::slice::from_ref(&spec))
            .await
            .unwrap();
        let t = store.tenant(TEST_TENANT_ID);
        t.add_member("o1", TenantRole::Owner).await.unwrap();
        claim(&store, TEST_TENANT_ID, "o1", "G").await;
        t.bind_channel("line", "G", spec.key, "o1").await.unwrap();
        t.set_default_agent(Some(spec.key)).await.unwrap();
        link(&store, TEST_TENANT_ID, "o1", "U1").await;

        let other = store.operator().create_tenant("b", "ob").await.unwrap().id;
        claim(&store, other, "ob", "GB").await;
        link(&store, other, "ob", "UB").await;

        let api = Arc::new(FakeLineApi::new());
        api.state
            .lock()
            .unwrap()
            .member_counts
            .insert("G".into(), 7);
        let replies = Arc::new(PendingReplies::new(WINDOW));
        let shared = Arc::new(LineShared::new(api.clone(), store.clone(), replies.clone()));
        Fixture {
            channel: TenantLineChannel::new(TEST_TENANT_ID, shared),
            store,
            api,
            replies,
            agent: spec.key,
            other,
        }
    }

    impl Fixture {
        fn pending(&self, chat: &str, token: &str, age: Duration) {
            self.replies.put(
                chat,
                PendingReply {
                    reply_token: token.into(),
                    quote_token: Some(format!("q-{token}")),
                    received: Instant::now().checked_sub(age).unwrap(),
                },
            );
        }

        fn recorded(&self) -> Vec<NewLinePush> {
            lock(&self.channel.shared.recorded).clone()
        }

        async fn send(
            &self,
            target: OutboundTarget,
            text: &str,
            purpose: OutboundPurpose,
        ) -> Result<ConversationRef, ChannelError> {
            self.channel
                .send_with(
                    target,
                    OutboundMessage { text: text.into() },
                    OutboundContext {
                        purpose,
                        agent: None,
                    },
                )
                .await
        }
    }

    fn group(key: &str) -> OutboundTarget {
        OutboundTarget::Conversation(ConversationRef {
            channel_kind: "line".into(),
            channel_key: key.into(),
            conversation_key: key.into(),
        })
    }

    fn dm(discord_user: &str) -> OutboundTarget {
        OutboundTarget::Conversation(ConversationRef {
            channel_kind: "line".into(),
            channel_key: crate::DM_CHANNEL_KEY.into(),
            conversation_key: discord_user.into(),
        })
    }

    #[tokio::test]
    async fn reply_within_window_quotes_the_trigger() {
        let f = fixture().await;
        f.pending("G", "r1", Duration::from_secs(10));
        let conv = f
            .send(group("G"), "**hello**", OutboundPurpose::Reply)
            .await
            .unwrap();
        assert_eq!(conv.conversation_key, "G");
        assert_eq!(
            f.api.calls(),
            [Call::Reply {
                reply_token: "r1".into(),
                messages: vec![LineMessage::Text {
                    text: "hello".into(),
                    quote_token: Some("q-r1".into()),
                }],
            }]
        );
        assert!(f.recorded().is_empty());
        // The token is used once: the next message is pushed.
        f.send(group("G"), "again", OutboundPurpose::Reply)
            .await
            .unwrap();
        assert_eq!(f.api.push_count(), 1);
    }

    /// line-reply-first: a second trigger does not replace the first one's
    /// token; each result replies with (and quotes) its own trigger.
    #[tokio::test]
    async fn queued_triggers_each_reply_with_their_own_token() {
        let f = fixture().await;
        f.pending("G", "r1", Duration::from_secs(70));
        f.pending("G", "r2", Duration::from_secs(30));
        f.send(group("G"), "first", OutboundPurpose::Reply)
            .await
            .unwrap();
        f.send(group("G"), "second", OutboundPurpose::Reply)
            .await
            .unwrap();
        let replies: Vec<(String, Option<String>)> = f
            .api
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::Reply {
                    reply_token,
                    messages,
                } => {
                    let LineMessage::Text { quote_token, .. } = &messages[0];
                    Some((reply_token, quote_token.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            replies,
            [
                ("r1".to_owned(), Some("q-r1".to_owned())),
                ("r2".to_owned(), Some("q-r2".to_owned())),
            ]
        );
        assert_eq!(f.api.push_count(), 0);
    }

    /// An empty result still uses up its trigger's token, so the next
    /// result replies with its own.
    #[tokio::test]
    async fn empty_result_drops_its_token() {
        let f = fixture().await;
        f.pending("G", "r1", Duration::from_secs(5));
        f.pending("G", "r2", Duration::from_secs(1));
        f.send(group("G"), "   ", OutboundPurpose::Reply)
            .await
            .unwrap();
        f.send(group("G"), "answer", OutboundPurpose::Reply)
            .await
            .unwrap();
        assert!(matches!(
            &f.api.calls()[..],
            [Call::Reply { reply_token, .. }] if reply_token == "r2"
        ));
    }

    #[tokio::test]
    async fn a_token_past_the_window_is_still_tried_first() {
        let f = fixture().await;
        f.pending("G", "r1", Duration::from_secs(600));
        f.send(group("G"), "late", OutboundPurpose::Reply)
            .await
            .unwrap();
        assert_eq!(f.api.sent_texts(), [(SentVia::Reply, "late".into())]);
        assert_eq!(f.api.push_count(), 0);
        assert!(f.recorded().is_empty());
    }

    #[tokio::test]
    async fn refused_late_reply_is_pushed_and_recorded_as_run_timeout() {
        let f = fixture().await;
        f.api
            .state
            .lock()
            .unwrap()
            .refused_reply_tokens
            .insert("r1".into());
        f.pending("G", "r1", Duration::from_secs(60));
        f.send(group("G"), "late", OutboundPurpose::Reply)
            .await
            .unwrap();
        assert_eq!(
            f.api.sent_texts(),
            [(SentVia::Push("G".into()), "late".into())]
        );
        let rec = f.recorded();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].reason, LinePushReason::RunTimeout);
        assert_eq!(rec[0].target_kind, LineTargetKind::Group);
        assert_eq!(rec[0].agent_key, Some(f.agent));
        assert_eq!(rec[0].group_members, Some(7));
        assert_eq!(rec[0].message_objects, 1);
        let now = Utc::now();
        let summary = f
            .store
            .tenant(TEST_TENANT_ID)
            .line_push_summary(
                now - chrono::Duration::hours(1),
                now + chrono::Duration::hours(1),
            )
            .await
            .unwrap();
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].pushes, 1);
        assert_eq!(summary[0].estimated_recipients, 7);
    }

    #[tokio::test]
    async fn refused_reply_is_pushed_once() {
        let f = fixture().await;
        f.api
            .state
            .lock()
            .unwrap()
            .refused_reply_tokens
            .insert("r1".into());
        f.pending("G", "r1", Duration::from_secs(1));
        f.send(group("G"), "hi", OutboundPurpose::Reply)
            .await
            .unwrap();
        assert_eq!(
            f.api
                .calls()
                .iter()
                .filter(|c| matches!(c, Call::Push { .. }))
                .count(),
            1
        );
        assert_eq!(
            f.api.sent_texts(),
            [(SentVia::Push("G".into()), "hi".into())]
        );
        assert_eq!(f.recorded()[0].reason, LinePushReason::RunTimeout);
    }

    #[tokio::test]
    async fn twelve_chunks_are_one_reply_and_two_pushes_in_order() {
        let f = fixture().await;
        f.pending("G", "r1", Duration::from_secs(1));
        let paragraphs: Vec<String> = ('a'..='l').map(|c| c.to_string().repeat(4000)).collect();
        f.send(group("G"), &paragraphs.join("\n\n"), OutboundPurpose::Reply)
            .await
            .unwrap();
        let calls = f.api.calls();
        let sizes: Vec<(bool, usize)> = calls
            .iter()
            .filter_map(|c| match c {
                Call::Reply { messages, .. } => Some((true, messages.len())),
                Call::Push { messages, .. } => Some((false, messages.len())),
                _ => None,
            })
            .collect();
        assert_eq!(sizes, [(true, 5), (false, 5), (false, 2)]);
        let texts: Vec<String> = f.api.sent_texts().into_iter().map(|(_, t)| t).collect();
        assert_eq!(texts, paragraphs);
        // Only the first object of the reply quotes.
        let Call::Reply { messages, .. } = &calls[0] else {
            panic!("first call is the reply");
        };
        assert!(matches!(
            &messages[0],
            LineMessage::Text {
                quote_token: Some(_),
                ..
            }
        ));
        assert!(matches!(
            &messages[1],
            LineMessage::Text {
                quote_token: None,
                ..
            }
        ));
        let rec = f.recorded();
        assert_eq!(
            rec.iter().map(|r| r.message_objects).collect::<Vec<_>>(),
            [5, 2]
        );
        // Member count fetched once (cached).
        let counts = calls
            .iter()
            .filter(|c| matches!(c, Call::GroupMemberCount(_)))
            .count();
        assert_eq!(counts, 1);
    }

    #[tokio::test]
    async fn targets_of_other_tenants_fail_without_line_calls() {
        let f = fixture().await;
        f.pending("GB", "rb", Duration::from_secs(1));
        assert!(
            f.send(group("GB"), "x", OutboundPurpose::Reply)
                .await
                .is_err()
        );
        assert!(
            f.send(group("Gnone"), "x", OutboundPurpose::Reply)
                .await
                .is_err()
        );
        assert!(f.send(dm("ob"), "x", OutboundPurpose::Reply).await.is_err());
        assert!(
            f.send(dm("nobody"), "x", OutboundPurpose::Reply)
                .await
                .is_err()
        );
        let new_in_other = OutboundTarget::NewConversation {
            channel_kind: "line".into(),
            channel_key: "GB".into(),
            title: "t".into(),
        };
        assert!(
            f.send(new_in_other, "x", OutboundPurpose::Schedule)
                .await
                .is_err()
        );
        let wrong_key = OutboundTarget::Conversation(ConversationRef {
            channel_kind: "line".into(),
            channel_key: "G".into(),
            conversation_key: "GB".into(),
        });
        assert!(
            f.send(wrong_key, "x", OutboundPurpose::Reply)
                .await
                .is_err()
        );
        let discord = OutboundTarget::Conversation(ConversationRef {
            channel_kind: "discord".into(),
            channel_key: "G".into(),
            conversation_key: "G".into(),
        });
        assert!(f.send(discord, "x", OutboundPurpose::Reply).await.is_err());
        let direct = OutboundTarget::DirectMessage {
            channel_kind: "line".into(),
            user_id: "o1".into(),
        };
        assert!(f.send(direct, "x", OutboundPurpose::Notice).await.is_err());
        assert!(f.api.calls().is_empty());
        assert!(f.recorded().is_empty());
        // The other tenant's own channel reaches its group.
        let theirs = TenantLineChannel::new(f.other, f.channel.shared.clone());
        theirs
            .send(group("GB"), OutboundMessage { text: "ok".into() })
            .await
            .unwrap();
        assert_eq!(f.api.calls().len(), 1);
    }

    #[tokio::test]
    async fn dm_maps_the_owner_to_the_linked_line_user() {
        let f = fixture().await;
        f.pending("U1", "r1", Duration::from_secs(1));
        f.send(dm("o1"), "hi", OutboundPurpose::Reply)
            .await
            .unwrap();
        // 1:1 replies do not quote.
        assert_eq!(
            f.api.calls(),
            [Call::Reply {
                reply_token: "r1".into(),
                messages: vec![LineMessage::text("hi")],
            }]
        );
        f.api.clear_calls();
        f.send(dm("o1"), "later", OutboundPurpose::Proposal)
            .await
            .unwrap();
        assert_eq!(
            f.api.sent_texts(),
            [(SentVia::Push("U1".into()), "later".into())]
        );
        let rec = f.recorded();
        assert_eq!(rec[0].target_kind, LineTargetKind::User);
        assert_eq!(rec[0].reason, LinePushReason::Proposal);
        assert_eq!(rec[0].group_members, None);
        assert_eq!(rec[0].agent_key, Some(f.agent));
        assert!(
            !f.api
                .calls()
                .iter()
                .any(|c| matches!(c, Call::GroupMemberCount(_)))
        );
    }

    #[tokio::test]
    async fn demoted_owner_is_not_a_target() {
        let f = fixture().await;
        let t = f.store.tenant(TEST_TENANT_ID);
        t.add_member("o2", TenantRole::Owner).await.unwrap();
        assert!(t.set_member_role("o1", TenantRole::Admin).await.unwrap());
        assert!(f.send(dm("o1"), "x", OutboundPurpose::Reply).await.is_err());
        assert!(f.api.calls().is_empty());
    }

    #[tokio::test]
    async fn proposal_notice_keeps_the_reply_token_for_the_answer() {
        let f = fixture().await;
        f.pending("G", "r1", Duration::from_secs(1));
        // The notice is sent mid-run: pushed, recorded as a proposal.
        f.send(group("G"), "proposal notice", OutboundPurpose::Proposal)
            .await
            .unwrap();
        // The run's answer still gets the free reply.
        f.send(group("G"), "answer", OutboundPurpose::Reply)
            .await
            .unwrap();
        let sent = f.api.sent_texts();
        assert_eq!(
            sent[0],
            (SentVia::Push("G".into()), "proposal notice".into())
        );
        assert_eq!(sent[1], (SentVia::Reply, "answer".into()));
        let rec = f.recorded();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].reason, LinePushReason::Proposal);
    }

    #[tokio::test]
    async fn new_conversation_pushes_with_title_and_sched_key() {
        let f = fixture().await;
        f.pending("G", "r1", Duration::from_secs(1));
        let target = OutboundTarget::NewConversation {
            channel_kind: "line".into(),
            channel_key: "G".into(),
            title: "Daily report".into(),
        };
        let conv = f
            .send(target, "all good", OutboundPurpose::Schedule)
            .await
            .unwrap();
        assert_eq!(conv.channel_kind, "line");
        assert_eq!(conv.channel_key, "G");
        let id = conv.conversation_key.strip_prefix("sched:").unwrap();
        assert!(id.parse::<TenantId>().is_ok(), "uuid: {id}");
        assert_eq!(
            f.api.sent_texts(),
            [(SentVia::Push("G".into()), "Daily report\nall good".into())]
        );
        assert_eq!(f.recorded()[0].reason, LinePushReason::Schedule);
        // Following up in the sched conversation pushes to the group and
        // leaves the group's pending reply alone.
        f.send(
            OutboundTarget::Conversation(conv),
            "more",
            OutboundPurpose::Schedule,
        )
        .await
        .unwrap();
        assert_eq!(f.api.push_count(), 2);
        assert!(f.replies.take("G").is_some());
    }

    #[tokio::test]
    async fn empty_text_sends_nothing() {
        let f = fixture().await;
        let conv = f
            .send(group("G"), "  \n ", OutboundPurpose::Reply)
            .await
            .unwrap();
        assert_eq!(conv.channel_key, "G");
        assert!(f.api.calls().is_empty());
    }

    #[tokio::test]
    async fn context_agent_and_notice_reason() {
        let f = fixture().await;
        let other_agent = AgentKey::random();
        f.channel
            .send_with(
                group("G"),
                OutboundMessage { text: "n".into() },
                OutboundContext {
                    purpose: OutboundPurpose::Notice,
                    agent: Some(other_agent),
                },
            )
            .await
            .unwrap();
        let rec = f.recorded();
        assert_eq!(rec[0].reason, LinePushReason::System);
        assert_eq!(rec[0].agent_key, Some(other_agent));
    }

    #[tokio::test]
    async fn unknown_member_count_is_none() {
        let f = fixture().await;
        claim(&f.store, TEST_TENANT_ID, "o1", "G2").await;
        f.send(group("G2"), "x", OutboundPurpose::Schedule)
            .await
            .unwrap();
        let rec = f.recorded();
        assert_eq!(rec[0].group_members, None);
        // Unbound group: no agent from the binding.
        assert_eq!(rec[0].agent_key, None);
    }

    #[tokio::test]
    async fn push_failure_is_an_error_and_not_recorded() {
        let f = fixture().await;
        f.api.state.lock().unwrap().push_error = Some(LineApiError::RateLimited);
        assert!(
            f.send(group("G"), "x", OutboundPurpose::Reply)
                .await
                .is_err()
        );
        assert!(f.recorded().is_empty());
    }

    #[tokio::test]
    async fn loading_is_throttled_and_only_for_dms() {
        let f = fixture().await;
        let OutboundTarget::Conversation(c) = dm("o1") else {
            unreachable!()
        };
        f.channel.indicate_working(&c).await.unwrap();
        f.channel.indicate_working(&c).await.unwrap();
        assert_eq!(
            f.api.calls(),
            [Call::StartLoading(LoadingTarget {
                user_id: "U1".into(),
                seconds: 60,
            })]
        );
        // Due again after the refresh interval.
        assert!(
            f.channel
                .shared
                .loading_due("U1", Instant::now() + LOADING_REFRESH)
        );
        f.api.clear_calls();
        let OutboundTarget::Conversation(g) = group("G") else {
            unreachable!()
        };
        f.channel.indicate_working(&g).await.unwrap();
        assert!(f.api.calls().is_empty());
        let OutboundTarget::Conversation(stranger) = dm("ob") else {
            unreachable!()
        };
        assert!(f.channel.indicate_working(&stranger).await.is_err());
        assert!(f.api.calls().is_empty());
    }

    #[tokio::test]
    async fn a_message_to_the_chat_resets_the_loading_throttle() {
        let f = fixture().await;
        let OutboundTarget::Conversation(c) = dm("o1") else {
            unreachable!()
        };
        // Run 1: loading started, then its answer is sent.
        f.channel.indicate_working(&c).await.unwrap();
        f.send(dm("o1"), "answer 1", OutboundPurpose::Reply)
            .await
            .unwrap();
        f.api.clear_calls();
        // Run 2 right after: the animation (ended by the answer) starts
        // again immediately, not after the refresh interval.
        f.channel.indicate_working(&c).await.unwrap();
        assert_eq!(
            f.api.calls(),
            [Call::StartLoading(LoadingTarget {
                user_id: "U1".into(),
                seconds: 60,
            })]
        );
    }
}
