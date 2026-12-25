//! Blind acceptance tests for inbound-ingress-split tasks 6.2-6.4: the
//! worker dispatches saved Discord events ([`DiscordDispatch`]) with the
//! same routing, command, button and tenant rules as the gateway did, and
//! sends through REST clients that need no gateway connection
//! ([`DiscordApis`], design D9). Public API and public test fakes only.

mod common;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_discord::commands::NOT_ADMIN;
use agents_channel_discord::inbound::{
    DiscordInteractionV1, DiscordMessageV1, InteractionDataV1, PlacementV1,
};
use agents_channel_discord::proposals::{NO_PERMISSION, PROPOSAL_NOT_FOUND, custom_id};
use agents_channel_discord::router::NOT_BOUND_REPLY;
use agents_channel_discord::{
    AccessLists, AccessPolicy, BackendError, Backends, BotRecord, BotRegistry, ButtonAction,
    ConnectionApis, Decided, DiscordApi, DiscordApis, DiscordDispatch, DmResolution,
    InteractionReplies, ProposalCard, ProposalDecisions, ProposalView, StaticAgentDirectory,
    StaticResolver, TenantServices, TenantServicesFactory,
};
use agents_core::channel::{InboundHandler, InboundMessage, InboundRoute};
use agents_core::inbound::{DispatchOutcome, InboundDispatch, InboundEvent};
use agents_core::order::{ConversationOrder, Turn};
use agents_core::testing::agent_spec;
use agents_core::{AgentKey, TenantId, TenantStatus};
use agents_store::{
    BotStatus, NewInboundEvent, ProposalId, ProposalKind, ProposalOrigin, ProposalPayload,
    ProposalStatus, SHARED_CONNECTION, ScheduleDraft, ScheduleProposal, SecretString,
    own_connection,
};
use async_trait::async_trait;
use chrono::Utc;
use common::{FakeApi, MemBindings, Recorder, id};

const GUILD: &str = "1000";
const ADMIN: &str = "11";
const OWNER: &str = "42";
const MEMBER: &str = "500";
const BOT_USER: &str = "9000";
const BOUND: &str = "c1";
const UNBOUND: &str = "c2";
const G1: &str = "g1";
const G2: &str = "g2";
const PROPOSAL_A: &str = "8a4f3c1e-0000-4000-8000-00000000000a";
const PROPOSAL_B: &str = "8a4f3c1e-0000-4000-8000-00000000000b";

fn ta() -> TenantId {
    TenantId::from_u128(0xA)
}
fn tb() -> TenantId {
    TenantId::from_u128(0xB)
}

// ------------------------------------------------------------------ ids

/// A snowflake created now (unique per call), so that age checks based on
/// the id's time see a fresh event.
fn fresh_snowflake() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) & 0x3f_ffff;
    let ms = (Utc::now().timestamp_millis() - 1_420_070_400_000) as u64;
    ((ms << 22) | seq).to_string()
}

/// A snowflake from `minutes` ago.
fn old_snowflake(minutes: i64) -> String {
    let ms = (Utc::now().timestamp_millis() - minutes * 60_000 - 1_420_070_400_000) as u64;
    (ms << 22).to_string()
}

fn event(n: NewInboundEvent) -> InboundEvent {
    InboundEvent {
        id: n.id,
        kind: n.kind,
        connection: n.connection,
        chat_key: n.chat_key,
        event_ts_ms: n.event_ts_ms,
        received_at: Utc::now(),
        payload_v: n.payload_v,
        payload: n.payload,
    }
}

// ------------------------------------------------------------- fakes

/// Inbound handler that records each message on entry. Like the platform's
/// chat handler it reserves a turn per conversation when a message is handed
/// over (`reserve`, called synchronously in dispatch order) and handles it
/// only once the previous message of that conversation was handled: the
/// spawned handling tasks themselves may run in any order on a
/// multi-threaded runtime (store-write-locks D4).
#[derive(Default)]
struct Inbox(Mutex<Vec<InboundMessage>>, ConversationOrder);

#[async_trait]
impl InboundHandler for Inbox {
    async fn handle(&self, msg: InboundMessage) {
        self.0.lock().unwrap().push(msg);
    }

    fn reserve(&self, msg: &InboundMessage) -> Turn {
        self.1.reserve(msg.conversation.conversation_key.clone())
    }
}

impl Inbox {
    fn all(&self) -> Vec<InboundMessage> {
        self.0.lock().unwrap().clone()
    }

