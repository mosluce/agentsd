//! Blind acceptance tests for the LINE inbound dispatch and the per-tenant
//! outbound adapter (line-channel and line-direct-messages specs, design
//! D2–D9, D12).
//!
//! Written from the specs, the design and the public signatures only: a
//! real [`Dispatcher`] over an in-memory store and [`FakeLineApi`], a
//! recording tenant handler, and [`TenantLineChannel`]s over one
//! [`LineShared`].

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_line::adapter::{LineShared, TenantLineChannel};
use agents_channel_line::api::{LineApi, LineMessage, LoadingTarget};
use agents_channel_line::buffer::{AttachmentBuffer, BUFFER_MAX_PER_KEY, BUFFER_TTL};
use agents_channel_line::departures::Departures;
use agents_channel_line::dispatch::{
    DispatchDeps, Dispatcher, NOTICE_INTERVAL, NoticeLimiter, TenantHandlers,
};
use agents_channel_line::events::{LineEvent, parse_events};
use agents_channel_line::format::LINE_TEXT_LIMIT;
use agents_channel_line::replies::PendingReplies;
use agents_channel_line::resolver::StoreLineResolver;
use agents_channel_line::testing::{Call, FakeLineApi, SentVia, json, webhook_body};
use agents_channel_line::{CONTENT_SCHEME, DM_CHANNEL_KEY, KIND};
use agents_core::channel::{
    Author, ChannelAdapter, ChannelError, ConversationRef, InboundHandler, InboundMessage,
    InboundRoute, MessageRef, OutboundContext, OutboundMessage, OutboundPurpose, OutboundTarget,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentKey, TenantId, TenantRole};
use agents_store::testing::register_test_agents;
use agents_store::{LineCodeKind, Store};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

const WINDOW: Duration = Duration::from_secs(50);
const SHORT_WINDOW: Duration = Duration::from_millis(50);

// ---------------------------------------------------------------------------
// Recording handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Rec {
    Msg(TenantId, InboundMessage),
    Reset(TenantId, ConversationRef),
    ResetDirect(TenantId, Author, ConversationRef),
}

type Log = Arc<Mutex<Vec<Rec>>>;

struct Recorder {
    tenant: TenantId,
    log: Log,
}

#[async_trait]
impl InboundHandler for Recorder {
    async fn handle(&self, msg: InboundMessage) {
        self.log.lock().unwrap().push(Rec::Msg(self.tenant, msg));
    }

    async fn reset_direct_conversation(
        &self,
        owner: &Author,
        conversation: ConversationRef,
    ) -> Result<(), ChannelError> {
        self.log
            .lock()
            .unwrap()
            .push(Rec::ResetDirect(self.tenant, owner.clone(), conversation));
        Ok(())
    }

    async fn reset_conversation(&self, conversation: ConversationRef) -> Result<(), ChannelError> {
        self.log
            .lock()
            .unwrap()
            .push(Rec::Reset(self.tenant, conversation));
        Ok(())
    }
}

struct Handlers {
    log: Log,
}

