//! Blind acceptance (owner-dm-agent tasks 3.1, 3.3-3.6): direct messages
//! from the tenant's owners are routed to the tenant's default agent;
//! everyone else's DMs are ignored silently; `/new` is DM-only and
//! owner-only; proposal cards in DMs accept owners' presses only. Tested
//! against the spec scenarios of discord-direct-messages and the MODIFIED
//! discord-channel requirements, on the public API and the real store.

mod common;

use std::sync::{Arc, Mutex};

use agents_channel_discord::commands::{
    NEW_CONVERSATION_FAILED, NEW_CONVERSATION_STARTED, NOT_OWNER, new_direct_conversation,
};
use agents_channel_discord::proposals::{
    NO_PERMISSION, card_channel, custom_id, post_card, show_decision,
};
use agents_channel_discord::router::{NO_DEFAULT_AGENT_REPLY, direct_conversation};
use agents_channel_discord::{
    AccessLists, AccessPolicy, AgentDirectory, BackendError, Backends, ButtonAction, ButtonPress,
    ButtonResponse, ChannelPlacement, Commands, Decided, DecidedVia, DiscordApi, IgnoreReason,
    MessageEvent, MessageRouter, ProposalButtons, ProposalCard, ProposalDecisions, ProposalView,
    RouteOutcome, StaticAgentDirectory, StoreAccess, StoreAgents, StoreBindings, TenantAccess,
};
use agents_core::agent::Effort;
use agents_core::channel::{
    Attachment, Author, ChannelError, ConversationRef, InboundHandler, InboundMessage, InboundRoute,
};
use agents_core::sandbox::NetworkMode;
use agents_core::testing::agent_spec;
use agents_core::{AgentId, AgentKey, TenantId, TenantRole};
use agents_store::{
    AgentDefinition, ProposalId, ProposalKind, ProposalOrigin, ProposalPayload, ProposalStatus,
    ScheduleDraft, ScheduleProposal, Store, TenantStore,
};
use async_trait::async_trait;
use chrono::{FixedOffset, TimeZone, Utc};
use common::{FakeApi, Inbox, MemBindings, Recorder, author};

const OWNER: &str = "7";
const OWNER2: &str = "8";
const ADMIN: &str = "11";
const STRANGER: &str = "99";
const GUILD: &str = "1000";
const DM: &str = "dm-700";
const DM2: &str = "dm-800";

fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

/// Owners `7` and `8`, admin user `11`, guild `1000` allowed.
fn owners_policy() -> Arc<AccessPolicy> {
    Arc::new(
        AccessPolicy::new(&AccessLists {
            allowed_guilds: vec![GUILD.into()],
            admin_user_ids: vec![ADMIN.into()],
            admin_role_ids: vec![],
        })
        .with_owners([OWNER, OWNER2]),
    )
}

/// Same owners, but no allowed guild at all.
fn owners_policy_no_guilds() -> Arc<AccessPolicy> {
    Arc::new(AccessPolicy::new(&AccessLists::default()).with_owners([OWNER]))
}

/// `alpha` (enabled) and `sleepy` (disabled), with `dm` as the default agent.
fn directory_with(dm: Option<&str>) -> Arc<dyn AgentDirectory> {
    let mut sleepy = agent_spec("sleepy");
    sleepy.disabled = true;
    sleepy.name = "Sleepy Bot".into();
    let specs = [agent_spec("alpha"), sleepy];
    let dir = StaticAgentDirectory::from_specs(specs.iter());
    Arc::new(match dm {
        Some(a) => dir.with_default_agent(id(a)),
        None => dir,
    })
}

fn dm_event(channel: &str, user: &str, text: &str) -> MessageEvent {
    MessageEvent {
        guild_id: None,
        channel_id: channel.into(),
        message_id: "m1".into(),
        author: author(user),
        author_is_bot: false,
        mentions_bot: false,
        text: text.into(),
        attachments: vec![],
        placement: None,
    }
}

fn no_thread_calls(api: &FakeApi) {
    assert!(
        api.calls().iter().all(|c| !c.starts_with("thread")),
        "no thread may be created for a DM: {:?}",
        api.calls()
    );
}

// ---------------------------------------------------------------------------
// 只處理租戶 owner 的私訊
// ---------------------------------------------------------------------------