    /// Waits (up to 2 s) until at least `n` messages arrived; the handler is
    /// spawned by the dispatch.
    async fn wait_for(&self, n: usize) -> Vec<InboundMessage> {
        for _ in 0..200 {
            if self.0.lock().unwrap().len() >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.all()
    }

    /// Lets spawned tasks run, then returns what arrived.
    async fn settled(&self) -> Vec<InboundMessage> {
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.all()
    }
}

/// A pending proposal, and its approved state after a decision.
struct Decisions {
    calls: Mutex<Vec<String>>,
    status: Mutex<ProposalStatus>,
    proposal_id: String,
}

impl Decisions {
    fn new(proposal_id: &str) -> Self {
        Self {
            calls: Mutex::new(vec![]),
            status: Mutex::new(ProposalStatus::Pending),
            proposal_id: proposal_id.into(),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn view(&self, status: ProposalStatus, by: Option<&str>) -> ProposalView {
        let created = Utc::now();
        ProposalView {
            proposal: ScheduleProposal {
                id: ProposalId(self.proposal_id.parse().unwrap()),
                tenant_id: ta(),
                agent_key: AgentKey::random(),
                kind: ProposalKind::Create,
                target: None,
                payload: ProposalPayload {
                    draft: Some(ScheduleDraft {
                        cron: "0 9 * * *".into(),
                        timezone: "Asia/Taipei".into(),
                        prompt: "Summarize news".into(),
                        channel_kind: "discord".into(),
                        channel_key: BOUND.into(),
                    }),
                    before: None,
                },
                requested_by: MEMBER.into(),
                requested_via_run: "run-1".into(),
                origin: ProposalOrigin {
                    guild_id: Some(GUILD.into()),
                    channel_id: Some(BOUND.into()),
                    thread_id: Some("thread-p".into()),
                    channel_kind: None,
                },
                card_message_id: Some("card-1".into()),
                status,
                decided_by: by.map(str::to_owned),
                decided_at: by.map(|_| created),
                failure: None,
                result_schedule: None,
                created_at: created,
                expires_at: created + chrono::Duration::hours(24),
            },
            agent: "`alpha`".into(),
            next_run: None,
            failure: None,
        }
    }
}

#[async_trait]
impl ProposalDecisions for Decisions {
    async fn view(&self, pid: &str) -> Result<Option<ProposalView>, BackendError> {
        self.calls.lock().unwrap().push(format!("view {pid}"));
        if pid != self.proposal_id {
            return Ok(None);
        }
        let status = *self.status.lock().unwrap();
        Ok(Some(self.view(status, None)))
    }
    async fn decide(
        &self,
        pid: &str,
        by: &str,
        action: ButtonAction,
    ) -> Result<Decided, BackendError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("decide {pid} {by} {}", action.as_str()));
        if pid != self.proposal_id {
            return Ok(Decided::NotFound);
        }
        *self.status.lock().unwrap() = ProposalStatus::Approved;
        Ok(Decided::Now(self.view(ProposalStatus::Approved, Some(by))))
    }
}

/// One tenant's fakes.
struct Tenant {
    inbox: Arc<Inbox>,
    bindings: Arc<MemBindings>,
    schedules: Arc<Recorder>,
    decisions: Arc<Decisions>,
    policy: Arc<AccessPolicy>,
}

impl Tenant {
    /// Admin user `ADMIN` (and `admin-<label>`), owner `OWNER` (and
    /// `owner-<label>`), default agent `alpha`.
    fn new(label: &str, allowed: &[&str], bound: &[(&str, &str)], proposal: &str) -> Self {
        let policy = AccessPolicy::new(&AccessLists {
            allowed_guilds: allowed.iter().map(|s| s.to_string()).collect(),
            admin_user_ids: vec![
                ADMIN.into(),
                OWNER.into(),
                format!("admin-{label}"),
                format!("owner-{label}"),
            ],
            admin_role_ids: vec![],
        })
        .with_owners([OWNER.to_string(), format!("owner-{label}")]);
        Self {
            inbox: Arc::new(Inbox::default()),
            bindings: MemBindings::with(bound),
            schedules: Arc::new(Recorder::default()),
            decisions: Arc::new(Decisions::new(proposal)),
            policy: Arc::new(policy),
        }
    }

    fn services(&self) -> TenantServices {
        let specs = [agent_spec("alpha"), agent_spec("beta")];
        let dir = StaticAgentDirectory::from_specs(specs.iter()).with_default_agent(id("alpha"));
        TenantServices {
            access: self.policy.clone(),
            backends: Backends {
                bindings: self.bindings.clone(),
                agents: Arc::new(dir),
                schedules: self.schedules.clone(),
            },
            handler: self.inbox.clone(),
            proposals: self.decisions.clone(),
        }
    }
}

#[derive(Default)]
struct Factory(Mutex<HashMap<TenantId, Arc<Tenant>>>);

impl Factory {
    fn add(&self, t: TenantId, tenant: Tenant) -> Arc<Tenant> {
        let tenant = Arc::new(tenant);
        self.0.lock().unwrap().insert(t, tenant.clone());
        tenant
    }
}

impl TenantServicesFactory for Factory {
    fn services(&self, tenant: TenantId) -> TenantServices {
        self.0
            .lock()
            .unwrap()
            .get(&tenant)
            .unwrap_or_else(|| panic!("factory asked for unknown tenant {tenant}"))
            .services()
    }
}

/// Bot clients: each tenant's own bot, and the shared bot.
#[derive(Default)]
struct Apis {
    own: Mutex<HashMap<TenantId, Arc<FakeApi>>>,
    shared: Option<Arc<FakeApi>>,
}

#[async_trait]
impl ConnectionApis for Apis {
    async fn own_api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        self.own
            .lock()
            .unwrap()
            .get(&tenant)
            .cloned()
            .map(|a| a as Arc<dyn DiscordApi>)
    }
    fn shared_bot_api(&self) -> Option<Arc<dyn DiscordApi>> {
        self.shared.clone().map(|a| a as Arc<dyn DiscordApi>)
    }
}