impl TenantHandlers for Handlers {
    fn handler(&self, tenant: TenantId) -> Arc<dyn InboundHandler> {
        Arc::new(Recorder {
            tenant,
            log: self.log.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

struct Fx {
    api: Arc<FakeLineApi>,
    store: Store,
    disp: Dispatcher,
    shared: Arc<LineShared>,
    buffer: Arc<AttachmentBuffer>,
    departures: Arc<Departures>,
    log: Log,
    now: DateTime<Utc>,
    seq: AtomicUsize,
}

async fn fixture() -> Fx {
    fixture_with(WINDOW, 20).await
}

async fn fixture_with(window: Duration, per_tenant: u32) -> Fx {
    let api = Arc::new(FakeLineApi::new());
    let dyn_api: Arc<dyn LineApi> = api.clone();
    let store = Store::open_in_memory().await.expect("store");
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let buffer = Arc::new(AttachmentBuffer::new(BUFFER_TTL, BUFFER_MAX_PER_KEY));
    let replies = Arc::new(PendingReplies::new(window));
    let departures = Arc::new(Departures::new(store.clone(), dyn_api.clone()));
    let now = Utc::now();
    let disp = Dispatcher::new(DispatchDeps {
        api: dyn_api.clone(),
        store: store.clone(),
        resolver: Arc::new(StoreLineResolver::new(store.clone())),
        handlers: Arc::new(Handlers { log: log.clone() }),
        buffer: buffer.clone(),
        replies: replies.clone(),
        notices: Arc::new(NoticeLimiter::new(NOTICE_INTERVAL)),
        departures: departures.clone(),
        max_groups: 500,
        max_groups_per_tenant: per_tenant,
        console_url: "https://agents.example.com".to_owned(),
        now: Arc::new(move || now),
    });
    let shared = Arc::new(LineShared::new(dyn_api, store.clone(), replies));
    Fx {
        api,
        store,
        disp,
        shared,
        buffer,
        departures,
        log,
        now,
        seq: AtomicUsize::new(0),
    }
}

impl Fx {
    fn next(&self) -> usize {
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Dispatches one raw event and waits for the run it spawned, if any.
    async fn send(&self, raw: Value) {
        let ev = one_event(raw);
        if let Some(h) = self.disp.handle(ev).await {
            tokio::time::timeout(Duration::from_secs(5), h)
                .await
                .expect("spawned run finished")
                .expect("spawned run did not panic");
        }
        // Anything else the dispatcher does in the background.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    /// `@OA <rest>` in `group` from `user`; returns the LINE message id.
    async fn mention(&self, group: &str, user: &str, rest: &str) -> String {
        let n = self.next();
        let mid = format!("m{n}");
        self.send(json::text(
            &format!("ev{n}"),
            json::group_source(group, user),
            &mid,
            &format!("rt-{mid}"),
            &format!("@OA {rest}"),
            Some((0, 3)),
        ))
        .await;
        mid
    }

    async fn group_plain(&self, group: &str, user: &str, text: &str) -> String {
        let n = self.next();
        let mid = format!("m{n}");
        self.send(json::text(
            &format!("ev{n}"),
            json::group_source(group, user),
            &mid,
            &format!("rt-{mid}"),
            text,
            None,
        ))
        .await;
        mid
    }

    async fn group_image(&self, group: &str, user: &str) -> String {
        let n = self.next();
        let mid = format!("img{n}");
        self.send(json::image(
            &format!("ev{n}"),
            json::group_source(group, user),
            &mid,
            &format!("rt-{mid}"),
        ))
        .await;
        mid
    }

    async fn dm_text(&self, user: &str, text: &str) -> String {
        let n = self.next();
        let mid = format!("m{n}");
        self.send(json::text(
            &format!("ev{n}"),
            json::user_source(user),
            &mid,
            &format!("rt-{mid}"),
            text,
            None,
        ))
        .await;
        mid
    }

    async fn dm_image(&self, user: &str) -> String {
        let n = self.next();
        let mid = format!("img{n}");
        self.send(json::image(
            &format!("ev{n}"),
            json::user_source(user),
            &mid,
            &format!("rt-{mid}"),
        ))
        .await;
        mid
    }

    fn records(&self) -> Vec<Rec> {
        self.log.lock().unwrap().clone()
    }

    fn msgs(&self) -> Vec<(TenantId, InboundMessage)> {
        self.records()
            .into_iter()
            .filter_map(|r| match r {
                Rec::Msg(t, m) => Some((t, m)),
                _ => None,
            })
            .collect()
    }

    fn clear(&self) {
        self.log.lock().unwrap().clear();
        self.api.clear_calls();
    }

    fn replies(&self) -> Vec<(String, Vec<LineMessage>)> {
        self.api
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::Reply {
                    reply_token,
                    messages,
                } => Some((reply_token, messages)),
                _ => None,
            })
            .collect()
    }

    fn reply_texts(&self) -> Vec<String> {
        self.replies()
            .into_iter()
            .flat_map(|(_, ms)| ms.into_iter().map(|m| text_of(&m)))
            .collect()
    }

    fn leaves(&self) -> Vec<String> {
        self.api
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::LeaveGroup(g) => Some(g),
                _ => None,
            })
            .collect()
    }

    fn channel(&self, t: TenantId) -> TenantLineChannel {
        TenantLineChannel::new(t, self.shared.clone())
    }

    async fn tenant(&self, name: &str, owner: &str) -> TenantId {
        self.store
            .operator()
            .create_tenant(name, owner)
            .await
            .expect("tenant")
            .id
    }

    async fn agent(&self, t: TenantId, slug: &str) -> AgentKey {
        let mut spec = agent_spec(slug);
        spec.tenant_id = t;
        spec.key = AgentKey::derive(t, &spec.id);
        let key = spec.key;
        register_test_agents(&self.store, &[spec])
            .await
            .expect("agent");
        key
    }

    async fn code(&self, t: TenantId, kind: LineCodeKind, by: &str) -> String {
        self.code_at(t, kind, by, self.now).await
    }

    async fn code_at(
        &self,
        t: TenantId,
        kind: LineCodeKind,
        by: &str,
        at: DateTime<Utc>,
    ) -> String {
        self.store
            .tenant(t)
            .create_line_code(kind, by, at)
            .await
            .expect("code")
            .code
    }

    /// Claims `group` for `t` directly in the store (setup only).
    async fn claim_direct(&self, t: TenantId, by: &str, group: &str) {
        let code = self.code(t, LineCodeKind::Group, by).await;
        let r = self
            .store
            .operator()
            .redeem_group_code(&code, group, "Some group", 500, 20, self.now)
            .await
            .expect("redeem");
        assert!(
            matches!(r, agents_store::GroupRedeem::Claimed { .. }),
            "{r:?}"
        );
    }

    async fn bind(&self, t: TenantId, group: &str, key: AgentKey, by: &str) {
        self.store
            .tenant(t)
            .bind_channel(KIND, group, key, by)
            .await
            .expect("bind");
    }

    async fn group_holder(&self, group: &str) -> Option<TenantId> {
        self.store
            .operator()
            .line_group_owner(group)
            .await
            .expect("owner")
            .map(|(t, _)| t)
    }

    /// Binds LINE user `line_user` to owner `owner`'s person (setup only).
    async fn link_direct(&self, _t: TenantId, owner: &str, line_user: &str) {
        agents_store::testing::bind_line(&self.store, owner, line_user, "LINE name").await;
    }

    /// A claimed, bound group of tenant `name` with agent `assistant`.
    async fn bound_group(&self, name: &str, owner: &str, group: &str) -> (TenantId, AgentKey) {
        let t = self.tenant(name, owner).await;
        let key = self.agent(t, "assistant").await;
        self.claim_direct(t, owner, group).await;
        self.bind(t, group, key, owner).await;
        (t, key)
    }

    /// A tenant whose owner `owner` linked `line_user`, with a default agent.
    async fn linked_owner(&self, name: &str, owner: &str, line_user: &str) -> (TenantId, AgentKey) {
        let t = self.tenant(name, owner).await;
        let key = self.agent(t, "assistant").await;
        self.store
            .tenant(t)
            .set_default_agent(Some(key))
            .await
            .expect("default agent");
        self.link_direct(t, owner, line_user).await;
        (t, key)
    }
}

fn one_event(raw: Value) -> LineEvent {
    let mut evs = parse_events(&webhook_body(&[raw])).expect("parse");
    assert_eq!(evs.len(), 1);
    evs.remove(0)
}

fn text_of(m: &LineMessage) -> String {
    match m {
        LineMessage::Text { text, .. } => text.clone(),
    }
}

fn group_conv(group: &str) -> ConversationRef {
    ConversationRef {
        channel_kind: KIND.to_owned(),
        channel_key: group.to_owned(),
        conversation_key: group.to_owned(),
    }
}

fn dm_conv(discord_user: &str) -> ConversationRef {
    ConversationRef {
        channel_kind: KIND.to_owned(),
        channel_key: DM_CHANNEL_KEY.to_owned(),
        conversation_key: discord_user.to_owned(),
    }
}

fn out(text: &str) -> OutboundMessage {
    OutboundMessage {
        text: text.to_owned(),
    }
}

fn reply_ctx(agent: Option<AgentKey>) -> OutboundContext {
    OutboundContext {
        purpose: OutboundPurpose::Reply,
        agent,
    }
}

// ---------------------------------------------------------------------------
// Claiming groups
// ---------------------------------------------------------------------------

#[tokio::test]
async fn claim_with_valid_code_claims_and_names_the_workspace() {
    let fx = fixture().await;
    let a = fx.tenant("Acme Workspace", "d-owner-a").await;
    fx.api
        .state
        .lock()
        .unwrap()
        .group_names
        .insert("Cg1".into(), "Team chat".into());
    let code = fx.code(a, LineCodeKind::Group, "d-owner-a").await;
    fx.mention("Cg1", "U1", &code).await;

    assert_eq!(fx.group_holder("Cg1").await, Some(a));
    let replies = fx.replies();
    assert_eq!(replies.len(), 1, "one claim reply: {replies:?}");
    assert!(
        fx.reply_texts()[0].contains("Acme Workspace"),
        "reply names the workspace: {:?}",
        fx.reply_texts()
    );
    assert_eq!(fx.api.push_count(), 0, "notices are never pushed");
    assert!(fx.msgs().is_empty(), "a claim starts no run");
    let claims = fx.store.tenant(a).line_group_claims().await.unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].group_id, "Cg1");
}

