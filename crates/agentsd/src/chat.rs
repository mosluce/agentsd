//! The chat path: an inbound channel message of a tenant becomes one agent
//! run (through the platform's tool loop) whose reply is sent back to the
//! same conversation, through the tenant's own bot.
//!
//! Every message is handled for exactly one tenant: each bot connection
//! hands its messages to a [`TenantChat`] bound to the connection's tenant
//! ([`ChatHandler::for_tenant`]), and bindings and agents are only looked up
//! within that tenant.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use agents_agent_loop::{ConversationTarget, InputImage, MessageContext, RunObserver, RunResult};
use agents_channel_discord::attachments::{
    DEFAULT_MAX_BYTES, InboxResult, SkippedAttachment, append_attachment_note,
    download_attachments_with, sanitize_filename,
};
use agents_channel_discord::typing::start_typing;
use agents_core::channel::{
    AttachmentAccess, Author, ChannelAdapter, ChannelError, ConversationRef, InboundHandler,
    InboundMessage, InboundRoute, MessageRef, OutboundContext, OutboundMessage, OutboundPurpose,
    OutboundTarget, RunStatus, TenantChannels,
};
use agents_core::config::LimitsConfig;
use agents_core::order::{ConversationOrder, Turn};
use agents_core::rate_limit::{Decision, SlidingWindow};
use agents_core::{AgentKey, AgentSpec, ProgressDisplay, TenantId, TenantRole};
use agents_store::{
    EventDetail, IdentityKind, NewSecurityEvent, RateLimitScope, SecurityEventKind, SecurityLog,
    Store,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::watch;

use crate::messages;
use crate::progress::{ProgressConfig, ProgressRenderer};
use crate::runner::{AgentRunner, RunKind};
use crate::schedule_tools::ChatOrigin;

/// Everything the chat path needs.
pub struct ChatDeps {
    pub store: Store,
    pub runner: Arc<AgentRunner>,
    /// Each tenant's adapters, matched by `kind()` against the
    /// conversation's `channel_kind`; replies go through the tenant's own.
    pub channels: Arc<dyn TenantChannels>,
    /// Client used to download message attachments.
    pub http: reqwest::Client,
    /// Download access for attachment URLs that need more than a plain GET
    /// (LINE's `line-content:` URLs, with the platform's token); empty:
    /// every attachment is fetched with a plain GET (Discord).
    pub attachment_access: Vec<Arc<dyn AttachmentAccess>>,
    /// Per-file cap for downloaded attachments.
    pub max_attachment_bytes: u64,
    /// Images of one message shown to the model (`[limits]
    /// images_per_message`); 0 sends none.
    pub images_per_message: usize,
    /// Messages accepted per user and tenant (`None`: unlimited).
    pub user_throttle: Option<UserThrottle>,
}

impl ChatDeps {
    pub const DEFAULT_MAX_ATTACHMENT_BYTES: u64 = DEFAULT_MAX_BYTES;
}

/// Source of the monotonic time the user throttle counts with.
pub type InstantSource = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Most `(tenant, user)` keys the user throttle tracks at once.
const USER_THROTTLE_MAX_KEYS: usize = 100_000;

/// At most `limit` messages of one Discord user per tenant are accepted for
/// a run within any `window` (security-hardening D9). Scheduled runs do not
/// pass through the chat path and are never counted.
pub struct UserThrottle {
    window: SlidingWindow<(TenantId, String)>,
    now: InstantSource,
}

impl UserThrottle {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            window: SlidingWindow::new(limit, window, USER_THROTTLE_MAX_KEYS),
            now: Arc::new(Instant::now),
        }
    }

    /// The throttle of `[limits]`; `None` when `user_messages_per_window`
    /// is 0 (disabled).
    pub fn from_limits(limits: &LimitsConfig) -> Option<Self> {
        (limits.user_messages_per_window > 0).then(|| {
            Self::new(
                limits.user_messages_per_window,
                Duration::from_secs(limits.user_message_window_secs),
            )
        })
    }

    /// Counts with `now` instead of the system's monotonic clock (tests).
    pub fn with_clock(mut self, now: InstantSource) -> Self {
        self.now = now;
        self
    }

    fn check(&self, tenant: TenantId, user_id: &str) -> Decision {
        self.window
            .check(&(tenant, user_id.to_owned()), (self.now)())
    }
}