/// Interaction webhook answers as `edit <content>`, `card <buttons>` and
/// `follow <content>`.
#[derive(Default)]
struct Replies {
    calls: Mutex<Vec<String>>,
    cards: Mutex<Vec<ProposalCard>>,
}

impl Replies {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl InteractionReplies for Replies {
    async fn edit_original(&self, _ix: &DiscordInteractionV1, content: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("edit {content}"));
        Ok(())
    }
    async fn edit_original_card(
        &self,
        _ix: &DiscordInteractionV1,
        card: &ProposalCard,
    ) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("card {}", card.buttons.len()));
        self.cards.lock().unwrap().push(card.clone());
        Ok(())
    }
    async fn follow_up(&self, _ix: &DiscordInteractionV1, content: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("follow {content}"));
        Ok(())
    }
}

// ------------------------------------------------------------- worlds

/// An own-mode tenant A in `GUILD` with `BOUND` bound to `alpha`.
struct OwnWorld {
    dispatch: DiscordDispatch,
    api: Arc<FakeApi>,
    replies: Arc<Replies>,
    a: Arc<Tenant>,
}

fn own_world_with_age(max_age: Duration) -> OwnWorld {
    let factory = Arc::new(Factory::default());
    let a = factory.add(
        ta(),
        Tenant::new("a", &[GUILD], &[(BOUND, "alpha")], PROPOSAL_A),
    );
    let api = Arc::new(FakeApi::default());
    let apis = Apis::default();
    apis.own.lock().unwrap().insert(ta(), api.clone());
    let replies = Arc::new(Replies::default());
    let dispatch = DiscordDispatch::new(factory, Arc::new(apis), replies.clone(), max_age);
    OwnWorld {
        dispatch,
        api,
        replies,
        a,
    }
}

fn own_world() -> OwnWorld {
    own_world_with_age(Duration::from_secs(840))
}

/// The shared bot: tenant A claims G1, tenant B claims G2. B also has a
/// stale binding of A's channel.
struct SharedWorld {
    dispatch: DiscordDispatch,
    api: Arc<FakeApi>,
    replies: Arc<Replies>,
    a: Arc<Tenant>,
    b: Arc<Tenant>,
}

fn shared_world() -> SharedWorld {
    let resolver = Arc::new(
        StaticResolver::new()
            .with_guild(G1, ta())
            .with_guild(G2, tb())
            .with_dm("owner-a", DmResolution::Tenant(ta()))
            .with_proposal(PROPOSAL_A, ta())
            .with_proposal(PROPOSAL_B, tb()),
    );
    let factory = Arc::new(Factory::default());
    let a = factory.add(ta(), Tenant::new("a", &[], &[("ca", "alpha")], PROPOSAL_A));
    let b = factory.add(
        tb(),
        Tenant::new("b", &[G1], &[("cb", "alpha"), ("ca", "beta")], PROPOSAL_B),
    );
    let api = Arc::new(FakeApi::default());
    let apis = Apis {
        own: Mutex::new(HashMap::new()),
        shared: Some(api.clone()),
    };
    let replies = Arc::new(Replies::default());
    let dispatch = DiscordDispatch::new(
        factory,
        Arc::new(apis),
        replies.clone(),
        Duration::from_secs(840),
    )
    .with_shared(resolver, "https://agents.example.test");
    SharedWorld {
        dispatch,
        api,
        replies,
        a,
        b,
    }
}

// ---------------------------------------------------------- payloads

fn message(
    guild: Option<&str>,
    channel: &str,
    author: &str,
    mention: bool,
    text: &str,
    placement: PlacementV1,
) -> DiscordMessageV1 {
    DiscordMessageV1 {
        guild_id: guild.map(str::to_owned),
        channel_id: channel.into(),
        message_id: fresh_snowflake(),
        author_id: author.into(),
        author_display_name: format!("user-{author}"),
        author_is_bot: false,
        bot_user_id: BOT_USER.into(),
        mentions_bot: mention,
        text: text.into(),
        attachments: vec![],
        placement,
    }
}

fn command(
    guild: Option<&str>,
    channel: &str,
    user: &str,
    name: &str,
    options: &[(&str, &str)],
) -> DiscordInteractionV1 {
    DiscordInteractionV1 {
        interaction_id: fresh_snowflake(),
        token: "interaction-token".into(),
        application_id: "app-1".into(),
        guild_id: guild.map(str::to_owned),
        channel_id: channel.into(),
        thread_parent_id: None,
        user_id: user.into(),
        user_display_name: format!("user-{user}"),
        role_ids: vec![],
        data: InteractionDataV1::Command {
            name: name.into(),
            options: options
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
        },
    }
}

fn button(guild: Option<&str>, user: &str, proposal: &str) -> DiscordInteractionV1 {
    DiscordInteractionV1 {
        interaction_id: fresh_snowflake(),
        token: "interaction-token".into(),
        application_id: "app-1".into(),
        guild_id: guild.map(str::to_owned),
        channel_id: "thread-p".into(),
        thread_parent_id: Some(BOUND.into()),
        user_id: user.into(),
        user_display_name: format!("user-{user}"),
        role_ids: vec![],
        data: InteractionDataV1::Component {
            message_id: "card-1".into(),
            custom_id: custom_id(proposal, ButtonAction::Approve),
        },
    }
}