#[tokio::test]
async fn expired_or_used_code_changes_nothing_and_leaks_no_tenant() {
    let fx = fixture().await;
    let a = fx.tenant("Acme Workspace", "d-owner-a").await;
    // Expired: created 11 minutes before the dispatcher's clock.
    let expired = fx
        .code_at(
            a,
            LineCodeKind::Group,
            "d-owner-a",
            fx.now - chrono::Duration::minutes(11),
        )
        .await;
    fx.mention("Cg1", "U1", &expired).await;
    assert_eq!(fx.group_holder("Cg1").await, None);
    assert_eq!(fx.replies().len(), 1, "invalid code is answered");
    for t in fx.reply_texts() {
        assert!(!t.contains("Acme"), "reply leaks the tenant: {t}");
    }

    // Used: claim Cg2, then post the same code in Cg3.
    fx.clear();
    let code = fx.code(a, LineCodeKind::Group, "d-owner-a").await;
    fx.mention("Cg2", "U1", &code).await;
    assert_eq!(fx.group_holder("Cg2").await, Some(a));
    fx.clear();
    fx.mention("Cg3", "U1", &code).await;
    assert_eq!(fx.group_holder("Cg3").await, None);
    assert_eq!(fx.replies().len(), 1);
    for t in fx.reply_texts() {
        assert!(!t.contains("Acme"), "reply leaks the tenant: {t}");
    }
    assert!(fx.msgs().is_empty());
}

#[tokio::test]
async fn five_bad_codes_lock_the_group_even_for_a_valid_code() {
    let fx = fixture().await;
    let a = fx.tenant("Acme Workspace", "d-owner-a").await;
    for _ in 0..5 {
        // Well-formed but unknown.
        fx.mention("Cg1", "U1", "2345-6789").await;
    }
    let code = fx.code(a, LineCodeKind::Group, "d-owner-a").await;
    fx.mention("Cg1", "U1", &code).await;
    assert_eq!(
        fx.group_holder("Cg1").await,
        None,
        "locked group got claimed"
    );
    assert!(
        fx.store
            .operator()
            .line_code_locked("group:Cg1", fx.now)
            .await
            .unwrap()
    );
    // The lock is per group: the same code still works elsewhere.
    fx.mention("Cg2", "U1", &code).await;
    assert_eq!(fx.group_holder("Cg2").await, Some(a));
    assert!(fx.msgs().is_empty());
}

#[tokio::test]
async fn group_held_by_another_tenant_is_refused_without_naming_it() {
    let fx = fixture().await;
    let a = fx.tenant("Alpha Holdings", "d-owner-a").await;
    let b = fx.tenant("Beta Studio", "d-owner-b").await;
    fx.claim_direct(a, "d-owner-a", "Cg1").await;

    let code_b = fx.code(b, LineCodeKind::Group, "d-owner-b").await;
    fx.mention("Cg1", "U1", &code_b).await;
    assert_eq!(fx.group_holder("Cg1").await, Some(a), "claim changed");
    assert_eq!(fx.replies().len(), 1);
    for t in fx.reply_texts() {
        assert!(!t.contains("Alpha"), "reply leaks the holder: {t}");
    }
    assert!(fx.leaves().is_empty(), "OA must stay in the held group");

    // B's code is still usable.
    fx.mention("Cg2", "U2", &code_b).await;
    assert_eq!(fx.group_holder("Cg2").await, Some(b));
    assert!(fx.msgs().is_empty());
}