/// Runs the bound agent of a tenant's message and replies.
///
/// [`ChatHandler::handle_for`] (and [`TenantChat`]'s
/// [`InboundHandler::handle`]) return once the reply has been sent; bot
/// connections call it from a task per message. Messages of one conversation are
/// processed one at a time, in arrival order (see [`AgentRunner::run`]).
///
/// A conversation is continued per agent: the history belongs to
/// `(agent, channel kind, conversation key)`, so after a channel is rebound
/// to another agent, that agent starts without the previous agent's
/// history in the same thread.
pub struct ChatHandler {
    deps: ChatDeps,
    accepting: AtomicBool,
    in_flight: watch::Sender<usize>,
    /// Timing of progress messages (design D4 of discord-progress-feedback).
    progress: Mutex<ProgressConfig>,
    /// Replaceable by [`ChatHandler::set_user_throttle`] (tests).
    throttle: Mutex<Option<Arc<UserThrottle>>>,
    security_log: SecurityLog,
    /// `public_url` without a trailing slash, for console links in notices
    /// ([`ChatHandler::set_console_url`]); unset: no links.
    console_url: OnceLock<String>,
    /// Order of the messages of each conversation, from hand-over until
    /// their run queues for the conversation's lock (inbound-ingress-split
    /// D4).
    order: ConversationOrder,
}

/// Counts a message as in flight until dropped.
struct InFlight<'a>(&'a watch::Sender<usize>);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

impl ChatHandler {
    pub fn new(mut deps: ChatDeps) -> Self {
        let throttle = deps.user_throttle.take().map(Arc::new);
        let security_log = SecurityLog::new(&deps.store);
        Self {
            deps,
            accepting: AtomicBool::new(true),
            in_flight: watch::Sender::new(0),
            order: ConversationOrder::new(),
            progress: Mutex::new(ProgressConfig::default()),
            throttle: Mutex::new(throttle),
            security_log,
            console_url: OnceLock::new(),
        }
    }

    /// The console's base URL (`public_url`), linked from notices such as
    /// the LINE "not bound" reply. Only the first call takes effect.
    pub fn set_console_url(&self, url: &str) {
        if self
            .console_url
            .set(crate::line::console_base(url))
            .is_err()
        {
            tracing::debug!("console URL already set");
        }
    }

    /// Replaces the per-user message throttle (`None`: unlimited) for
    /// messages handled from now on; the counts start over.
    pub fn set_user_throttle(&self, throttle: Option<UserThrottle>) {
        *self.throttle.lock().unwrap_or_else(|e| e.into_inner()) = throttle.map(Arc::new);
    }

    /// Whether the author of `msg` may start another run now. A refused
    /// author gets one reply per window (and one `rate_limited` security
    /// event); further refusals in that window stay silent.
    async fn admit(
        &self,
        tenant: TenantId,
        msg: &InboundMessage,
        channel: &dyn ChannelAdapter,
    ) -> bool {
        let throttle = self
            .throttle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(throttle) = throttle else {
            return true;
        };
        let user = &msg.author.id;
        match throttle.check(tenant, user) {
            Decision::Allowed => true,
            Decision::Limited {
                first_in_window, ..
            } => {
                tracing::info!(%tenant, user = %user, first_in_window, "message refused by the per-user limit");
                if first_in_window {
                    send(
                        channel,
                        &msg.conversation,
                        messages::USER_RATE_LIMITED,
                        NOTICE,
                    )
                    .await;
                    self.security_log
                        .record_now(
                            NewSecurityEvent::new(SecurityEventKind::RateLimited)
                                .tenant(tenant)
                                .actor(user.clone())
                                .subject(throttle_subject(&msg.conversation.channel_kind, user))
                                .detail(EventDetail {
                                    rate_limit_scope: Some(RateLimitScope::DiscordMessage),
                                    ..EventDetail::default()
                                }),
                        )
                        .await;
                }
                false
            }
        }
    }

    /// Changes the timing of progress messages for runs started from now on
    /// (tests use short delays).
    pub fn set_progress_config(&self, cfg: ProgressConfig) {
        *self.progress.lock().unwrap_or_else(|e| e.into_inner()) = cfg;
    }

    fn progress_config(&self) -> ProgressConfig {
        *self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// New messages are dropped (logged without content, nothing is sent):
    /// the worker stops its queue consumer before this, so only a message
    /// handed over in that last moment can arrive afterwards
    /// (inbound-ingress-split 6.6). Runs already queued or in progress
    /// continue (until the shutdown cancels them).
    pub fn stop_accepting(&self) {
        self.accepting.store(false, Ordering::SeqCst);
    }

    /// Number of messages queued or being processed.
    pub fn in_flight(&self) -> usize {
        *self.in_flight.borrow()
    }

    /// Resolves once no message is queued or being processed.
    pub async fn wait_idle(&self) {
        let mut rx = self.in_flight.subscribe();
        // The sender lives in `self`, so this cannot fail.
        let _ = rx.wait_for(|n| *n == 0).await;
    }

    fn enter(&self) -> InFlight<'_> {
        self.in_flight.send_modify(|n| *n += 1);
        InFlight(&self.in_flight)
    }

    /// The handler of `tenant`'s inbound messages.
    pub fn for_tenant(self: &Arc<Self>, tenant: TenantId) -> TenantChat {
        TenantChat {
            tenant,
            chat: self.clone(),
        }
    }