fn own(m: &DiscordMessageV1) -> InboundEvent {
    event(m.to_inbound(&own_connection(ta())))
}

fn own_ix(ix: &DiscordInteractionV1) -> InboundEvent {
    event(ix.to_inbound(&own_connection(ta())))
}

// ---------------------------------------------------- messages (own)

#[tokio::test]
async fn bound_channel_mention_creates_thread_and_hands_message_to_agent() {
    let w = own_world();
    let m = message(
        Some(GUILD),
        BOUND,
        MEMBER,
        true,
        "what is new?",
        PlacementV1::Main,
    );
    let out = w.dispatch.dispatch(own(&m)).await;
    assert_eq!(out, DispatchOutcome::Done);

    let calls = w.api.calls();
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with(&format!("thread_from {BOUND} {}", m.message_id))),
        "a thread is created from the message: {calls:?}"
    );
    let got = w.a.inbox.wait_for(1).await;
    assert_eq!(got.len(), 1, "handler called once");
    let msg = &got[0];
    assert_eq!(msg.text, "what is new?");
    assert_eq!(msg.message_id, m.message_id);
    assert_eq!(msg.route, InboundRoute::Bound);
    assert_eq!(msg.conversation.channel_kind, "discord");
    assert_eq!(msg.conversation.channel_key, BOUND);
    assert_eq!(msg.conversation.conversation_key, "thread-1");
    assert_eq!(msg.author.id, MEMBER);
    // Not handed twice.
    assert_eq!(w.a.inbox.settled().await.len(), 1);
}

#[tokio::test]
async fn unbound_channel_without_mention_is_done_silently() {
    let w = own_world();
    let m = message(
        Some(GUILD),
        UNBOUND,
        MEMBER,
        false,
        "chatting",
        PlacementV1::Main,
    );
    assert_eq!(w.dispatch.dispatch(own(&m)).await, DispatchOutcome::Done);
    assert!(w.a.inbox.settled().await.is_empty());
    assert!(
        w.api.calls().is_empty(),
        "no reply, reaction or thread: {:?}",
        w.api.calls()
    );
}

#[tokio::test]
async fn bound_channel_without_mention_is_not_handled() {
    let w = own_world();
    let m = message(
        Some(GUILD),
        BOUND,
        MEMBER,
        false,
        "chatting",
        PlacementV1::Main,
    );
    assert_eq!(w.dispatch.dispatch(own(&m)).await, DispatchOutcome::Done);
    assert!(w.a.inbox.settled().await.is_empty());
    assert!(w.api.calls().is_empty(), "{:?}", w.api.calls());
}

#[tokio::test]
async fn unbound_channel_mention_gets_not_bound_reply() {
    let w = own_world();
    let m = message(
        Some(GUILD),
        UNBOUND,
        MEMBER,
        true,
        "hello?",
        PlacementV1::Main,
    );
    assert_eq!(w.dispatch.dispatch(own(&m)).await, DispatchOutcome::Done);
    let calls = w.api.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(
        calls[0],
        format!("reply {UNBOUND} {} {NOT_BOUND_REPLY}", m.message_id)
    );
    assert!(w.a.inbox.settled().await.is_empty());
}

#[tokio::test]
async fn bot_created_thread_message_without_mention_is_handled() {
    let w = own_world();
    let m = message(
        Some(GUILD),
        "t-77",
        MEMBER,
        false,
        "and then?",
        PlacementV1::Thread {
            parent_id: BOUND.into(),
            created_by_bot: true,
        },
    );
    assert_eq!(w.dispatch.dispatch(own(&m)).await, DispatchOutcome::Done);
    let got = w.a.inbox.wait_for(1).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].conversation.channel_key, BOUND);
    assert_eq!(got[0].conversation.conversation_key, "t-77");
    assert_eq!(got[0].text, "and then?");
    assert!(
        !w.api.calls().iter().any(|c| c.starts_with("thread")),
        "no new thread: {:?}",
        w.api.calls()
    );
}

#[tokio::test]
async fn thread_not_created_by_bot_without_mention_is_ignored() {
    let w = own_world();
    let m = message(
        Some(GUILD),
        "t-human",
        MEMBER,
        false,
        "side chat",
        PlacementV1::Thread {
            parent_id: BOUND.into(),
            created_by_bot: false,
        },
    );
    assert_eq!(w.dispatch.dispatch(own(&m)).await, DispatchOutcome::Done);
    assert!(w.a.inbox.settled().await.is_empty());
    assert!(w.api.calls().is_empty(), "{:?}", w.api.calls());
}

#[tokio::test]
async fn unknown_placement_is_looked_up_by_the_worker() {
    let w = own_world();
    w.api.thread("t-55", BOUND, true);
    let m = message(
        Some(GUILD),
        "t-55",
        MEMBER,
        false,
        "follow-up",
        PlacementV1::Unknown,
    );
    assert_eq!(w.dispatch.dispatch(own(&m)).await, DispatchOutcome::Done);
    let got = w.a.inbox.wait_for(1).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].conversation.conversation_key, "t-55");
}