#[tokio::test]
async fn tenant_limit_refuses_and_the_oa_leaves() {
    let fx = fixture_with(WINDOW, 1).await;
    let a = fx.tenant("Acme Workspace", "d-owner-a").await;
    let c1 = fx.code(a, LineCodeKind::Group, "d-owner-a").await;
    fx.mention("Cg1", "U1", &c1).await;
    assert_eq!(fx.group_holder("Cg1").await, Some(a));

    fx.clear();
    let c2 = fx.code(a, LineCodeKind::Group, "d-owner-a").await;
    fx.mention("Cg2", "U1", &c2).await;
    assert_eq!(fx.group_holder("Cg2").await, None);
    assert_eq!(fx.replies().len(), 1, "limit is answered");
    tokio::time::sleep(Duration::from_millis(100)).await;
    fx.departures.process_once().await;
    assert_eq!(fx.leaves(), vec!["Cg2".to_owned()], "OA leaves Cg2 only");
}

// ---------------------------------------------------------------------------
// Unclaimed groups, join, leave, release, deletion
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unclaimed_group_mentions_get_one_notice_and_no_run() {
    let fx = fixture().await;
    for _ in 0..3 {
        fx.mention("Cg1", "U1", "hello").await;
    }
    assert_eq!(fx.replies().len(), 1, "one notice per 24h");
    assert_eq!(fx.api.push_count(), 0);
    assert!(fx.msgs().is_empty());
    assert!(fx.leaves().is_empty(), "OA must not leave unclaimed groups");
}

#[tokio::test]
async fn joining_a_group_sends_one_notice() {
    let fx = fixture().await;
    let n = fx.next();
    fx.send(json::join(&format!("ev{n}"), "Cg1", "rt-join"))
        .await;
    let r = fx.replies();
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].0, "rt-join");
    assert_eq!(fx.api.push_count(), 0);
    assert!(fx.msgs().is_empty());
}

#[tokio::test]
async fn oa_removed_from_group_drops_the_claim() {
    let fx = fixture().await;
    let (a, _) = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    let n = fx.next();
    fx.send(json::leave(&format!("ev{n}"), "Cg1")).await;
    assert_eq!(fx.group_holder("Cg1").await, None);
    assert!(
        fx.store
            .tenant(a)
            .line_group_claims()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(fx.msgs().is_empty());
}

#[tokio::test]
async fn release_keeps_the_oa_in_the_group_and_it_can_be_reclaimed() {
    let fx = fixture().await;
    let (a, _) = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    assert!(fx.store.tenant(a).release_line_group("Cg1").await.unwrap());
    assert!(fx.departures.process_once().await.is_empty());
    assert!(fx.leaves().is_empty(), "release must not leave the group");

    fx.clear();
    fx.mention("Cg1", "U1", "hello").await;
    fx.mention("Cg1", "U1", "hello again").await;
    assert!(fx.msgs().is_empty(), "released group still triggers runs");
    assert_eq!(fx.replies().len(), 1, "one unclaimed notice per 24h");
    assert!(fx.leaves().is_empty(), "OA stays after the notice");

    let b = fx.tenant("Beta", "d-owner-b").await;
    let code = fx.code(b, LineCodeKind::Group, "d-owner-b").await;
    fx.mention("Cg1", "U1", &code).await;
    assert_eq!(fx.group_holder("Cg1").await, Some(b));
    assert!(fx.departures.process_once().await.is_empty());
    assert!(fx.leaves().is_empty());
}

#[tokio::test]
async fn deleting_a_tenant_leaves_all_its_groups() {
    let fx = fixture().await;
    let a = fx.tenant("Acme", "d-owner-a").await;
    fx.claim_direct(a, "d-owner-a", "Cg1").await;
    fx.claim_direct(a, "d-owner-a", "Cg2").await;
    fx.store.tenant(a).delete_tenant().await.expect("delete");
    let mut left = fx.departures.process_once().await;
    left.sort();
    assert_eq!(left, vec!["Cg1".to_owned(), "Cg2".to_owned()]);
    assert_eq!(fx.group_holder("Cg1").await, None);
    assert_eq!(fx.group_holder("Cg2").await, None);
}

// ---------------------------------------------------------------------------
// Tenant resolution and triggering
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mention_hands_the_exact_message_to_the_group_tenant() {
    let fx = fixture().await;
    let (a, _) = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.api
        .state
        .lock()
        .unwrap()
        .member_names
        .insert(("Cg1".into(), "U1".into()), "Alice".into());
    let mid = fx.mention("Cg1", "U1", "幫我整理今天的待辦").await;

    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    let (t, m) = &msgs[0];
    assert_eq!(*t, a);
    let expected = InboundMessage {
        conversation: group_conv("Cg1"),
        route: InboundRoute::Bound,
        message_id: mid.clone(),
        source: MessageRef {
            channel_kind: KIND.to_owned(),
            channel_key: "Cg1".to_owned(),
            message_id: mid,
        },
        author: Author {
            id: "line:U1".to_owned(),
            display_name: "Alice".to_owned(),
        },
        text: "幫我整理今天的待辦".to_owned(),
        attachments: vec![],
    };
    assert_eq!(m, &expected);
    // Nothing is sent before the run's own result.
    assert!(fx.replies().is_empty(), "{:?}", fx.api.calls());
    assert_eq!(fx.api.push_count(), 0);
}

#[tokio::test]
async fn plain_group_text_is_neither_handled_nor_kept() {
    let fx = fixture().await;
    fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.group_plain("Cg1", "U1", "just chatting").await;
    assert!(fx.msgs().is_empty());
    assert!(fx.buffer.is_empty(), "plain text was buffered");
    assert!(fx.replies().is_empty());
    assert_eq!(fx.api.push_count(), 0);
}

#[tokio::test]
async fn mention_in_claimed_group_without_binding_is_refused() {
    let fx = fixture().await;
    let a = fx.tenant("Acme", "d-owner-a").await;
    fx.claim_direct(a, "d-owner-a", "Cg1").await;
    fx.mention("Cg1", "U1", "hello").await;
    // The binding is checked by the tenant's chat handler (it refuses with a
    // notice); the dispatcher hands the message over as a `Bound` message.
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert_eq!(msgs[0].0, a);
    assert_eq!(msgs[0].1.route, InboundRoute::Bound);
    fx.clear();
    // The handler's refusal goes out free, with the trigger's reply token.
    fx.channel(a)
        .send_with(
            OutboundTarget::Conversation(msgs[0].1.conversation.clone()),
            out("No agent is bound to this group yet."),
            OutboundContext {
                purpose: OutboundPurpose::Notice,
                agent: None,
            },
        )
        .await
        .expect("send");
    assert_eq!(fx.replies().len(), 1, "{:?}", fx.api.calls());
    assert_eq!(fx.api.push_count(), 0);
}

#[tokio::test]
async fn two_tenants_with_the_same_agent_slug_are_isolated() {
    let fx = fixture().await;
    let (a, ka) = fx.bound_group("Alpha", "d-owner-a", "Cg1").await;
    let (b, kb) = fx.bound_group("Beta", "d-owner-b", "Cg2").await;
    assert_ne!(ka, kb);
    fx.mention("Cg1", "U1", "from one").await;
    fx.mention("Cg2", "U1", "from two").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].0, a);
    assert_eq!(msgs[0].1.conversation, group_conv("Cg1"));
    assert_eq!(msgs[0].1.text, "from one");
    assert_eq!(msgs[1].0, b);
    assert_eq!(msgs[1].1.conversation, group_conv("Cg2"));
    assert_eq!(msgs[1].1.text, "from two");
}