    /// Handles one inbound message of `tenant` and returns once the reply
    /// has been sent.
    pub async fn handle_for(&self, tenant: TenantId, msg: InboundMessage) {
        self.handle_in_turn_for(tenant, msg, Turn::none()).await;
    }

    /// Reserves `msg`'s place among the messages of its conversation (see
    /// [`agents_core::order`]).
    pub fn reserve_for(&self, tenant: TenantId, msg: &InboundMessage) -> Turn {
        let conv = &msg.conversation;
        self.order.reserve(format!(
            "{tenant}\u{1f}{}\u{1f}{}",
            conv.channel_kind, conv.conversation_key
        ))
    }

    /// [`ChatHandler::handle_for`] once the messages handed over before
    /// `msg` in its conversation have queued for their runs; passes `turn`
    /// on once this message's run has queued (or it ends without a run).
    pub async fn handle_in_turn_for(&self, tenant: TenantId, msg: InboundMessage, turn: Turn) {
        // The adapter hands messages over as they arrive; this is the closest
        // the platform gets to the time the message was sent.
        let received_at = Utc::now();
        let _in_flight = self.enter();
        agents_core::order::in_turn(turn, self.process(tenant, msg, received_at)).await;
    }

    async fn process(&self, tenant: TenantId, msg: InboundMessage, received_at: DateTime<Utc>) {
        let conv = msg.conversation.clone();
        let Some(channel) = self.deps.channels.channel(tenant, &conv.channel_kind) else {
            tracing::error!(%tenant, kind = %conv.channel_kind, "no channel to reply through");
            return;
        };
        if !self.accepting.load(Ordering::SeqCst) {
            tracing::warn!(
                %tenant,
                kind = %conv.channel_kind,
                message_id = %msg.message_id,
                "message arrived after shutdown began; dropped"
            );
            return;
        }

        let agent = match self.resolve_agent(tenant, &msg).await {
            Ok(agent) => agent,
            Err(Refusal::Reply(text)) => {
                send(&*channel, &conv, &text, NOTICE).await;
                return;
            }
            Err(Refusal::Silent) => return,
        };
        // After the agent is known (an unbound channel never runs, so it
        // must not use up the quota), before anything shows the message as
        // accepted.
        if !self.admit(tenant, &msg, &*channel).await {
            return;
        }

        // Accepted for a run: mark the message right away, also while it
        // waits for earlier runs of the conversation or a free slot.
        let source = msg.source.clone();
        set_status(&*channel, &source, RunStatus::Working).await;

        let progress = self.start_progress(tenant, &agent, &channel, &conv).await;
        let (text, success) = self
            .run_turn(&agent, &channel, msg, received_at, progress.observer())
            .await;
        // The reply first, so the thread is never left without either.
        let reply = OutboundContext {
            purpose: OutboundPurpose::Reply,
            agent: Some(agent.key),
        };
        send(&*channel, &conv, &text, reply).await;
        progress.finish(success).await;
        let status = if success {
            RunStatus::Done
        } else {
            RunStatus::Failed
        };
        set_status(&*channel, &source, status).await;
    }

    /// The progress message of a run, per the agent's setting (default
    /// `delete` when it cannot be read).
    async fn start_progress(
        &self,
        tenant: TenantId,
        agent: &AgentSpec,
        channel: &Arc<dyn ChannelAdapter>,
        conv: &ConversationRef,
    ) -> ProgressRenderer {
        let display = match self
            .deps
            .store
            .tenant(tenant)
            .progress_display(agent.key)
            .await
        {
            Ok(Some(display)) => display,
            Ok(None) => ProgressDisplay::default(),
            Err(e) => {
                tracing::warn!(agent = %agent.id, error = %e, "cannot read progress display setting");
                ProgressDisplay::default()
            }
        };
        ProgressRenderer::start(
            channel.clone(),
            conv.clone(),
            display,
            self.progress_config(),
        )
    }

    /// The agent that handles `msg` of `tenant`: for [`InboundRoute::Bound`]
    /// the agent bound to the conversation's channel, for
    /// [`InboundRoute::OwnerDirect`] the tenant's default agent (only
    /// for an owner of the tenant). The channel adapter already filters
    /// unbound channels, non-owners and disabled agents; this guards
    /// against changes in between. A disabled agent never reaches the model
    /// or the sandbox.
    async fn resolve_agent(
        &self,
        tenant: TenantId,
        msg: &InboundMessage,
    ) -> Result<AgentSpec, Refusal> {
        match msg.route {
            InboundRoute::Bound => match self.resolve_bound(tenant, &msg.conversation).await {
                Ok(spec) => Ok(spec),
                Err(BoundError::NotBound) => Err(Refusal::Reply(
                    self.not_bound_text(tenant, &msg.conversation).await,
                )),
                Err(BoundError::Other(text)) => Err(Refusal::Reply(text)),
            },
            InboundRoute::OwnerDirect => {
                if !self
                    .is_owner(tenant, &msg.source.channel_kind, &msg.author.id)
                    .await
                {
                    // Not answered at all (discord-direct-messages).
                    tracing::info!(%tenant, user = %msg.author.id, "direct message from a non-owner ignored");
                    return Err(Refusal::Silent);
                }
                self.resolve_default_agent(tenant)
                    .await
                    .map_err(Refusal::Reply)
            }
            InboundRoute::ConsoleDirect => self.resolve_console_direct(tenant, msg).await,
        }
    }