#[tokio::test]
async fn message_from_a_guild_not_allowed_is_ignored() {
    let w = own_world();
    let m = message(Some("9999"), BOUND, MEMBER, true, "hi", PlacementV1::Main);
    assert_eq!(w.dispatch.dispatch(own(&m)).await, DispatchOutcome::Done);
    assert!(w.a.inbox.settled().await.is_empty());
    assert!(w.api.calls().is_empty(), "{:?}", w.api.calls());
}

#[tokio::test]
async fn owner_dm_goes_to_default_agent() {
    let w = own_world();
    let m = message(None, "dm-42", OWNER, false, "hi there", PlacementV1::Main);
    let ev = own(&m);
    assert!(ev.chat_key.starts_with("discord:dm:"), "{}", ev.chat_key);
    assert_eq!(w.dispatch.dispatch(ev).await, DispatchOutcome::Done);
    let got = w.a.inbox.wait_for(1).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].route, InboundRoute::OwnerDirect);
    assert_eq!(got[0].text, "hi there");
    assert_eq!(got[0].author.id, OWNER);
}

#[tokio::test]
async fn non_owner_dm_is_ignored_without_reply() {
    let w = own_world();
    let m = message(None, "dm-500", MEMBER, false, "hi", PlacementV1::Main);
    assert_eq!(w.dispatch.dispatch(own(&m)).await, DispatchOutcome::Done);
    assert!(w.a.inbox.settled().await.is_empty());
    assert!(
        w.api.calls().is_empty(),
        "no reply or reaction: {:?}",
        w.api.calls()
    );
}

#[tokio::test]
async fn own_connection_without_a_client_handles_nothing() {
    // The tenant's bot may not send (e.g. token invalid): nothing reaches
    // the agent and the event still ends.
    let factory = Arc::new(Factory::default());
    let a = factory.add(
        ta(),
        Tenant::new("a", &[GUILD], &[(BOUND, "alpha")], PROPOSAL_A),
    );
    let dispatch = DiscordDispatch::new(
        factory,
        Arc::new(Apis::default()),
        Arc::new(Replies::default()),
        Duration::from_secs(840),
    );
    let m = message(Some(GUILD), BOUND, MEMBER, true, "x", PlacementV1::Main);
    let out = dispatch.dispatch(own(&m)).await;
    assert!(
        matches!(out, DispatchOutcome::Done | DispatchOutcome::Skipped(_)),
        "{out:?}"
    );
    assert!(a.inbox.settled().await.is_empty());
}

// ---------------------------------------------------- shared connection

#[tokio::test]
async fn shared_connection_resolves_tenant_by_claimed_guild() {
    let w = shared_world();
    let m = message(Some(G1), "ca", MEMBER, true, "for A", PlacementV1::Main);
    let ev = event(m.to_inbound(SHARED_CONNECTION));
    assert_eq!(w.dispatch.dispatch(ev).await, DispatchOutcome::Done);
    let got = w.a.inbox.wait_for(1).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].text, "for A");
    assert_eq!(got[0].conversation.channel_key, "ca");
    assert!(
        w.b.inbox.settled().await.is_empty(),
        "B's stale binding of A's channel must not be used"
    );

    let m = message(Some(G2), "cb", MEMBER, true, "for B", PlacementV1::Main);
    let ev = event(m.to_inbound(SHARED_CONNECTION));
    assert_eq!(w.dispatch.dispatch(ev).await, DispatchOutcome::Done);
    let got = w.b.inbox.wait_for(1).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].text, "for B");
    assert_eq!(w.a.inbox.settled().await.len(), 1);
}

#[tokio::test]
async fn shared_connection_ignores_unclaimed_guild() {
    let w = shared_world();
    let m = message(
        Some("g-unclaimed"),
        "ca",
        MEMBER,
        true,
        "anyone?",
        PlacementV1::Main,
    );
    let ev = event(m.to_inbound(SHARED_CONNECTION));
    assert_eq!(w.dispatch.dispatch(ev).await, DispatchOutcome::Done);
    assert!(w.a.inbox.settled().await.is_empty());
    assert!(w.b.inbox.all().is_empty());
    assert!(
        w.api.calls().is_empty(),
        "no reply or reaction: {:?}",
        w.api.calls()
    );
}

#[tokio::test]
async fn shared_connection_owner_dm_goes_to_selected_workspace() {
    let w = shared_world();
    let m = message(None, "dm-oa", "owner-a", false, "hello", PlacementV1::Main);
    let ev = event(m.to_inbound(SHARED_CONNECTION));
    assert_eq!(w.dispatch.dispatch(ev).await, DispatchOutcome::Done);
    let got = w.a.inbox.wait_for(1).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].route, InboundRoute::OwnerDirect);
    assert!(w.b.inbox.settled().await.is_empty());
}

// ------------------------------------------------------ bad payloads

#[tokio::test]
async fn unknown_payload_version_is_skipped() {
    let w = own_world();
    let m = message(Some(GUILD), BOUND, MEMBER, true, "x", PlacementV1::Main);
    let mut ev = own(&m);
    ev.payload_v = 2;
    let out = w.dispatch.dispatch(ev).await;
    assert!(matches!(out, DispatchOutcome::Skipped(_)), "{out:?}");
    assert!(w.a.inbox.settled().await.is_empty());
    assert!(w.api.calls().is_empty());
}