#[tokio::test]
async fn owner_dm_is_dispatched_to_the_default_agent_in_the_dm_itself() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[]),
        directory_with(Some("alpha")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router
        .route(&api, &inbox, dm_event(DM, OWNER, "hello there"))
        .await
        .unwrap();
    let conv = ConversationRef {
        channel_kind: "discord".into(),
        channel_key: DM.into(),
        conversation_key: DM.into(),
    };
    assert_eq!(out, RouteOutcome::Dispatched(conv.clone()));
    let msgs = inbox.all();
    assert_eq!(msgs.len(), 1);
    let m = &msgs[0];
    assert_eq!(m.route, InboundRoute::OwnerDirect);
    assert_eq!(m.conversation, conv);
    assert_eq!(m.conversation, direct_conversation(DM));
    assert_eq!(m.source.channel_kind, "discord");
    assert_eq!(m.source.channel_key, DM, "reply goes straight into the DM");
    assert_eq!(m.source.message_id, "m1");
    assert_eq!(m.author.id, OWNER);
    assert_eq!(m.text, "hello there");
    no_thread_calls(&api);
    assert!(
        api.calls().is_empty(),
        "no reply from the router itself: {:?}",
        api.calls()
    );
}

#[tokio::test]
async fn owner_dm_does_not_depend_on_the_guild_allow_list() {
    let router = MessageRouter::new(
        owners_policy_no_guilds(),
        MemBindings::with(&[]),
        directory_with(Some("alpha")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router
        .route(&api, &inbox, dm_event(DM, OWNER, "hi"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(inbox.all().len(), 1);
}

#[tokio::test]
async fn non_owner_dms_get_nothing_even_when_mentioning_or_attaching() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[(DM, "alpha")]),
        directory_with(Some("alpha")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    for user in [ADMIN, STRANGER] {
        let mut ev = dm_event(DM, user, "please run");
        ev.mentions_bot = true;
        ev.attachments = vec![Attachment {
            filename: "a.txt".into(),
            url: "https://cdn.example/a.txt".into(),
            size: 3,
        }];
        let out = router.route(&api, &inbox, ev).await.unwrap();
        assert_eq!(
            out,
            RouteOutcome::Ignored(IgnoreReason::DirectMessage),
            "user {user}"
        );
    }
    assert!(inbox.all().is_empty());
    assert!(
        api.calls().is_empty(),
        "no reply or reaction: {:?}",
        api.calls()
    );
}

#[tokio::test]
async fn bot_authored_dm_is_ignored() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[]),
        directory_with(Some("alpha")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let mut ev = dm_event(DM, OWNER, "echo");
    ev.author_is_bot = true;
    let out = router.route(&api, &inbox, ev).await.unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::FromBot));
    assert!(inbox.all().is_empty());
    assert!(api.calls().is_empty());
}

/// Access whose checks all fail.
struct BrokenAccess;

#[async_trait]
impl TenantAccess for BrokenAccess {
    async fn check_guild(&self, _: &str) -> Result<bool, BackendError> {
        Err(BackendError("db down".into()))
    }
    async fn check_admin(&self, _: &agents_channel_discord::Invoker) -> Result<bool, BackendError> {
        Err(BackendError("db down".into()))
    }
    async fn check_owner(&self, _: &str) -> Result<bool, BackendError> {
        Err(BackendError("db down".into()))
    }
}