    /// The agent of a console member's direct message (console-webchat
    /// D2): the conversation's `channel_key` is the agent's key. The
    /// author must still be a member (a person id); a member removed in
    /// between gets no answer, like any other non-member.
    async fn resolve_console_direct(
        &self,
        tenant: TenantId,
        msg: &InboundMessage,
    ) -> Result<AgentSpec, Refusal> {
        match self.deps.store.tenant(tenant).member(&msg.author.id).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                tracing::info!(%tenant, "console direct message from a non-member ignored");
                return Err(Refusal::Silent);
            }
            Err(e) => {
                tracing::error!(%tenant, error = %e, "member lookup failed");
                return Err(Refusal::Reply(messages::RUN_FAILED.to_owned()));
            }
        }
        let Ok(key) = msg.conversation.channel_key.parse::<AgentKey>() else {
            tracing::warn!(%tenant, channel = %msg.conversation.channel_key, "console direct message with an invalid agent key");
            return Err(Refusal::Silent);
        };
        let Some(agent) = self.deps.runner.directory().get_in(tenant, key) else {
            return Err(Refusal::Reply(messages::CONSOLE_AGENT_GONE.to_owned()));
        };
        if agent.disabled {
            return Err(Refusal::Reply(messages::agent_disabled(&agent.id)));
        }
        Ok(agent)
    }

    /// The reply to a message in a channel no agent is bound to: Discord's
    /// `/agent bind`, or for a LINE group the workspace's LINE page.
    async fn not_bound_text(&self, tenant: TenantId, conv: &ConversationRef) -> String {
        if conv.channel_kind == agents_channel_line::KIND {
            let page = self
                .console_url
                .get()
                .map(|base| crate::line::line_page_url(base, tenant));
            let keyword = match self.deps.store.tenant(tenant).line_trigger_keyword().await {
                Ok(k) => k,
                Err(e) => {
                    tracing::warn!(%tenant, error = %e, "line: trigger keyword lookup failed");
                    None
                }
            };
            return messages::line_not_bound(
                page.as_deref(),
                keyword
                    .as_deref()
                    .unwrap_or(agents_store::DEFAULT_LINE_KEYWORD),
            );
        }
        if conv.channel_kind == agents_store::CONSOLE_CHANNEL_KIND {
            return messages::CONSOLE_SESSION_GONE.to_owned();
        }
        messages::NOT_BOUND.to_owned()
    }

    /// The agent bound to the conversation's channel.
    async fn resolve_bound(
        &self,
        tenant: TenantId,
        conv: &ConversationRef,
    ) -> Result<AgentSpec, BoundError> {
        let binding = self
            .deps
            .store
            .tenant(tenant)
            .channel_binding(&conv.channel_kind, &conv.channel_key)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "binding lookup failed");
                BoundError::Other(messages::RUN_FAILED.to_owned())
            })?;
        let Some(binding) = binding else {
            return Err(BoundError::NotBound);
        };
        // The current definition, from the agent directory.
        let Some(agent) = self
            .deps
            .runner
            .directory()
            .get_in(tenant, binding.agent_key)
        else {
            tracing::warn!(agent = %binding.agent_slug, channel = %conv.channel_key, "channel bound to unknown agent");
            return Err(BoundError::Other(messages::agent_unknown(
                &binding.agent_slug,
            )));
        };
        if agent.disabled {
            return Err(BoundError::Other(messages::agent_disabled(&agent.id)));
        }
        Ok(agent)
    }

    /// Whether the author of a direct message on `channel_kind` is an owner
    /// of `tenant` (console-line-login D5): a Discord author is a Discord
    /// user id, found through the person bound to it; a LINE 1:1 author is
    /// already a person id (the LINE side resolved it). A failed lookup
    /// counts as "no" (fail closed).
    async fn is_owner(&self, tenant: TenantId, channel_kind: &str, author_id: &str) -> bool {
        let store = self.deps.store.tenant(tenant);
        let member = if channel_kind == "line" {
            store.member(author_id).await
        } else {
            store
                .member_by_identity(IdentityKind::Discord, author_id)
                .await
        };
        match member {
            Ok(member) => member.is_some_and(|m| m.role == TenantRole::Owner),
            Err(e) => {
                tracing::error!(%tenant, error = %e, "owner lookup failed");
                false
            }
        }
    }

    /// The key of `tenant`'s default agent, if one is set.
    async fn default_agent_key(&self, tenant: TenantId) -> Result<Option<AgentKey>, String> {
        self.deps
            .store
            .tenant(tenant)
            .default_agent()
            .await
            .map_err(|e| {
                tracing::error!(%tenant, error = %e, "default agent lookup failed");
                messages::RUN_FAILED.to_owned()
            })
    }

    /// `tenant`'s default agent, enabled.
    async fn resolve_default_agent(&self, tenant: TenantId) -> Result<AgentSpec, String> {
        let Some(key) = self.default_agent_key(tenant).await? else {
            return Err(messages::DEFAULT_AGENT_NOT_SET.to_owned());
        };
        // The current definition; an agent deleted in between counts as
        // not set.
        let Some(agent) = self.deps.runner.directory().get_in(tenant, key) else {
            return Err(messages::DEFAULT_AGENT_NOT_SET.to_owned());
        };
        if agent.disabled {
            return Err(messages::default_agent_disabled(&agent.id));
        }
        Ok(agent)
    }

    /// Starts a new, empty direct-message conversation `conv` of `tenant`'s
    /// owner `owner` (the `/new` command): waits for the run in progress in
    /// the default agent's conversation (and runs queued before it),
    /// then supersedes every active conversation under the conversation key
    /// (all agents). Old messages are kept. Fails without changing anything
    /// if `owner` is not an owner of the tenant.
    pub async fn reset_direct_for(
        &self,
        tenant: TenantId,
        owner: &Author,
        conv: ConversationRef,
    ) -> Result<(), ChannelError> {
        if !self.is_owner(tenant, &conv.channel_kind, &owner.id).await {
            return Err(ChannelError::Other(
                "only an owner of the workspace can reset the direct-message conversation".into(),
            ));
        }
        let store = self.deps.store.tenant(tenant);
        let supersede = async {
            store
                .supersede_conversations_by_key(&conv.channel_kind, &conv.conversation_key)
                .await
                .map_err(|e| {
                    tracing::error!(%tenant, error = %e, "cannot reset direct-message conversation");
                    ChannelError::Other("the conversation could not be reset".into())
                })
        };
        let key = self
            .default_agent_key(tenant)
            .await
            .map_err(ChannelError::Other)?;
        let superseded = match key {
            Some(key) => {
                self.deps
                    .runner
                    .in_conversation_turn(
                        tenant,
                        key,
                        &conv.channel_kind,
                        &conv.conversation_key,
                        supersede,
                    )
                    .await?
            }
            // No agent runs there; nothing to wait for.
            None => supersede.await?,
        };
        tracing::info!(%tenant, conversation = %conv.conversation_key, superseded, "direct-message conversation reset");
        Ok(())
    }

    /// Starts a new, empty conversation in place of the bound conversation
    /// `conv` of `tenant` (a LINE group's `@OA /new`): waits for the run in
    /// progress in the bound agent's conversation (and runs queued before
    /// it), then supersedes every active conversation under the
    /// conversation key (all agents, so rebinding back never resumes an old
    /// history). Old messages are kept. Without a binding nothing runs
    /// there, so nothing is waited for.
    pub async fn reset_conversation_for(
        &self,
        tenant: TenantId,
        conv: ConversationRef,
    ) -> Result<(), ChannelError> {
        let store = self.deps.store.tenant(tenant);
        let supersede = async {
            store
                .supersede_conversations_by_key(&conv.channel_kind, &conv.conversation_key)
                .await
                .map_err(|e| {
                    tracing::error!(%tenant, error = %e, "cannot reset conversation");
                    ChannelError::Other("the conversation could not be reset".into())
                })
        };
        let binding = store
            .channel_binding(&conv.channel_kind, &conv.channel_key)
            .await
            .map_err(|e| {
                tracing::error!(%tenant, error = %e, "binding lookup failed");
                ChannelError::Other("the conversation could not be reset".into())
            })?;
        let superseded = match binding {
            Some(binding) => {
                self.deps
                    .runner
                    .in_conversation_turn(
                        tenant,
                        binding.agent_key,
                        &conv.channel_kind,
                        &conv.conversation_key,
                        supersede,
                    )
                    .await?
            }
            None => supersede.await?,
        };
        tracing::info!(%tenant, kind = %conv.channel_kind, superseded, "conversation reset");
        Ok(())
    }

    /// Starts a new, empty conversation in place of a console member's
    /// direct message `conv` (console-webchat): waits for the run in
    /// progress there (and runs queued before it), then supersedes the
    /// conversation. Old messages are kept. The agent is the
    /// conversation's `channel_key`.
    pub async fn reset_console_direct_for(
        &self,
        tenant: TenantId,
        conv: ConversationRef,
    ) -> Result<(), ChannelError> {
        let key = conv
            .channel_key
            .parse::<AgentKey>()
            .map_err(|_| ChannelError::Other("invalid agent key".into()))?;
        let store = self.deps.store.tenant(tenant);
        let supersede = async {
            store
                .supersede_conversations_by_key(&conv.channel_kind, &conv.conversation_key)
                .await
                .map_err(|e| {
                    tracing::error!(%tenant, error = %e, "cannot reset conversation");
                    ChannelError::Other("the conversation could not be reset".into())
                })
        };
        let superseded = self
            .deps
            .runner
            .in_conversation_turn(
                tenant,
                key,
                &conv.channel_kind,
                &conv.conversation_key,
                supersede,
            )
            .await?;
        tracing::info!(%tenant, superseded, "console direct conversation reset");
        Ok(())
    }

    /// Whether new messages are still handled (false once shutdown began).
    pub fn is_accepting(&self) -> bool {
        self.accepting.load(Ordering::SeqCst)
    }

    /// Runs the agent for one message (reporting progress to `observer`)
    /// and returns the text to reply with and whether the run succeeded (a
    /// reply, possibly empty or incomplete; anything else is a failure).
    async fn run_turn(
        &self,
        agent: &AgentSpec,
        channel: &Arc<dyn ChannelAdapter>,
        msg: InboundMessage,
        received_at: DateTime<Utc>,
        observer: Arc<dyn RunObserver>,
    ) -> (String, bool) {
        let conv = &msg.conversation;
        let _typing = start_typing(channel.clone(), conv.clone());
        let (user_text, images) = self.text_with_attachments(agent, &msg).await;
        let context = MessageContext {
            sent_at: Some(received_at),
            user_name: Some(msg.author.display_name.clone()).filter(|n| !n.trim().is_empty()),
            images,
            // context-editing D4: the runner fills it in from who sent
            // the message (`AgentRunner::skill_edits_note`).
            skill_edits: None,
            // workspace-timezone D2: the runner fills it in from the tenant.
            timezone: None,
        };
        let target = ConversationTarget::Continue {
            channel_kind: conv.channel_kind.clone(),
            conversation_key: conv.conversation_key.clone(),
        };
        // Who asked and where, from the message itself (never from the
        // model): the schedule tools act for this user and post proposals
        // to this thread.
        let kind = RunKind::Chat(ChatOrigin {
            requester: msg.author.id.clone(),
            channel_kind: conv.channel_kind.clone(),
            guild_id: None,
            channel_id: conv.channel_key.clone(),
            thread_id: conv.conversation_key.clone(),
            route: msg.route,
            requester_name: context.user_name.clone(),
            source_excerpt: source_excerpt(&msg.text),
        });
        let outcome = self
            .deps
            .runner
            .run_observed(agent, target, user_text, context, kind, Some(observer))
            .await;
        let timeout = self.deps.runner.agent_loop().limits().run_timeout;
        let success = matches!(
            outcome.result,
            RunResult::Reply { .. } | RunResult::EmptyReply
        );
        (messages::outcome_text(&outcome, timeout), success)
    }

    /// The message text, plus the `/workspace` paths of attachments saved
    /// into the agent's workspace (and the names of skipped ones), and the
    /// images among the saved attachments to show the model (with a note
    /// per image that is not shown; agent-image-input D1, D7).
    async fn text_with_attachments(
        &self,
        agent: &AgentSpec,
        msg: &InboundMessage,
    ) -> (String, Vec<InputImage>) {
        if msg.attachments.is_empty() {
            return (msg.text.clone(), Vec::new());
        }
        // Hand the workspace to the container's identity first (when the
        // platform runs as root), so the attachments are given to it too
        // and the agent can modify or delete them.
        self.deps.runner.prepare_workspace(agent).await;
        match download_attachments_with(
            &self.deps.http,
            &agent.workspace_dir,
            &msg.message_id,
            &msg.attachments,
            self.deps.max_attachment_bytes,
            &self.deps.attachment_access,
        )
        .await
        {
            Ok(inbox) => {
                let text = append_attachment_note(&msg.text, &inbox);
                let (images, notes) = inbox_images(inbox, self.deps.images_per_message).await;
                (text + &notes, images)
            }
            Err(e) => {
                tracing::warn!(agent = %agent.id, error = %e, "cannot save attachments");
                let inbox = InboxResult {
                    saved: Vec::new(),
                    skipped: msg
                        .attachments
                        .iter()
                        .map(|a| SkippedAttachment {
                            original_name: a.filename.clone(),
                            reason: "could not be saved".to_owned(),
                        })
                        .collect(),
                };
                (append_attachment_note(&msg.text, &inbox), Vec::new())
            }
        }
    }
}