#[tokio::test]
async fn suspended_tenant_group_is_silent_and_resumes() {
    let fx = fixture().await;
    let (a, _) = fx.bound_group("Alpha", "d-owner-a", "Cg1").await;
    let (b, _) = fx.bound_group("Beta", "d-owner-b", "Cg2").await;
    assert!(fx.store.operator().suspend(a).await.unwrap());

    fx.mention("Cg1", "U1", "hello").await;
    assert!(fx.msgs().is_empty(), "suspended tenant ran");
    assert!(fx.replies().is_empty(), "suspended group is not silent");
    assert_eq!(fx.api.push_count(), 0);

    fx.mention("Cg2", "U1", "still works").await;
    assert_eq!(fx.msgs().len(), 1);
    assert_eq!(fx.msgs()[0].0, b);

    fx.clear();
    assert!(fx.store.operator().resume(a).await.unwrap());
    fx.mention("Cg1", "U1", "back").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].0, a);
    assert_eq!(fx.group_holder("Cg1").await, Some(a), "claim kept");
}

#[tokio::test]
async fn image_then_mention_by_same_sender_carries_the_attachment() {
    let fx = fixture().await;
    fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    let img = fx.group_image("Cg1", "U1").await;
    assert!(fx.msgs().is_empty(), "an image alone triggered a run");
    assert_eq!(fx.buffer.len(), 1);
    fx.mention("Cg1", "U1", "幫我看這張").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1);
    let atts = &msgs[0].1.attachments;
    assert_eq!(atts.len(), 1, "{atts:?}");
    assert_eq!(atts[0].url, format!("{CONTENT_SCHEME}{img}"));
    assert!(!atts[0].filename.is_empty());
    assert!(fx.buffer.is_empty(), "attachment not removed from buffer");
}

#[tokio::test]
async fn another_senders_mention_does_not_take_the_attachment() {
    let fx = fixture().await;
    fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    let img = fx.group_image("Cg1", "U1").await;
    fx.mention("Cg1", "U2", "看看").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1);
    assert!(
        msgs[0].1.attachments.is_empty(),
        "{:?}",
        msgs[0].1.attachments
    );
    assert_eq!(fx.buffer.len(), 1, "U1's image must stay buffered");

    // U1's own mention still gets it.
    fx.mention("Cg1", "U1", "這張").await;
    let msgs = fx.msgs();
    assert_eq!(msgs[1].1.attachments.len(), 1);
    assert_eq!(
        msgs[1].1.attachments[0].url,
        format!("{CONTENT_SCHEME}{img}")
    );
}

#[tokio::test]
async fn mention_new_resets_the_group_conversation() {
    let fx = fixture().await;
    let (a, _) = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.mention("Cg1", "U1", "/new").await;
    let recs = fx.records();
    assert_eq!(recs, vec![Rec::Reset(a, group_conv("Cg1"))]);
    assert_eq!(fx.replies().len(), 1, "/new is confirmed");
    assert_eq!(fx.api.push_count(), 0);
}