#[tokio::test]
async fn bad_json_is_skipped() {
    let w = own_world();
    let m = message(Some(GUILD), BOUND, MEMBER, true, "x", PlacementV1::Main);
    let mut ev = own(&m);
    ev.payload = "{not json".into();
    let out = w.dispatch.dispatch(ev).await;
    assert!(matches!(out, DispatchOutcome::Skipped(_)), "{out:?}");

    // Valid JSON of the wrong shape as well.
    let mut ev = own(&m);
    ev.payload = r#"{"hello":"world"}"#.into();
    let out = w.dispatch.dispatch(ev).await;
    assert!(matches!(out, DispatchOutcome::Skipped(_)), "{out:?}");

    // An interaction payload under kind `message`.
    let ix = command(Some(GUILD), BOUND, ADMIN, "schedule list", &[]);
    let mut ev = own(&m);
    ev.payload = own_ix(&ix).payload;
    let out = w.dispatch.dispatch(ev).await;
    assert!(matches!(out, DispatchOutcome::Skipped(_)), "{out:?}");

    assert!(w.a.inbox.settled().await.is_empty());
    assert!(w.api.calls().is_empty());
    assert!(w.replies.calls().is_empty());
}

#[tokio::test]
async fn bad_interaction_payload_is_skipped_without_answer() {
    let w = own_world();
    let ix = command(Some(GUILD), BOUND, ADMIN, "schedule list", &[]);
    let mut ev = own_ix(&ix);
    ev.payload = "[]".into();
    let out = w.dispatch.dispatch(ev).await;
    assert!(matches!(out, DispatchOutcome::Skipped(_)), "{out:?}");
    let mut ev = own_ix(&ix);
    ev.payload_v = 2;
    let out = w.dispatch.dispatch(ev).await;
    assert!(matches!(out, DispatchOutcome::Skipped(_)), "{out:?}");
    assert!(w.replies.calls().is_empty());
    assert!(w.a.schedules.calls().is_empty());
}

// ------------------------------------------------------ slash commands

#[tokio::test]
async fn agent_bind_by_non_admin_is_denied_through_interaction_reply() {
    let w = own_world();
    let ix = command(
        Some(GUILD),
        UNBOUND,
        MEMBER,
        "agent bind",
        &[("agent", "beta")],
    );
    assert_eq!(
        w.dispatch.dispatch(own_ix(&ix)).await,
        DispatchOutcome::Done
    );
    assert_eq!(w.replies.calls(), vec![format!("edit {NOT_ADMIN}")]);
    assert!(w.a.bindings.writes().is_empty());
    assert!(!w.a.bindings.snapshot().contains_key(UNBOUND));
    assert!(
        w.api.calls().is_empty(),
        "answered through the interaction, not the bot: {:?}",
        w.api.calls()
    );
}

#[tokio::test]
async fn agent_bind_by_admin_stores_binding() {
    let w = own_world();
    let ix = command(
        Some(GUILD),
        UNBOUND,
        ADMIN,
        "agent bind",
        &[("agent", "beta")],
    );
    assert_eq!(
        w.dispatch.dispatch(own_ix(&ix)).await,
        DispatchOutcome::Done
    );
    assert_eq!(w.a.bindings.snapshot().get(UNBOUND), Some(&id("beta")));
    assert_eq!(
        w.a.bindings.writes(),
        vec![format!("bind {UNBOUND} beta {ADMIN}")]
    );
    let calls = w.replies.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].starts_with("edit "), "{calls:?}");
    assert!(calls[0].contains("beta"), "{calls:?}");

    // Messages in the newly bound channel now reach the agent.
    let m = message(Some(GUILD), UNBOUND, MEMBER, true, "hi", PlacementV1::Main);
    assert_eq!(w.dispatch.dispatch(own(&m)).await, DispatchOutcome::Done);
    assert_eq!(w.a.inbox.wait_for(1).await.len(), 1);
}

#[tokio::test]
async fn agent_unbind_by_admin_removes_binding() {
    let w = own_world();
    let ix = command(Some(GUILD), BOUND, ADMIN, "agent unbind", &[]);
    assert_eq!(
        w.dispatch.dispatch(own_ix(&ix)).await,
        DispatchOutcome::Done
    );
    assert!(!w.a.bindings.snapshot().contains_key(BOUND));
    assert_eq!(w.replies.calls().len(), 1);
}

#[tokio::test]
async fn schedule_list_answers_with_list_text() {
    let w = own_world();
    let ix = command(Some(GUILD), BOUND, ADMIN, "schedule list", &[]);
    assert_eq!(
        w.dispatch.dispatch(own_ix(&ix)).await,
        DispatchOutcome::Done
    );
    assert_eq!(
        w.a.schedules.calls(),
        vec![format!("alpha|{BOUND}|{ADMIN}|list")]
    );
    let calls = w.replies.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        calls[0].starts_with("edit ") && calls[0].contains(&format!("alpha|{BOUND}|{ADMIN}|list")),
        "{calls:?}"
    );
}