/// File name endings of images a saved attachment without kept bytes (over
/// the 20 MB keep limit) is noted for.
const IMAGE_EXTENSIONS: [&str; 5] = [".jpg", ".jpeg", ".png", ".gif", ".webp"];

/// The images of `inbox` to show the model and the notes for the ones that
/// are not shown, in attachment order (agent-image-input D1, D7).
///
/// A saved file is an image when its bytes are JPEG/PNG/GIF/WebP by magic
/// number; the first `limit` of them are normalized by
/// [`crate::images::prepare`], further ones are noted as over the limit. A
/// file too large to have its bytes kept is noted when its name ends like
/// an image. Other files get nothing (they are only listed as attachments).
/// With `limit` 0 there are no images and no notes. The notes are returned
/// as one string to append to the user text (empty when there are none).
pub async fn inbox_images(inbox: InboxResult, limit: usize) -> (Vec<InputImage>, String) {
    let mut images = Vec::new();
    let mut notes = String::new();
    if limit == 0 {
        return (images, notes);
    }
    let mut seen = 0usize;
    for saved in inbox.saved {
        let path = saved.container_path();
        let reason = match saved.data {
            Some(data) => {
                if crate::images::sniff_media_type(&data).is_none() {
                    continue;
                }
                seen += 1;
                if seen > limit {
                    Some(format!("more than {limit} images in one message"))
                } else {
                    match crate::images::prepare(data, &saved.original_name, &path).await {
                        Ok(image) => {
                            images.push(image);
                            None
                        }
                        Err(skip) => skip.reason(),
                    }
                }
            }
            None => {
                let lower = saved.original_name.to_lowercase();
                IMAGE_EXTENSIONS
                    .iter()
                    .any(|ext| lower.ends_with(ext))
                    .then(|| "larger than 20 MB".to_owned())
            }
        };
        if let Some(reason) = reason {
            notes.push_str(&format!(
                "\n\n[Not shown to you: {} — {reason}. Tell the user if it matters.]",
                sanitize_filename(&saved.original_name)
            ));
        }
    }
    (images, notes)
}