// ---------------------------------------------------------------------------
// 1:1
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bound_owner_dms_reach_the_default_agent() {
    let fx = fixture().await;
    let a = fx.tenant("Acme Workspace", "d-owner-a").await;
    let key = fx.agent(a, "assistant").await;
    fx.store
        .tenant(a)
        .set_default_agent(Some(key))
        .await
        .unwrap();
    // The owner's account has LINE bound (sign-in with LINE or the account
    // page; console-line-login): no code involved.
    fx.link_direct(a, "d-owner-a", "Uowner").await;

    let mid = fx.dm_text("Uowner", "hello").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1);
    let (t, m) = &msgs[0];
    assert_eq!(*t, a);
    // Author and conversation are the person (here the pre-accounts id).
    assert_eq!(m.conversation, dm_conv("d-owner-a"));
    assert_eq!(m.route, InboundRoute::OwnerDirect);
    assert_eq!(m.author.id, "d-owner-a");
    assert_eq!(m.message_id, mid);
    assert_eq!(m.text, "hello");
    assert!(m.attachments.is_empty());
}

#[tokio::test]
async fn owner_of_two_workspaces_is_routed_by_the_dm_workspace() {
    let fx = fixture().await;
    let (a, _) = fx.linked_owner("Alpha", "d-owner-a", "Uowner").await;
    let b = fx.tenant("Beta", "d-owner-a").await;
    let kb = fx.agent(b, "assistant").await;
    fx.store
        .tenant(b)
        .set_default_agent(Some(kb))
        .await
        .unwrap();

    // Two owned workspaces, none chosen: one notice, no run.
    fx.dm_text("Uowner", "hi").await;
    assert!(fx.msgs().is_empty());
    assert_eq!(fx.replies().len(), 1);
    assert_eq!(fx.api.push_count(), 0);

    fx.clear();
    fx.store
        .accounts()
        .set_dm_workspace(
            &agents_store::PersonId::from_stored("d-owner-a"),
            b,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    fx.dm_text("Uowner", "hi").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].0, b);
    assert_eq!(msgs[0].1.conversation, dm_conv("d-owner-a"));
    let _ = a;
}

#[tokio::test]
async fn unlinked_user_gets_one_notice_and_no_run() {
    let fx = fixture().await;
    let n = fx.next();
    fx.send(json::follow(&format!("ev{n}"), "Ustranger", "rt-follow"))
        .await;
    for t in ["hi", "hello?", "anyone"] {
        fx.dm_text("Ustranger", t).await;
    }
    assert_eq!(fx.replies().len(), 1, "{:?}", fx.replies());
    assert_eq!(fx.api.push_count(), 0);
    assert!(fx.msgs().is_empty());
}

#[tokio::test]
async fn unlinked_user_messages_alone_get_one_notice() {
    let fx = fixture().await;
    for t in ["hi", "hello?", "anyone"] {
        fx.dm_text("Ustranger", t).await;
    }
    assert_eq!(fx.replies().len(), 1, "{:?}", fx.replies());
    assert!(fx.msgs().is_empty());
}

#[tokio::test]
async fn demoted_owner_gets_no_run() {
    let fx = fixture().await;
    let (a, _) = fx.linked_owner("Alpha", "d-owner-a", "Uowner").await;
    fx.store
        .tenant(a)
        .add_member("d-owner-a2", TenantRole::Owner)
        .await
        .unwrap();
    // billing-accounts: the new owner takes over paying before the old
    // owner (the payer) can step down.
    fx.store
        .billing()
        .take_over_payment(a, &agents_store::PersonId::from_stored("d-owner-a2"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        fx.store
            .tenant(a)
            .set_member_role("d-owner-a", TenantRole::Admin)
            .await
            .unwrap()
    );
    fx.dm_text("Uowner", "hello").await;
    assert!(fx.msgs().is_empty(), "demoted owner ran");
    assert_eq!(fx.api.push_count(), 0);
}

#[tokio::test]
async fn attachment_only_dm_waits_for_the_next_text() {
    let fx = fixture().await;
    fx.linked_owner("Alpha", "d-owner-a", "Uowner").await;
    let img = fx.dm_image("Uowner").await;
    assert!(fx.msgs().is_empty(), "image alone triggered a run");
    fx.dm_text("Uowner", "這張是什麼").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].1.attachments.len(), 1);
    assert_eq!(
        msgs[0].1.attachments[0].url,
        format!("{CONTENT_SCHEME}{img}")
    );
}

#[tokio::test]
async fn dm_new_resets_the_direct_conversation() {
    let fx = fixture().await;
    let (a, _) = fx.linked_owner("Alpha", "d-owner-a", "Uowner").await;
    fx.dm_text("Uowner", " /NEW ").await;
    let recs = fx.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    match &recs[0] {
        Rec::ResetDirect(t, author, conv) => {
            assert_eq!(*t, a);
            assert_eq!(author.id, "d-owner-a");
            assert_eq!(conv, &dm_conv("d-owner-a"));
        }
        other => panic!("expected a direct reset, got {other:?}"),
    }
    assert_eq!(fx.replies().len(), 1, "/new is confirmed");
}

// ---------------------------------------------------------------------------
// Outbound
// ---------------------------------------------------------------------------

fn month_range(fx: &Fx) -> (DateTime<Utc>, DateTime<Utc>) {
    (
        fx.now - chrono::Duration::days(1),
        Utc::now() + chrono::Duration::days(1),
    )
}

#[tokio::test]
async fn result_within_window_is_a_quoted_reply() {
    let fx = fixture().await;
    let (a, key) = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    let mid = fx.mention("Cg1", "U1", "hi").await;
    let conv = fx.msgs()[0].1.conversation.clone();
    fx.clear();

    let ch = fx.channel(a);
    let got = ch
        .send_with(
            OutboundTarget::Conversation(conv.clone()),
            out("result"),
            reply_ctx(Some(key)),
        )
        .await
        .expect("send");
    assert_eq!(got, conv);
    let calls = fx.api.calls();
    assert_eq!(
        calls,
        vec![Call::Reply {
            reply_token: format!("rt-{mid}"),
            messages: vec![LineMessage::Text {
                text: "result".into(),
                quote_token: Some(format!("q-{mid}")),
            }],
        }]
    );
    let (from, to) = month_range(&fx);
    let sum = fx
        .store
        .tenant(a)
        .line_push_summary(from, to)
        .await
        .unwrap();
    assert!(sum.is_empty(), "reply recorded as push: {sum:?}");
}