#[tokio::test]
async fn failed_owner_check_counts_as_not_an_owner() {
    let router = MessageRouter::new(
        Arc::new(BrokenAccess),
        MemBindings::with(&[]),
        directory_with(Some("alpha")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router
        .route(&api, &inbox, dm_event(DM, OWNER, "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::DirectMessage));
    assert!(inbox.all().is_empty());
    assert!(api.calls().is_empty());
}

// --- on the real store ------------------------------------------------------

const S_OWNER_A: &str = "5001";
const S_OWNER_B: &str = "5002";
const S_ADMIN_A: &str = "5003";
const S_GUILD_A: &str = "620000000000000001";

fn def(slug: &str, disabled: bool) -> AgentDefinition {
    AgentDefinition {
        slug: id(slug),
        name: format!("{slug} display"),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled,
    }
}

struct World {
    store: Store,
    a: TenantStore,
    b: TenantStore,
    w: AgentKey,
    r: AgentKey,
}

/// Tenant A (owner 5001, admin 5003) has agents `w` and `r`; tenant B
/// (owner 5002) has `bee`. A starts with no default agent (cleared
/// explicitly after the auto-default); B has `bee` as its default.
async fn world() -> World {
    let store = Store::open_in_memory().await.unwrap();
    let a = store
        .operator()
        .create_tenant("A", S_OWNER_A)
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .create_tenant("B", S_OWNER_B)
        .await
        .unwrap()
        .id;
    let ta = store.tenant(a);
    ta.allow_guild(S_GUILD_A).await.unwrap();
    ta.add_member(S_ADMIN_A, TenantRole::Admin).await.unwrap();
    let w = ta.create_agent(def("w", false)).await.unwrap().key;
    let r = ta.create_agent(def("r", false)).await.unwrap().key;
    // The first agent is auto-default; these tests start from "not set".
    ta.set_default_agent(None).await.unwrap();
    let tb = store.tenant(b);
    let bee = tb.create_agent(def("bee", false)).await.unwrap().key;
    tb.set_default_agent(Some(bee)).await.unwrap();
    World {
        store,
        a: ta,
        b: tb,
        w,
        r,
    }
}

fn store_router(ts: &TenantStore) -> MessageRouter {
    MessageRouter::new(
        Arc::new(StoreAccess::new(ts.clone())),
        Arc::new(StoreBindings::new(ts.clone(), "discord")),
        Arc::new(StoreAgents::new(ts.clone())),
    )
}

#[tokio::test]
async fn store_owner_dm_is_dispatched() {
    let w = world().await;
    w.a.set_default_agent(Some(w.w)).await.unwrap();
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = store_router(&w.a)
        .route(&api, &inbox, dm_event(DM, S_OWNER_A, "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Dispatched(direct_conversation(DM)));
    assert_eq!(inbox.all()[0].route, InboundRoute::OwnerDirect);
    no_thread_calls(&api);
}

#[tokio::test]
async fn store_admin_dm_is_ignored_silently() {
    let w = world().await;
    w.a.set_default_agent(Some(w.w)).await.unwrap();
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = store_router(&w.a)
        .route(&api, &inbox, dm_event(DM, S_ADMIN_A, "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::DirectMessage));
    assert!(inbox.all().is_empty());
    assert!(api.calls().is_empty(), "{:?}", api.calls());
}

#[tokio::test]
async fn store_other_tenants_owner_dm_is_ignored() {
    let w = world().await;
    w.a.set_default_agent(Some(w.w)).await.unwrap();
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = store_router(&w.a)
        .route(&api, &inbox, dm_event(DM, S_OWNER_B, "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::DirectMessage));
    assert!(inbox.all().is_empty());
    assert!(api.calls().is_empty());
    // And B's owner is served by B's own bot.
    let out = store_router(&w.b)
        .route(&api, &inbox, dm_event(DM2, S_OWNER_B, "hi"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
}

#[tokio::test]
async fn store_demoted_owner_dm_is_ignored() {
    let w = world().await;
    w.a.set_default_agent(Some(w.w)).await.unwrap();
    // Transfer ownership: the admin becomes owner, the old owner admin.
    w.a.set_member_role(S_ADMIN_A, TenantRole::Owner)
        .await
        .unwrap();
    // billing-accounts: the new owner takes over paying before the old
    // owner (the payer) can step down.
    w.store
        .billing()
        .take_over_payment(
            w.a.tenant_id(),
            &agents_store::PersonId::from_stored(S_ADMIN_A),
        )
        .await
        .unwrap()
        .unwrap();
    w.a.set_member_role(S_OWNER_A, TenantRole::Admin)
        .await
        .unwrap();
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let router = store_router(&w.a);
    let out = router
        .route(&api, &inbox, dm_event(DM, S_OWNER_A, "still me?"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::DirectMessage));
    assert!(inbox.all().is_empty());
    assert!(api.calls().is_empty());
    // The new owner is served.
    let out = router
        .route(&api, &inbox, dm_event(DM2, S_ADMIN_A, "hi"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
}

// ---------------------------------------------------------------------------
// 私訊交給租戶的預設 Agent
// ---------------------------------------------------------------------------

fn replies(api: &FakeApi) -> Vec<String> {
    api.calls()
        .into_iter()
        .filter(|c| c.starts_with("reply "))
        .collect()
}

#[tokio::test]
async fn unset_default_agent_replies_with_console_hint_and_starts_nothing() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[]),
        directory_with(None),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router
        .route(&api, &inbox, dm_event(DM, OWNER, "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::NoDefaultAgent);
    assert!(inbox.all().is_empty());
    assert_eq!(
        replies(&api),
        vec![format!("reply {DM} m1 {NO_DEFAULT_AGENT_REPLY}")]
    );
    assert!(
        NO_DEFAULT_AGENT_REPLY.contains("console"),
        "{NO_DEFAULT_AGENT_REPLY}"
    );
    no_thread_calls(&api);
}

#[tokio::test]
async fn unknown_default_agent_counts_as_unset() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[]),
        directory_with(Some("ghost")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router
        .route(&api, &inbox, dm_event(DM, OWNER, "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::NoDefaultAgent);
    assert!(inbox.all().is_empty());
}

#[tokio::test]
async fn disabled_default_agent_replies_disabled_and_starts_nothing() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[]),
        directory_with(Some("sleepy")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router
        .route(&api, &inbox, dm_event(DM, OWNER, "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::AgentDisabled(id("sleepy")));
    assert!(inbox.all().is_empty());
    let r = replies(&api);
    assert_eq!(r.len(), 1, "{r:?}");
    assert!(r[0].starts_with(&format!("reply {DM} m1 ")), "{r:?}");
    assert!(r[0].contains("disabled"), "{r:?}");
    no_thread_calls(&api);
}

#[tokio::test]
async fn store_deleting_the_default_agent_unsets_it() {
    let w = world().await;
    w.a.set_default_agent(Some(w.w)).await.unwrap();
    assert!(w.a.delete_agent(w.w).await.unwrap());
    assert_eq!(w.a.default_agent().await.unwrap(), None);
    let agents = StoreAgents::new(w.a.clone());
    assert_eq!(agents.default_agent().await.unwrap(), None);
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = store_router(&w.a)
        .route(&api, &inbox, dm_event(DM, S_OWNER_A, "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::NoDefaultAgent);
    assert!(inbox.all().is_empty());
    assert_eq!(
        replies(&api),
        vec![format!("reply {DM} m1 {NO_DEFAULT_AGENT_REPLY}")]
    );
}

#[tokio::test]
async fn store_switching_the_default_agent_applies_to_the_next_dm() {
    let w = world().await;
    let router = store_router(&w.a); // built once: no restart in between
    let agents = StoreAgents::new(w.a.clone());
    let api = FakeApi::default();
    let inbox = Inbox::default();

    // Unset at first.
    assert_eq!(
        router
            .route(&api, &inbox, dm_event(DM, S_OWNER_A, "1"))
            .await
            .unwrap(),
        RouteOutcome::NoDefaultAgent
    );
    // W set: dispatched.
    w.a.set_default_agent(Some(w.w)).await.unwrap();
    assert_eq!(agents.default_agent().await.unwrap(), Some(id("w")));
    assert!(matches!(
        router
            .route(&api, &inbox, dm_event(DM, S_OWNER_A, "2"))
            .await
            .unwrap(),
        RouteOutcome::Dispatched(_)
    ));
    // Switch to R and disable it: the router now consults R, not W.
    w.a.set_default_agent(Some(w.r)).await.unwrap();
    assert_eq!(agents.default_agent().await.unwrap(), Some(id("r")));
    w.a.set_agent_disabled(w.r, true).await.unwrap();
    assert_eq!(
        router
            .route(&api, &inbox, dm_event(DM, S_OWNER_A, "3"))
            .await
            .unwrap(),
        RouteOutcome::AgentDisabled(id("r"))
    );
    // Re-enable R: dispatched again.
    w.a.set_agent_disabled(w.r, false).await.unwrap();
    assert!(matches!(
        router
            .route(&api, &inbox, dm_event(DM, S_OWNER_A, "4"))
            .await
            .unwrap(),
        RouteOutcome::Dispatched(_)
    ));
    assert_eq!(inbox.all().len(), 2);
}

#[tokio::test]
async fn store_default_agent_of_another_tenant_cannot_be_set() {
    let w = world().await;
    let b_agent = w.b.default_agent().await.unwrap().unwrap();
    assert!(w.a.set_default_agent(Some(b_agent)).await.is_err());
    assert_eq!(w.a.default_agent().await.unwrap(), None);
}

/// Directory whose default-agent lookup fails.
struct BrokenDirectory;

#[async_trait]
impl AgentDirectory for BrokenDirectory {
    async fn lookup(&self, _: &AgentId) -> Option<agents_channel_discord::AgentInfo> {
        None
    }
    async fn default_agent(&self) -> Result<Option<AgentId>, BackendError> {
        Err(BackendError("db down".into()))
    }
}

#[tokio::test]
async fn failing_default_agent_lookup_starts_nothing() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[]),
        Arc::new(BrokenDirectory),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router.route(&api, &inbox, dm_event(DM, OWNER, "hi")).await;
    assert!(out.is_err(), "{out:?}");
    assert!(inbox.all().is_empty());
}

// ---------------------------------------------------------------------------
// 私訊對話延續 (adapter part): one conversation per DM channel
// ---------------------------------------------------------------------------

#[tokio::test]
async fn consecutive_dms_share_a_conversation_and_two_owners_do_not() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[]),
        directory_with(Some("alpha")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    for (ch, user, text) in [
        (DM, OWNER, "remember Falcon"),
        (DM2, OWNER2, "remember Eagle"),
        (DM, OWNER, "what is the code name"),
    ] {
        router
            .route(&api, &inbox, dm_event(ch, user, text))
            .await
            .unwrap();
    }
    let m = inbox.all();
    assert_eq!(m.len(), 3);
    assert_eq!(m[0].conversation, m[2].conversation);
    assert_ne!(m[0].conversation, m[1].conversation);
    assert_eq!(m[1].conversation, direct_conversation(DM2));
    assert!(m.iter().all(|x| x.route == InboundRoute::OwnerDirect));
    no_thread_calls(&api);
}

#[tokio::test]
async fn owner_dm_attachments_are_passed_on() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[]),
        directory_with(Some("alpha")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let att = Attachment {
        filename: "report.pdf".into(),
        url: "https://cdn.example/report.pdf".into(),
        size: 1234,
    };
    let mut ev = dm_event(DM, OWNER, "");
    ev.attachments = vec![att.clone()];
    let out = router.route(&api, &inbox, ev).await.unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(inbox.all()[0].attachments, vec![att]);
}

#[tokio::test]
async fn empty_owner_dm_is_ignored() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[]),
        directory_with(Some("alpha")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router
        .route(&api, &inbox, dm_event(DM, OWNER, "   "))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::Empty));
    assert!(inbox.all().is_empty());
}

// ---------------------------------------------------------------------------
// Guild path unchanged
// ---------------------------------------------------------------------------

#[tokio::test]
async fn guild_messages_still_use_bindings_threads_and_the_allow_list() {
    // Even with a default agent set and the author an owner.
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[("chan-1", "alpha")]),
        directory_with(Some("sleepy")),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let mut ev = dm_event("chan-1", OWNER, "hello");
    ev.guild_id = Some(GUILD.into());
    ev.mentions_bot = true;
    let out = router.route(&api, &inbox, ev.clone()).await.unwrap();
    let RouteOutcome::Dispatched(conv) = out else {
        panic!("{out:?}")
    };
    assert_eq!(conv.channel_key, "chan-1");
    assert_eq!(conv.conversation_key, "thread-1");
    assert_eq!(inbox.all()[0].route, InboundRoute::Bound);
    assert!(
        api.calls()
            .iter()
            .any(|c| c.starts_with("thread_from chan-1 m1"))
    );

    // In a thread the bot created: continues there.
    api.thread("thread-9", "chan-1", true);
    let mut t = ev.clone();
    t.channel_id = "thread-9".into();
    t.mentions_bot = false;
    let out = router.route(&api, &inbox, t).await.unwrap();
    assert_eq!(
        out,
        RouteOutcome::Dispatched(ConversationRef {
            channel_kind: "discord".into(),
            channel_key: "chan-1".into(),
            conversation_key: "thread-9".into(),
        })
    );

    // A guild that is not allowed is still ignored, even for an owner.
    let mut other = ev.clone();
    other.guild_id = Some("4242".into());
    assert_eq!(
        router.route(&api, &inbox, other).await.unwrap(),
        RouteOutcome::Ignored(IgnoreReason::GuildNotAllowed("4242".into()))
    );
    // Unbound channel with a mention still says "not bound".
    let mut unbound = ev;
    unbound.channel_id = "chan-2".into();
    assert_eq!(
        router.route(&api, &inbox, unbound).await.unwrap(),
        RouteOutcome::NotBound
    );
}

// ---------------------------------------------------------------------------
// 以 /new 開始新的私訊對話
// ---------------------------------------------------------------------------

/// Records `reset_direct_conversation` calls; fails them if `fail`.
#[derive(Default)]
struct ResetSpy {
    fail: bool,
    resets: Mutex<Vec<(Author, ConversationRef)>>,
    handled: Mutex<Vec<InboundMessage>>,
}

impl agents_channel_discord::MessageHandoff for ResetSpy {
    fn hand_off(&self, msg: InboundMessage) {
        self.handled.lock().unwrap().push(msg);
    }
}

#[async_trait]
impl InboundHandler for ResetSpy {
    async fn handle(&self, msg: InboundMessage) {
        self.handled.lock().unwrap().push(msg);
    }
    async fn reset_direct_conversation(
        &self,
        owner: &Author,
        conversation: ConversationRef,
    ) -> Result<(), ChannelError> {
        self.resets
            .lock()
            .unwrap()
            .push((owner.clone(), conversation));
        if self.fail {
            Err(ChannelError::Other("boom".into()))
        } else {
            Ok(())
        }
    }
}

fn commands(access: Arc<dyn TenantAccess>) -> Commands {
    Commands::new(
        access,
        Backends {
            bindings: MemBindings::with(&[]),
            agents: directory_with(Some("alpha")),
            schedules: Arc::new(Recorder::default()),
        },
    )
}

#[tokio::test]
async fn new_is_refused_for_non_owners() {
    let c = commands(owners_policy());
    assert_eq!(c.authorize_owner(ADMIN).await, Err(NOT_OWNER.to_owned()));
    assert_eq!(c.authorize_owner(STRANGER).await, Err(NOT_OWNER.to_owned()));
    assert!(NOT_OWNER.to_lowercase().contains("owner"));
}

#[tokio::test]
async fn new_refuses_when_the_owner_check_fails() {
    let c = commands(Arc::new(BrokenAccess));
    let out = c.authorize_owner(OWNER).await;
    assert!(out.is_err(), "{out:?}");
}

#[tokio::test]
async fn new_is_allowed_for_owners_on_the_store() {
    let w = world().await;
    let c = commands(Arc::new(StoreAccess::new(w.a.clone())));
    assert_eq!(c.authorize_owner(S_OWNER_A).await, Ok(()));
    assert_eq!(
        c.authorize_owner(S_ADMIN_A).await,
        Err(NOT_OWNER.to_owned())
    );
    assert_eq!(
        c.authorize_owner(S_OWNER_B).await,
        Err(NOT_OWNER.to_owned())
    );
}

#[tokio::test]
async fn new_resets_the_owners_dm_conversation() {
    let spy = ResetSpy::default();
    let owner = author(OWNER);
    let reply = new_direct_conversation(&spy, &owner, DM).await;
    assert_eq!(reply, NEW_CONVERSATION_STARTED);
    let resets = spy.resets.lock().unwrap().clone();
    assert_eq!(resets, vec![(owner, direct_conversation(DM))]);
    assert!(spy.handled.lock().unwrap().is_empty(), "/new starts no run");
}

#[tokio::test]
async fn new_reset_targets_the_same_conversation_as_the_owners_dms() {
    let router = MessageRouter::new(
        owners_policy(),
        MemBindings::with(&[]),
        directory_with(Some("alpha")),
    );
    let api = FakeApi::default();
    let spy = ResetSpy::default();
    let out = router
        .route(&api, &spy, dm_event(DM, OWNER, "Falcon"))
        .await
        .unwrap();
    let RouteOutcome::Dispatched(conv) = out else {
        panic!("{out:?}")
    };
    new_direct_conversation(&spy, &author(OWNER), DM).await;
    assert_eq!(spy.resets.lock().unwrap()[0].1, conv);
}

#[tokio::test]
async fn new_reports_a_failed_reset() {
    let spy = ResetSpy {
        fail: true,
        ..Default::default()
    };
    let reply = new_direct_conversation(&spy, &author(OWNER), DM).await;
    assert_eq!(reply, NEW_CONVERSATION_FAILED);
    assert_ne!(NEW_CONVERSATION_FAILED, NEW_CONVERSATION_STARTED);
}

#[tokio::test]
async fn new_with_a_handler_without_dm_support_fails_cleanly() {
    let inbox = Inbox::default(); // default reset_direct_conversation: unsupported
    let reply = new_direct_conversation(&inbox, &author(OWNER), DM).await;
    assert_eq!(reply, NEW_CONVERSATION_FAILED);
}

/// The bot glue is a private module; check its declarations at source level
/// (the gateway intents and the command registration are not reachable from
/// the public API).
#[test]
fn bot_declares_dm_intent_and_registers_new_only_globally_for_bot_dms() {
    let src = include_str!("../src/bot.rs");
    let intents_start = src.find("const INTENTS").expect("INTENTS constant");
    let intents = &src[intents_start..intents_start + src[intents_start..].find(';').unwrap()];
    assert!(intents.contains("DIRECT_MESSAGES"), "{intents}");
    assert!(intents.contains("GUILD_MESSAGES"), "{intents}");
    assert!(intents.contains("MESSAGE_CONTENT"), "{intents}");
    assert!(!intents.contains("DIRECT_MESSAGE_TYPING"), "{intents}");
    assert!(!intents.contains("DIRECT_MESSAGE_REACTIONS"), "{intents}");

    // `/new` is a DM-only command.
    let attr = src
        .lines()
        .find(|l| l.contains("rename = \"new\""))
        .expect("a command renamed to `new`");
    assert!(attr.contains("interaction_context = \"BotDm\""), "{attr}");
    // Guild registration uses the guild list; `/new` goes through global
    // registration only.
    assert!(src.contains("register_globally"));
    let guild_list_start = src.find("fn command_list()").expect("guild command list");
    let guild_list =
        &src[guild_list_start..guild_list_start + src[guild_list_start..].find('}').unwrap()];
    assert!(!guild_list.contains("new"), "{guild_list}");
}

// ---------------------------------------------------------------------------
// 私訊中的排程提案卡片 / 排程提案卡片與核准按鈕
// ---------------------------------------------------------------------------

const PROPOSAL: &str = "8a4f3c1e-0000-4000-8000-000000000001";
const CARD: &str = "card-1";

fn dm_proposal(status: ProposalStatus, decided_by: Option<&str>) -> ScheduleProposal {
    let created = Utc.with_ymd_and_hms(2026, 11, 3, 1, 0, 0).unwrap();
    ScheduleProposal {
        id: ProposalId(PROPOSAL.parse().unwrap()),
        tenant_id: TenantId::from_u128(1),
        agent_key: AgentKey::random(),
        kind: ProposalKind::Create,
        target: None,
        payload: ProposalPayload {
            draft: Some(ScheduleDraft {
                cron: "0 9 * * *".into(),
                timezone: "Asia/Taipei".into(),
                prompt: "Summarize news and DM me".into(),
                channel_kind: "discord-dm".into(),
                channel_key: OWNER.into(),
            }),
            before: None,
        },
        requested_by: OWNER.into(),
        requested_via_run: "run-1".into(),
        origin: ProposalOrigin {
            guild_id: None,
            channel_id: Some(DM.into()),
            thread_id: Some(DM.into()),
            channel_kind: None,
        },
        card_message_id: Some(CARD.into()),
        status,
        decided_by: decided_by.map(str::to_owned),
        decided_at: decided_by.map(|_| created),
        failure: None,
        result_schedule: None,
        created_at: created,
        expires_at: created + chrono::Duration::hours(24),
    }
}

fn dm_view(status: ProposalStatus, by: Option<&str>) -> ProposalView {
    ProposalView {
        proposal: dm_proposal(status, by),
        agent: "`alpha` (Alpha Bot)".into(),
        next_run: Some(
            FixedOffset::east_opt(8 * 3600)
                .unwrap()
                .with_ymd_and_hms(2026, 11, 4, 9, 0, 0)
                .unwrap(),
        ),
        failure: None,
    }
}

/// Pending until decided; records calls.
#[derive(Default)]
struct Decisions {
    calls: Mutex<Vec<String>>,
}

impl Decisions {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ProposalDecisions for Decisions {
    async fn view(&self, id: &str) -> Result<Option<ProposalView>, BackendError> {
        self.calls.lock().unwrap().push(format!("view {id}"));
        Ok((id == PROPOSAL).then(|| dm_view(ProposalStatus::Pending, None)))
    }
    async fn decide(
        &self,
        id: &str,
        by: &str,
        action: ButtonAction,
    ) -> Result<Decided, BackendError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("decide {id} {by} {}", action.as_str()));
        let status = match action {
            ButtonAction::Approve => ProposalStatus::Approved,
            ButtonAction::Reject => ProposalStatus::Rejected,
        };
        Ok(Decided::Now(dm_view(status, Some(by))))
    }
}

fn dm_press(user: &str, action: ButtonAction) -> ButtonPress {
    ButtonPress {
        guild_id: None,
        channel_id: DM.into(),
        message_id: CARD.into(),
        user_id: user.into(),
        role_ids: vec![],
        custom_id: custom_id(PROPOSAL, action),
    }
}

fn card_text(card: &ProposalCard) -> String {
    let mut s = format!("{}\n{}\n", card.title, card.description);
    for f in &card.fields {
        s.push_str(&format!("{}: {}\n", f.name, f.value));
    }
    s
}

#[tokio::test]
async fn owner_approves_a_dm_proposal_card() {
    let d = Arc::new(Decisions::default());
    let buttons = ProposalButtons::new(owners_policy(), d.clone());
    let out = buttons
        .handle(&dm_press(OWNER, ButtonAction::Approve))
        .await;
    let ButtonResponse::UpdateCard { card, reply } = out else {
        panic!("{out:?}")
    };
    assert!(card.buttons.is_empty(), "buttons disabled after approval");
    let text = card_text(&card);
    assert!(
        text.contains("Approved") || text.contains("approved"),
        "{text}"
    );
    assert!(text.contains(OWNER), "card names who approved: {text}");
    let reply = reply.expect("the DM is told the outcome");
    assert!(reply.contains("approved"), "{reply}");
    assert!(reply.contains("Next run"), "{reply}");
    assert!(
        d.calls()
            .contains(&format!("decide {PROPOSAL} {OWNER} approve"))
    );
}

#[tokio::test]
async fn owner_on_the_store_can_press_dm_cards_but_admins_cannot() {
    let w = world().await;
    let d = Arc::new(Decisions::default());
    let buttons = ProposalButtons::new(Arc::new(StoreAccess::new(w.a.clone())), d.clone());
    for user in [S_ADMIN_A, S_OWNER_B, "123456"] {
        assert_eq!(
            buttons.handle(&dm_press(user, ButtonAction::Approve)).await,
            ButtonResponse::Notice(NO_PERMISSION.into()),
            "user {user}"
        );
    }
    assert!(
        d.calls().is_empty(),
        "nothing looked up for refused presses: {:?}",
        d.calls()
    );
    let out = buttons
        .handle(&dm_press(S_OWNER_A, ButtonAction::Reject))
        .await;
    assert!(matches!(out, ButtonResponse::UpdateCard { .. }), "{out:?}");
    assert!(
        d.calls()
            .contains(&format!("decide {PROPOSAL} {S_OWNER_A} reject"))
    );
}

#[tokio::test]
async fn dm_button_with_failing_owner_check_changes_nothing() {
    let d = Arc::new(Decisions::default());
    let buttons = ProposalButtons::new(Arc::new(BrokenAccess), d.clone());
    let out = buttons
        .handle(&dm_press(OWNER, ButtonAction::Approve))
        .await;
    assert!(matches!(out, ButtonResponse::Notice(_)), "{out:?}");
    assert_ne!(out, ButtonResponse::Notice(NO_PERMISSION.into()));
    assert!(d.calls().is_empty());
}

#[tokio::test]
async fn non_proposal_buttons_in_dm_are_ignored() {
    let d = Arc::new(Decisions::default());
    let buttons = ProposalButtons::new(owners_policy(), d.clone());
    let mut p = dm_press(OWNER, ButtonAction::Approve);
    p.custom_id = "something-else".into();
    assert_eq!(buttons.handle(&p).await, ButtonResponse::Ignore);
}

#[tokio::test]
async fn guild_buttons_still_need_an_admin_not_an_owner() {
    // Owner `7` is not an admin in the static policy: the guild rule stays.
    let d = Arc::new(Decisions::default());
    let buttons = ProposalButtons::new(owners_policy(), d.clone());
    let mut p = dm_press(OWNER, ButtonAction::Approve);
    p.guild_id = Some(GUILD.into());
    p.channel_id = "thread-1".into();
    assert_eq!(
        buttons.handle(&p).await,
        ButtonResponse::Notice(NO_PERMISSION.into())
    );
    // The admin is accepted in the guild...
    p.user_id = ADMIN.into();
    assert!(matches!(
        buttons.handle(&p).await,
        ButtonResponse::UpdateCard { .. }
    ));
    // ...but not in a DM.
    p.guild_id = None;
    p.channel_id = DM.into();
    assert_eq!(
        buttons.handle(&p).await,
        ButtonResponse::Notice(NO_PERMISSION.into())
    );
}

/// Records card posts, edits and replies.
#[derive(Default)]
struct CardApi(Mutex<Vec<String>>);

impl CardApi {
    fn log(&self, s: String) {
        self.0.lock().unwrap().push(s);
    }
    fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait]
impl DiscordApi for CardApi {
    async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        c: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        self.log(format!("thread_from {c}"));
        Ok("t".into())
    }
    async fn create_thread(&self, c: &str, _: &str) -> Result<String, ChannelError> {
        self.log(format!("thread {c}"));
        Ok("t".into())
    }
    async fn send_message(&self, c: &str, text: &str) -> Result<(), ChannelError> {
        self.log(format!("send {c} {text}"));
        Ok(())
    }
    async fn reply(&self, c: &str, m: &str, text: &str) -> Result<(), ChannelError> {
        self.log(format!("reply {c} {m} {text}"));
        Ok(())
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn send_card(&self, c: &str, card: &ProposalCard) -> Result<String, ChannelError> {
        self.log(format!("card {c} {}", card.buttons.len()));
        Ok(CARD.into())
    }
    async fn edit_card(&self, c: &str, m: &str, card: &ProposalCard) -> Result<(), ChannelError> {
        self.log(format!("edit_card {c} {m} {}", card.buttons.len()));
        Ok(())
    }
}

#[tokio::test]
async fn dm_proposal_card_is_posted_in_the_dm() {
    let view = dm_view(ProposalStatus::Pending, None);
    assert_eq!(card_channel(&view.proposal), Some(DM));
    let api = CardApi::default();
    let msg = post_card(&api, &view).await.unwrap();
    assert_eq!(msg, CARD);
    assert_eq!(api.calls(), vec![format!("card {DM} 2")]);
}

#[tokio::test]
async fn dm_proposal_rejected_in_console_updates_the_dm_card_and_replies_there() {
    let view = dm_view(ProposalStatus::Rejected, Some("someone"));
    let api = CardApi::default();
    show_decision(&api, &view, DecidedVia::Console)
        .await
        .unwrap();
    let calls = api.calls();
    assert!(
        calls.contains(&format!("edit_card {DM} {CARD} 0")),
        "{calls:?}"
    );
    let reply = calls
        .iter()
        .find(|c| c.starts_with(&format!("reply {DM} ")) || c.starts_with(&format!("send {DM} ")))
        .unwrap_or_else(|| panic!("no reply in the DM: {calls:?}"));
    assert!(reply.contains("rejected"), "{reply}");
}

#[tokio::test]
async fn dm_proposal_expiry_replies_in_the_dm() {
    let view = dm_view(ProposalStatus::Expired, None);
    let api = CardApi::default();
    show_decision(&api, &view, DecidedVia::Expiry)
        .await
        .unwrap();
    let calls = api.calls();
    assert!(
        calls.contains(&format!("edit_card {DM} {CARD} 0")),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with(&format!("reply {DM} {CARD} ")) && c.contains("expired")),
        "{calls:?}"
    );
}