#[tokio::test]
async fn new_command_in_a_server_is_refused() {
    let w = own_world();
    let ix = command(Some(GUILD), BOUND, ADMIN, "new", &[]);
    assert_eq!(
        w.dispatch.dispatch(own_ix(&ix)).await,
        DispatchOutcome::Done
    );
    assert_eq!(
        w.replies.calls(),
        vec![format!(
            "edit {}",
            agents_channel_discord::dispatch::NEW_ONLY_IN_DMS
        )]
    );
}

#[tokio::test]
async fn expired_interaction_is_skipped_without_answer() {
    let w = own_world_with_age(Duration::from_secs(840));
    let mut ix = command(Some(GUILD), BOUND, ADMIN, "schedule list", &[]);
    ix.interaction_id = old_snowflake(20);
    let mut ev = own_ix(&ix);
    ev.received_at = Utc::now() - chrono::Duration::minutes(20);
    let out = w.dispatch.dispatch(ev).await;
    assert!(matches!(out, DispatchOutcome::Skipped(_)), "{out:?}");
    assert!(w.replies.calls().is_empty());
    assert!(w.a.schedules.calls().is_empty());
}

#[tokio::test]
async fn schedule_command_in_unclaimed_guild_on_shared_bot_is_refused() {
    let w = shared_world();
    let ix = command(Some("g-unclaimed"), "ca", "admin-a", "schedule list", &[]);
    let ev = event(ix.to_inbound(SHARED_CONNECTION));
    assert_eq!(w.dispatch.dispatch(ev).await, DispatchOutcome::Done);
    assert_eq!(
        w.replies.calls(),
        vec![format!("edit {}", agents_channel_discord::GUILD_NOT_LINKED)]
    );
    assert!(w.a.schedules.calls().is_empty() && w.b.schedules.calls().is_empty());
}

// ------------------------------------------------------------- buttons

#[tokio::test]
async fn admin_approve_updates_card_through_interaction() {
    let w = own_world();
    let ix = button(Some(GUILD), ADMIN, PROPOSAL_A);
    assert_eq!(
        w.dispatch.dispatch(own_ix(&ix)).await,
        DispatchOutcome::Done
    );
    assert!(
        w.a.decisions
            .calls()
            .contains(&format!("decide {PROPOSAL_A} {ADMIN} approve")),
        "{:?}",
        w.a.decisions.calls()
    );
    let calls = w.replies.calls();
    assert!(
        calls.contains(&"card 0".to_string()),
        "the card is replaced, without buttons: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("follow ")),
        "no notice for a decided card: {calls:?}"
    );
}

#[tokio::test]
async fn non_admin_button_gets_ephemeral_notice_and_proposal_unchanged() {
    let w = own_world();
    let ix = button(Some(GUILD), MEMBER, PROPOSAL_A);
    assert_eq!(
        w.dispatch.dispatch(own_ix(&ix)).await,
        DispatchOutcome::Done
    );
    assert_eq!(w.replies.calls(), vec![format!("follow {NO_PERMISSION}")]);
    assert!(
        !w.a.decisions
            .calls()
            .iter()
            .any(|c| c.starts_with("decide")),
        "{:?}",
        w.a.decisions.calls()
    );
    assert_eq!(
        *w.a.decisions.status.lock().unwrap(),
        ProposalStatus::Pending
    );
    assert!(
        !w.api.calls().iter().any(|c| c.starts_with("edit")),
        "card unchanged: {:?}",
        w.api.calls()
    );
}

#[tokio::test]
async fn cross_tenant_button_on_shared_bot_reports_not_found() {
    let w = shared_world();
    // A's proposal pressed in B's guild by B's admin.
    let ix = button(Some(G2), "admin-b", PROPOSAL_A);
    let ev = event(ix.to_inbound(SHARED_CONNECTION));
    assert_eq!(w.dispatch.dispatch(ev).await, DispatchOutcome::Done);
    assert_eq!(
        w.replies.calls(),
        vec![format!("follow {PROPOSAL_NOT_FOUND}")]
    );
    assert!(
        !w.a.decisions
            .calls()
            .iter()
            .any(|c| c.starts_with("decide")),
        "{:?}",
        w.a.decisions.calls()
    );
    assert!(
        !w.b.decisions
            .calls()
            .iter()
            .any(|c| c.starts_with("decide")),
        "{:?}",
        w.b.decisions.calls()
    );
    assert_eq!(
        *w.a.decisions.status.lock().unwrap(),
        ProposalStatus::Pending
    );
}

#[tokio::test]
async fn non_proposal_component_gets_no_answer() {
    let w = own_world();
    let mut ix = button(Some(GUILD), ADMIN, PROPOSAL_A);
    ix.data = InteractionDataV1::Component {
        message_id: "card-1".into(),
        custom_id: "something-else".into(),
    };
    let out = w.dispatch.dispatch(own_ix(&ix)).await;
    assert!(
        matches!(out, DispatchOutcome::Done | DispatchOutcome::Skipped(_)),
        "{out:?}"
    );
    assert!(w.a.decisions.calls().is_empty());
    assert!(
        !w.replies.calls().iter().any(|c| c.starts_with("card")),
        "{:?}",
        w.replies.calls()
    );
}