/// line-reply-first: a result finished past the reply window still tries
/// the trigger's reply token first; LINE (here: the fake) accepts it, so
/// nothing is pushed or metered.
#[tokio::test]
async fn result_after_window_still_tries_the_reply_first() {
    let fx = fixture_with(SHORT_WINDOW, 20).await;
    let (a, key) = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.mention("Cg1", "U1", "slow one").await;
    let conv = fx.msgs()[0].1.conversation.clone();
    fx.clear();
    tokio::time::sleep(SHORT_WINDOW * 3).await;

    fx.channel(a)
        .send_with(
            OutboundTarget::Conversation(conv),
            out("late result"),
            reply_ctx(Some(key)),
        )
        .await
        .expect("send");
    assert_eq!(fx.replies().len(), 1, "the late token was not tried");
    assert_eq!(
        fx.api.sent_texts(),
        vec![(SentVia::Reply, "late result".into())]
    );
    assert_eq!(fx.api.push_count(), 0);
    let (from, to) = month_range(&fx);
    let sum = fx
        .store
        .tenant(a)
        .line_push_summary(from, to)
        .await
        .unwrap();
    assert!(sum.is_empty(), "{sum:?}");
}

#[tokio::test]
async fn refused_reply_is_pushed_exactly_once() {
    let fx = fixture().await;
    let (a, key) = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    let mid = fx.mention("Cg1", "U1", "hi").await;
    let conv = fx.msgs()[0].1.conversation.clone();
    fx.api
        .state
        .lock()
        .unwrap()
        .refused_reply_tokens
        .insert(format!("rt-{mid}"));
    fx.clear();

    fx.channel(a)
        .send_with(
            OutboundTarget::Conversation(conv),
            out("answer"),
            reply_ctx(Some(key)),
        )
        .await
        .expect("send");
    assert_eq!(
        fx.api.sent_texts(),
        vec![(SentVia::Push("Cg1".into()), "answer".into())]
    );
    let (from, to) = month_range(&fx);
    let sum = fx
        .store
        .tenant(a)
        .line_push_summary(from, to)
        .await
        .unwrap();
    assert_eq!(sum.iter().map(|s| s.pushes).sum::<u64>(), 1);
}

fn non_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

#[tokio::test]
async fn long_text_is_split_losslessly_into_small_requests() {
    let fx = fixture().await;
    let (a, key) = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.mention("Cg1", "U1", "write a lot").await;
    let conv = fx.msgs()[0].1.conversation.clone();
    fx.clear();

    // About 6.5 times the single-message limit, in numbered paragraphs.
    let mut text = String::new();
    let mut i = 0;
    while text.chars().count() < LINE_TEXT_LIMIT * 13 / 2 {
        text.push_str(&format!("Paragraph {i}: "));
        text.push_str(&"lorem ipsum dolor ".repeat(40));
        text.push_str("\n\n");
        i += 1;
    }
    fx.channel(a)
        .send_with(
            OutboundTarget::Conversation(conv),
            out(&text),
            reply_ctx(Some(key)),
        )
        .await
        .expect("send");

    // Member-count lookups (push usage) are not deliveries.
    let calls: Vec<Call> = fx
        .api
        .calls()
        .into_iter()
        .filter(|c| !matches!(c, Call::GroupMemberCount(_)))
        .collect();
    let mut objects = 0;
    let mut pushes = 0;
    for (n, c) in calls.iter().enumerate() {
        match c {
            Call::Reply { messages, .. } => {
                assert_eq!(n, 0, "only the first request is a reply");
                assert!(messages.len() <= 5);
                objects += messages.len();
            }
            Call::Push { to, messages } => {
                assert_eq!(to, "Cg1");
                assert!(messages.len() <= 5);
                objects += messages.len();
                pushes += 1;
            }
            other => panic!("unexpected call {other:?}"),
        }
    }
    assert!(matches!(calls[0], Call::Reply { .. }), "{calls:?}");
    assert!(objects >= 7, "{objects} objects");
    let sent: Vec<String> = fx.api.sent_texts().into_iter().map(|(_, t)| t).collect();
    for t in &sent {
        assert!(t.chars().count() <= LINE_TEXT_LIMIT);
    }
    assert_eq!(
        non_ws(&sent.concat()),
        non_ws(&text),
        "content lost or duplicated"
    );
    let (from, to) = month_range(&fx);
    let sum = fx
        .store
        .tenant(a)
        .line_push_summary(from, to)
        .await
        .unwrap();
    assert_eq!(sum.iter().map(|s| s.pushes).sum::<u64>(), pushes as u64);
}

#[tokio::test]
async fn markdown_table_is_sent_as_plain_text() {
    let fx = fixture().await;
    let (a, key) = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.mention("Cg1", "U1", "table").await;
    let conv = fx.msgs()[0].1.conversation.clone();
    fx.clear();
    let md = "Summary\n\n| Name | Qty |\n|------|-----|\n| Apple | 3 |\n| Pear | 5 |\n";
    fx.channel(a)
        .send_with(
            OutboundTarget::Conversation(conv),
            out(md),
            reply_ctx(Some(key)),
        )
        .await
        .expect("send");
    let all: String = fx
        .api
        .sent_texts()
        .into_iter()
        .map(|(_, t)| t)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!all.contains('|'), "{all}");
    assert!(!all.contains("---"), "{all}");
    assert!(all.contains("Apple") && all.contains("Pear"), "{all}");
}