/// The start of a triggering message's text kept with skill revisions
/// made in chat (skill-direct-apply D1): its first
/// [`agents_store::MAX_SKILL_SOURCE_EXCERPT_CHARS`] characters, `None` when
/// it has no text.
pub fn source_excerpt(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| {
        text.chars()
            .take(agents_store::MAX_SKILL_SOURCE_EXCERPT_CHARS)
            .collect()
    })
}

/// Why [`ChatHandler::resolve_bound`] found no agent.
enum BoundError {
    /// No agent is bound to the channel (the reply depends on the channel).
    NotBound,
    /// Answer with this text.
    Other(String),
}

/// Context of platform notices (refusals, "shutting down").
const NOTICE: OutboundContext = OutboundContext {
    purpose: OutboundPurpose::Notice,
    agent: None,
};

/// Subject of a `rate_limited` security event: LINE group authors are
/// `line:<LINE user id>` already; every other author id is a Discord user
/// id (also in LINE 1:1 chats, whose author is the linked owner), shown as
/// `discord:<user id>` as before.
fn throttle_subject(channel_kind: &str, user: &str) -> String {
    // A console author is a person id (console-webchat D9).
    if channel_kind == agents_store::CONSOLE_CHANNEL_KIND {
        return format!("console:{user}");
    }
    let line_prefix = format!("{}:", agents_channel_line::KIND);
    if channel_kind == agents_channel_line::KIND && user.starts_with(&line_prefix) {
        return user.to_owned();
    }
    format!("discord:{user}")
}