// ------------------------------------------------------------ ordering

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_messages_of_one_chat_reach_handler_in_order() {
    for round in 0..30 {
        let w = own_world();
        let thread = format!("t-order-{round}");
        let placement = PlacementV1::Thread {
            parent_id: BOUND.into(),
            created_by_bot: true,
        };
        let m1 = message(
            Some(GUILD),
            &thread,
            MEMBER,
            false,
            "first",
            placement.clone(),
        );
        let m2 = message(Some(GUILD), &thread, MEMBER, false, "second", placement);
        let e1 = own(&m1);
        let e2 = own(&m2);
        assert_eq!(e1.chat_key, e2.chat_key);
        assert_eq!(w.dispatch.dispatch(e1).await, DispatchOutcome::Done);
        assert_eq!(w.dispatch.dispatch(e2).await, DispatchOutcome::Done);
        let got = w.a.inbox.wait_for(2).await;
        let texts: Vec<_> = got.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, vec!["first", "second"], "round {round}");
    }
}

// ------------------------------------------------- REST-only outbound

struct Registry {
    token: &'static str,
}

#[async_trait]
impl BotRegistry for Registry {
    async fn tenants_with_bot(&self) -> Result<Vec<TenantId>, BackendError> {
        Ok(vec![ta()])
    }
    async fn load(&self, tenant: TenantId) -> Result<Option<BotRecord>, BackendError> {
        Ok((tenant == ta()).then(|| BotRecord {
            tenant_status: TenantStatus::Active,
            bot_status: BotStatus::Active,
            token: SecretString::new(self.token),
        }))
    }
    async fn allowed_guilds(&self, _: TenantId) -> Result<Vec<String>, BackendError> {
        Ok(vec![GUILD.into()])
    }
    async fn set_status(&self, _: TenantId, _: BotStatus) -> Result<(), BackendError> {
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct SeenRequest {
    method: String,
    path: String,
    auth: Option<String>,
}

/// A local stand-in for Discord's REST API: records requests, answers 204.
async fn mock_discord() -> (String, Arc<Mutex<Vec<SeenRequest>>>) {
    use axum::http::{HeaderMap, Method, StatusCode, Uri};
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    let app = axum::Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
        let s = s.clone();
        async move {
            s.lock().unwrap().push(SeenRequest {
                method: method.to_string(),
                path: uri.path().to_owned(),
                auth: headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned),
            });
            StatusCode::NO_CONTENT
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, seen)
}

#[tokio::test]
async fn own_mode_outbound_works_without_any_gateway_connection() {
    let (base, seen) = mock_discord().await;
    let apis = DiscordApis::with_proxy(Arc::new(Registry { token: "own-token" }), None, base);
    apis.refresh_all().await.unwrap();
    assert!(!apis.uses_shared_bot(ta()));

    // No supervisor, no gateway: the REST client exists anyway.
    let api = apis.api(ta()).expect("own tenant gets a REST client");
    api.broadcast_typing("123456789").await.unwrap();
    api.create_reaction("123456789", "987654321", "👀")
        .await
        .unwrap();

    let own = apis.own_api(ta()).await.expect("own_api");
    own.broadcast_typing("555").await.unwrap();

    let reqs = seen.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3, "{reqs:?}");
    assert!(
        reqs.iter()
            .any(|r| r.method == "POST" && r.path.ends_with("/channels/123456789/typing")),
        "{reqs:?}"
    );
    assert!(
        reqs.iter().any(|r| r.method == "PUT"
            && r.path
                .contains("/channels/123456789/messages/987654321/reactions/")),
        "{reqs:?}"
    );
    for r in &reqs {
        assert_eq!(r.auth.as_deref(), Some("Bot own-token"), "{r:?}");
    }

    // The dispatch with these clients sends through the same REST API.
    assert!(apis.shared_bot_api().is_none());
    let other = TenantId::from_u128(0xC);
    assert!(apis.api(other).is_none(), "no shared bot configured");
}

#[tokio::test]
async fn invalid_or_suspended_own_bot_gets_no_client() {
    struct Bad(BotStatus, TenantStatus);
    #[async_trait]
    impl BotRegistry for Bad {
        async fn tenants_with_bot(&self) -> Result<Vec<TenantId>, BackendError> {
            Ok(vec![ta()])
        }
        async fn load(&self, _: TenantId) -> Result<Option<BotRecord>, BackendError> {
            Ok(Some(BotRecord {
                tenant_status: self.1,
                bot_status: self.0,
                token: SecretString::new("t"),
            }))
        }
        async fn allowed_guilds(&self, _: TenantId) -> Result<Vec<String>, BackendError> {
            Ok(vec![])
        }
        async fn set_status(&self, _: TenantId, _: BotStatus) -> Result<(), BackendError> {
            Ok(())
        }
    }
    let (base, _seen) = mock_discord().await;
    let apis = DiscordApis::with_proxy(
        Arc::new(Bad(BotStatus::Invalid, TenantStatus::Active)),
        None,
        base.clone(),
    );
    apis.refresh_all().await.unwrap();
    assert!(apis.api(ta()).is_none(), "invalid token: no client");

    let apis = DiscordApis::with_proxy(
        Arc::new(Bad(BotStatus::Active, TenantStatus::Suspended)),
        None,
        base,
    );
    apis.refresh_all().await.unwrap();
    assert!(apis.api(ta()).is_none(), "suspended tenant: no client");
    assert!(apis.own_api(ta()).await.is_none());
}