#[tokio::test]
async fn sending_to_another_tenants_chats_fails_without_line_calls() {
    let fx = fixture().await;
    fx.bound_group("Alpha", "d-owner-a", "Cg1").await;
    fx.link_direct(
        fx.store
            .operator()
            .line_group_owner("Cg1")
            .await
            .unwrap()
            .unwrap()
            .0,
        "d-owner-a",
        "Uowner",
    )
    .await;
    let b = fx.tenant("Beta", "d-owner-b").await;
    fx.mention("Cg1", "U1", "hi").await;
    fx.clear();

    let ch = fx.channel(b);
    let targets = vec![
        OutboundTarget::Conversation(group_conv("Cg1")),
        OutboundTarget::NewConversation {
            channel_kind: KIND.into(),
            channel_key: "Cg1".into(),
            title: "Daily".into(),
        },
        OutboundTarget::Conversation(dm_conv("d-owner-a")),
        OutboundTarget::Conversation(group_conv("Cunclaimed")),
    ];
    for t in targets {
        let r = ch.send(t.clone(), out("leak")).await;
        assert!(r.is_err(), "{t:?} delivered: {r:?}");
    }
    // Best effort either way, but never a LINE call for another tenant.
    let _ = ch.indicate_working(&dm_conv("d-owner-a")).await;
    assert!(
        fx.api.calls().is_empty(),
        "LINE called for foreign targets: {:?}",
        fx.api.calls()
    );
}

#[tokio::test]
async fn scheduled_result_is_pushed_with_title_and_sched_key() {
    let fx = fixture().await;
    let (a, key) = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    let got = fx
        .channel(a)
        .send_with(
            OutboundTarget::NewConversation {
                channel_kind: KIND.into(),
                channel_key: "Cg1".into(),
                title: "Daily report".into(),
            },
            out("All good today."),
            OutboundContext {
                purpose: OutboundPurpose::Schedule,
                agent: Some(key),
            },
        )
        .await
        .expect("send");
    assert_eq!(got.channel_kind, KIND);
    assert_eq!(got.channel_key, "Cg1");
    assert!(
        got.conversation_key.starts_with("sched:"),
        "{}",
        got.conversation_key
    );
    assert_ne!(got.conversation_key, "Cg1");
    assert!(fx.replies().is_empty());
    let sent = fx.api.sent_texts();
    assert!(!sent.is_empty());
    let all: String = sent.iter().map(|(_, t)| t.as_str()).collect();
    assert!(all.contains("Daily report"), "{all}");
    assert!(all.contains("All good today."), "{all}");
    for (via, _) in &sent {
        assert_eq!(via, &SentVia::Push("Cg1".into()));
    }
    let (from, to) = month_range(&fx);
    let sum = fx
        .store
        .tenant(a)
        .line_push_summary(from, to)
        .await
        .unwrap();
    assert_eq!(sum.len(), 1);
    assert_eq!(sum[0].agent_key, Some(key));
    assert_eq!(sum[0].pushes, fx.api.push_count() as u64);
}

#[tokio::test]
async fn direct_message_target_is_unsupported() {
    let fx = fixture().await;
    let (a, _) = fx.linked_owner("Alpha", "d-owner-a", "Uowner").await;
    let r = fx
        .channel(a)
        .send(
            OutboundTarget::DirectMessage {
                channel_kind: KIND.into(),
                user_id: "d-owner-a".into(),
            },
            out("hi"),
        )
        .await;
    assert!(r.is_err());
    assert!(fx.api.calls().is_empty());
}

#[tokio::test]
async fn dm_result_is_replied_to_the_linked_line_user() {
    let fx = fixture().await;
    let (a, key) = fx.linked_owner("Alpha", "d-owner-a", "Uowner").await;
    let mid = fx.dm_text("Uowner", "hello").await;
    fx.clear();
    fx.channel(a)
        .send_with(
            OutboundTarget::Conversation(dm_conv("d-owner-a")),
            out("hi there"),
            reply_ctx(Some(key)),
        )
        .await
        .expect("send");
    let r = fx.replies();
    assert_eq!(r.len(), 1, "{:?}", fx.api.calls());
    assert_eq!(r[0].0, format!("rt-{mid}"));
    assert_eq!(text_of(&r[0].1[0]), "hi there");
    assert_eq!(fx.api.push_count(), 0);
}

#[tokio::test]
async fn loading_animation_only_in_dm_and_throttled() {
    let fx = fixture().await;
    let (a, _) = fx.linked_owner("Alpha", "d-owner-a", "Uowner").await;
    fx.claim_direct(a, "d-owner-a", "Cg1").await;
    let ch = fx.channel(a);

    ch.indicate_working(&group_conv("Cg1"))
        .await
        .expect("group");
    assert!(
        fx.api.calls().is_empty(),
        "group loading: {:?}",
        fx.api.calls()
    );

    for _ in 0..3 {
        ch.indicate_working(&dm_conv("d-owner-a"))
            .await
            .expect("dm");
    }
    let loads: Vec<Call> = fx
        .api
        .calls()
        .into_iter()
        .filter(|c| matches!(c, Call::StartLoading(_)))
        .collect();
    assert_eq!(
        loads,
        vec![Call::StartLoading(LoadingTarget {
            user_id: "Uowner".into(),
            seconds: 60,
        })]
    );
    assert!(fx.replies().is_empty());
    assert_eq!(fx.api.push_count(), 0);
}