/// Why a message is not run.
enum Refusal {
    /// Answer with this text (in the conversation).
    Reply(String),
    /// Do not answer at all (a direct message from a non-owner).
    Silent,
}

/// Shows `status` on the triggering message; best effort (e.g. the bot may
/// lack the Add Reactions permission).
async fn set_status(channel: &dyn ChannelAdapter, msg: &MessageRef, status: RunStatus) {
    if let Err(e) = channel.set_status(msg, status).await {
        tracing::debug!(message = %msg.message_id, ?status, error = %e, "cannot set message status");
    }
}

async fn send(
    channel: &dyn ChannelAdapter,
    conv: &ConversationRef,
    text: &str,
    context: OutboundContext,
) {
    let text = if text.trim().is_empty() {
        messages::EMPTY_REPLY
    } else {
        text
    };
    let msg = OutboundMessage {
        text: text.to_owned(),
    };
    if let Err(e) = channel
        .send_with(OutboundTarget::Conversation(conv.clone()), msg, context)
        .await
    {
        tracing::error!(conversation = %conv.conversation_key, error = %e, "cannot send reply");
    }
}

/// [`InboundHandler`] of one tenant's bot connection: every message it
/// receives is handled for that tenant.
#[derive(Clone)]
pub struct TenantChat {
    tenant: TenantId,
    chat: Arc<ChatHandler>,
}

impl TenantChat {
    pub fn tenant(&self) -> TenantId {
        self.tenant
    }
}

#[async_trait]
impl InboundHandler for TenantChat {
    async fn handle(&self, msg: InboundMessage) {
        self.chat.handle_for(self.tenant, msg).await;
    }

    fn reserve(&self, msg: &InboundMessage) -> Turn {
        self.chat.reserve_for(self.tenant, msg)
    }

    async fn handle_in_turn(&self, msg: InboundMessage, turn: Turn) {
        self.chat.handle_in_turn_for(self.tenant, msg, turn).await;
    }

    async fn reset_direct_conversation(
        &self,
        owner: &Author,
        conversation: ConversationRef,
    ) -> Result<(), ChannelError> {
        self.chat
            .reset_direct_for(self.tenant, owner, conversation)
            .await
    }

    async fn reset_conversation(&self, conversation: ConversationRef) -> Result<(), ChannelError> {
        self.chat
            .reset_conversation_for(self.tenant, conversation)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_subjects_name_the_user_once() {
        assert_eq!(throttle_subject("discord", "42"), "discord:42");
        assert_eq!(throttle_subject("fake", "u1"), "discord:u1");
        assert_eq!(throttle_subject("line", "line:Uabc"), "line:Uabc");
        // A LINE 1:1 author is the linked owner's Discord id.
        assert_eq!(throttle_subject("line", "42"), "discord:42");
        assert_eq!(throttle_subject("console", "p_1"), "console:p_1");
    }
}

#[cfg(test)]
mod image_tests {
    use std::io::Cursor;
    use std::path::PathBuf;

    use agents_channel_discord::attachments::SavedAttachment;
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};

    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, Rgb([10, 200, 30])));
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn saved(name: &str, data: Option<Vec<u8>>) -> SavedAttachment {
        SavedAttachment {
            original_name: name.to_owned(),
            relative_path: PathBuf::from("inbox/42").join(name),
            data,
        }
    }

    fn inbox(saved: Vec<SavedAttachment>) -> InboxResult {
        InboxResult {
            saved,
            skipped: Vec::new(),
        }
    }

    fn note(name: &str, reason: &str) -> String {
        format!("\n\n[Not shown to you: {name} — {reason}. Tell the user if it matters.]")
    }

    #[tokio::test]
    async fn seven_images_send_five_and_note_two() {
        // spec image-input「一次傳 7 張」
        let files = (1..=7)
            .map(|i| saved(&format!("p{i}.png"), Some(png(8 + i, 8))))
            .collect();
        let (images, notes) = inbox_images(inbox(files), 5).await;
        assert_eq!(images.len(), 5);
        let names: Vec<_> = images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["p1.png", "p2.png", "p3.png", "p4.png", "p5.png"]);
        assert_eq!(images[0].path, "/workspace/inbox/42/p1.png");
        assert_eq!(images[0].media_type, "image/png");
        let over = "more than 5 images in one message";
        assert_eq!(notes, note("p6.png", over) + &note("p7.png", over));
    }

    #[tokio::test]
    async fn non_image_gets_no_image_and_no_note() {
        // spec image-input「非圖片附件」
        let pdf = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n".to_vec();
        let files = vec![
            saved("report.pdf", Some(pdf)),
            // A name like an image does not make it one.
            saved("fake.jpg", Some(b"hello".to_vec())),
            saved("big.zip", None),
        ];
        let (images, notes) = inbox_images(inbox(files), 5).await;
        assert!(images.is_empty());
        assert_eq!(notes, "");
    }

    #[tokio::test]
    async fn corrupt_image_is_noted() {
        let mut corrupt = vec![0xFF, 0xD8, 0xFF, 0xE0];
        corrupt.extend_from_slice(&[0u8; 64]);
        let files = vec![
            saved("broken.jpg", Some(corrupt)),
            saved("ok.png", Some(png(4, 4))),
        ];
        let (images, notes) = inbox_images(inbox(files), 5).await;
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].name, "ok.png");
        assert_eq!(notes, note("broken.jpg", "could not be read as an image"));
    }

    #[tokio::test]
    async fn too_large_image_name_is_noted() {
        let files = vec![saved("HUGE.JPEG", None), saved("huge.mov", None)];
        let (images, notes) = inbox_images(inbox(files), 5).await;
        assert!(images.is_empty());
        assert_eq!(notes, note("HUGE.JPEG", "larger than 20 MB"));
    }

    #[tokio::test]
    async fn zero_limit_sends_nothing_and_notes_nothing() {
        let mut corrupt = vec![0xFF, 0xD8, 0xFF, 0xE0];
        corrupt.extend_from_slice(&[0u8; 64]);
        let files = vec![
            saved("a.png", Some(png(4, 4))),
            saved("broken.jpg", Some(corrupt)),
            saved("huge.png", None),
        ];
        let (images, notes) = inbox_images(inbox(files), 0).await;
        assert!(images.is_empty());
        assert_eq!(notes, "");
    }

    #[tokio::test]
    async fn note_uses_sanitized_name() {
        let files = vec![saved("../evil\nname.png", None)];
        let (_, notes) = inbox_images(inbox(files), 1).await;
        // No line break from the name: only the two leading ones.
        assert_eq!(notes.matches('\n').count(), 2, "{notes}");
        assert_eq!(
            notes,
            note(&sanitize_filename("../evil\nname.png"), "larger than 20 MB")
        );
        assert!(!notes.contains(".."), "{notes}");
    }
}
