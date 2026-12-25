//! Blind acceptance tests (security / tenant isolation) for
//! shared-discord-bot tasks 2.1-2.5: per-event tenant resolution on the
//! shared connection, slash-command state, direct-message workspace and
//! cross-tenant proposal buttons. Public API only.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agents_channel_discord::proposals::{ButtonAction, PROPOSAL_NOT_FOUND, custom_id};
use agents_channel_discord::{
    AccessLists, AccessPolicy, BackendError, Backends, ButtonPress, ButtonResponse,
    ConnectionState, Decided, DmResolution, GUILD_NOT_LINKED, IgnoreReason, Invoker, MessageEvent,
    ProposalDecisions, ProposalView, RouteOutcome, SharedConnection, StaticAgentDirectory,
    StaticResolver, StoreResolver, TenantResolver, TenantServices, TenantServicesFactory,
    TenantState,
};
use agents_core::channel::InboundRoute;
use agents_core::testing::agent_spec;
use agents_core::{TenantId, TenantRole};
use agents_store::Store;
use async_trait::async_trait;
use common::{FakeApi, Inbox, MemBindings, Recorder, author, id};

const CONSOLE: &str = "https://agents.example.test";
const G1: &str = "g1";
const G2: &str = "g2";
const C1: &str = "c1"; // channel in G1
const C2: &str = "c2"; // channel in G2

/// Routing spawns the handler (inbound-ingress-split D4): routes, then lets
/// the spawned tasks run before the test looks at the inboxes.
trait RouteSettled {
    async fn route_settled(
        &self,
        api: &dyn agents_channel_discord::DiscordApi,
        ev: MessageEvent,
    ) -> Result<RouteOutcome, agents_core::channel::ChannelError>;
}

impl RouteSettled for ConnectionState {
    async fn route_settled(
        &self,
        api: &dyn agents_channel_discord::DiscordApi,
        ev: MessageEvent,
    ) -> Result<RouteOutcome, agents_core::channel::ChannelError> {
        let out = self.route_message(api, ev).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        out
    }
}

fn ta() -> TenantId {
    TenantId::from_u128(0xA)
}
fn tb() -> TenantId {
    TenantId::from_u128(0xB)
}

/// Records every call, and fails `view` so that a delegated press is
/// distinguishable from a refused one.
#[derive(Default)]
struct RecDecisions(Mutex<Vec<String>>);

impl RecDecisions {
    fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait]
impl ProposalDecisions for RecDecisions {
    async fn view(&self, id: &str) -> Result<Option<ProposalView>, BackendError> {
        self.0.lock().unwrap().push(format!("view {id}"));
        Err(BackendError("marker: view reached".into()))
    }
    async fn decide(
        &self,
        id: &str,
        by: &str,
        action: ButtonAction,
    ) -> Result<Decided, BackendError> {
        self.0
            .lock()
            .unwrap()
            .push(format!("decide {id} {by} {}", action.as_str()));
        Ok(Decided::NotFound)
    }
}

/// One tenant's distinguishable fakes.
struct Fakes {
    inbox: Arc<Inbox>,
    bindings: Arc<MemBindings>,
    schedules: Arc<Recorder>,
    decisions: Arc<RecDecisions>,
    policy: Arc<AccessPolicy>,
    label: String,
}

impl Fakes {
    /// Owner `owner-<l>`, admin user `admin-<l>`, admin role `role-<l>`,
    /// agent `assistant` (default agent) bound to `bound`. `allowed` is the
    /// own-mode allow-list (which the shared bot must ignore).
    fn new(l: &str, bound: &[(&str, &str)], allowed: &[&str]) -> Self {
        let policy = AccessPolicy::new(&AccessLists {
            allowed_guilds: allowed.iter().map(|s| s.to_string()).collect(),
            admin_user_ids: vec![format!("admin-{l}"), format!("owner-{l}")],
            admin_role_ids: vec![format!("role-{l}")],
        })
        .with_owners([format!("owner-{l}")]);
        Self {
            inbox: Arc::new(Inbox::default()),
            bindings: MemBindings::with(bound),
            schedules: Arc::new(Recorder::default()),
            decisions: Arc::new(RecDecisions::default()),
            policy: Arc::new(policy),
            label: l.to_owned(),
        }
    }

    fn services(&self) -> TenantServices {
        let mut spec = agent_spec("assistant");
        spec.name = format!("assistant of {}", self.label);
        let dir = StaticAgentDirectory::from_specs([&spec]).with_default_agent(id("assistant"));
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
struct Factory {
    tenants: Mutex<HashMap<TenantId, Arc<Fakes>>>,
    built: Mutex<Vec<TenantId>>,
}

impl Factory {
    fn add(&self, t: TenantId, f: Fakes) -> Arc<Fakes> {
        let f = Arc::new(f);
        self.tenants.lock().unwrap().insert(t, f.clone());
        f
    }
    fn built(&self) -> Vec<TenantId> {
        self.built.lock().unwrap().clone()
    }
}

impl TenantServicesFactory for Factory {
    fn services(&self, tenant: TenantId) -> TenantServices {
        self.built.lock().unwrap().push(tenant);
        let f = self
            .tenants
            .lock()
            .unwrap()
            .get(&tenant)
            .cloned()
            .unwrap_or_else(|| panic!("factory asked for unknown tenant {tenant}"));
        f.services()
    }
}

fn guild_msg(guild: &str, channel: &str, user: &str, text: &str) -> MessageEvent {
    MessageEvent {
        guild_id: Some(guild.into()),
        channel_id: channel.into(),
        message_id: format!("m-{guild}-{channel}"),
        author: author(user),
        author_is_bot: false,
        mentions_bot: true,
        text: text.into(),
        attachments: vec![],
        placement: None,
    }
}

fn dm_msg(user: &str, text: &str) -> MessageEvent {
    MessageEvent {
        guild_id: None,
        channel_id: format!("dm-{user}"),
        message_id: "dm-m1".into(),
        author: author(user),
        author_is_bot: false,
        mentions_bot: false,
        text: text.into(),
        attachments: vec![],
        placement: None,
    }
}

fn press(guild: Option<&str>, user: &str, roles: &[&str], cid: String) -> ButtonPress {
    ButtonPress {
        guild_id: guild.map(Into::into),
        channel_id: "chan".into(),
        message_id: "card".into(),
        user_id: user.into(),
        role_ids: roles.iter().map(|r| r.to_string()).collect(),
        custom_id: cid,
    }
}

/// Two tenants A and B with the same agent id `assistant`. A claims G1, B
/// claims G2. Adversarial extras: B also has a (stale) binding for A's
/// channel C1 and B's own-mode allow-list contains G1; A's allow-list
/// contains G2.
struct World {
    resolver: Arc<StaticResolver>,
    factory: Arc<Factory>,
    a: Arc<Fakes>,
    b: Arc<Fakes>,
    conn: ConnectionState,
}

fn world() -> World {
    let resolver = Arc::new(
        StaticResolver::new()
            .with_guild(G1, ta())
            .with_guild(G2, tb())
            .with_dm("owner-a", DmResolution::Tenant(ta()))
            .with_dm("owner-b", DmResolution::Tenant(tb()))
            .with_dm("owner-ab", DmResolution::Ambiguous)
            .with_proposal("p-a", ta())
            .with_proposal("p-b", tb()),
    );
    let factory = Arc::new(Factory::default());
    let a = factory.add(ta(), Fakes::new("a", &[(C1, "assistant")], &[G2]));
    let b = factory.add(
        tb(),
        Fakes::new("b", &[(C2, "assistant"), (C1, "assistant")], &[G1]),
    );
    let conn = ConnectionState::Shared(SharedConnection::new(
        resolver.clone(),
        factory.clone(),
        CONSOLE,
    ));
    World {
        resolver,
        factory,
        a,
        b,
        conn,
    }
}

fn shared(conn: &ConnectionState) -> &SharedConnection {
    match conn {
        ConnectionState::Shared(s) => s,
        ConnectionState::Own(_) => unreachable!(),
    }
}

// ---------------------------------------------------------------- messages

#[tokio::test]
async fn same_agent_id_two_tenants_each_guild_goes_only_to_its_tenant() {
    let w = world();
    let api = FakeApi::default();

    let out = w
        .conn
        .route_settled(&api, guild_msg(G1, C1, "u1", "hello from g1"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(w.a.inbox.all().len(), 1);
    assert!(w.b.inbox.all().is_empty(), "G1 message leaked to B");
    assert_eq!(w.a.inbox.all()[0].text, "hello from g1");

    let out = w
        .conn
        .route_settled(&api, guild_msg(G2, C2, "u2", "hello from g2"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(w.a.inbox.all().len(), 1, "G2 message leaked to A");
    let b_msgs = w.b.inbox.all();
    assert_eq!(b_msgs.len(), 1);
    assert_eq!(b_msgs[0].text, "hello from g2");
    assert_eq!(b_msgs[0].route, InboundRoute::Bound);
}

#[tokio::test]
async fn message_in_other_tenants_channel_uses_resolved_tenant_not_channel_binding() {
    // B has a binding for C1, but C1 is in G1 (A's guild): A must serve it.
    let w = world();
    let api = FakeApi::default();
    w.conn
        .route_settled(&api, guild_msg(G1, C1, "u1", "x"))
        .await
        .unwrap();
    assert_eq!(w.a.inbox.all().len(), 1);
    assert!(w.b.inbox.all().is_empty());

    // A message in G2 on a channel only A has bound: B resolves, B has no
    // binding for it -> NotBound reply, A untouched.
    let api = FakeApi::default();
    let out = w
        .conn
        .route_settled(&api, guild_msg(G2, "c-only-a", "u1", "x"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::NotBound);
    assert_eq!(w.a.inbox.all().len(), 1);
    assert!(w.b.inbox.all().is_empty());
}

#[tokio::test]
async fn own_mode_allow_lists_are_ignored_on_shared_connection() {
    // A's own-mode allow-list contains G2; after G2 is unclaimed, the
    // shared connection must not fall back to A.
    let w = world();
    w.resolver.set_guild(G2, None);
    let api = FakeApi::default();
    let out = w
        .conn
        .route_settled(&api, guild_msg(G2, C2, "u", "x"))
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotLinked(G2.into()))
    );
    assert!(w.a.inbox.all().is_empty() && w.b.inbox.all().is_empty());
    assert!(
        api.calls().is_empty(),
        "no reply/reaction: {:?}",
        api.calls()
    );
}

#[tokio::test]
async fn unclaimed_guild_mention_is_ignored_silently() {
    let w = world();
    let api = FakeApi::default();
    let out = w
        .conn
        .route_settled(&api, guild_msg("g-unclaimed", C1, "u", "hi bot"))
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotLinked("g-unclaimed".into()))
    );
    assert!(w.a.inbox.all().is_empty());
    assert!(w.b.inbox.all().is_empty());
    assert!(
        api.calls().is_empty(),
        "no reply, reaction or typing: {:?}",
        api.calls()
    );
    assert!(api.sent().is_empty());
    assert!(w.factory.built().is_empty(), "no tenant state built");
}

#[tokio::test]
async fn bot_authors_are_ignored_before_any_resolution() {
    let w = world();
    let api = FakeApi::default();
    let mut ev = guild_msg(G1, C1, "bot", "x");
    ev.author_is_bot = true;
    let out = w.conn.route_settled(&api, ev).await.unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::FromBot));
    let mut ev = dm_msg("owner-ab", "x");
    ev.author_is_bot = true;
    let out = w.conn.route_settled(&api, ev).await.unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::FromBot));
    assert!(api.calls().is_empty());
}

#[tokio::test]
async fn guild_reassigned_goes_to_new_tenant_even_with_warm_cache() {
    let w = world();
    let api = FakeApi::default();
    // Warm A's cached state.
    w.conn
        .route_settled(&api, guild_msg(G1, C1, "u", "before"))
        .await
        .unwrap();
    assert_eq!(w.a.inbox.all().len(), 1);
    let stale_a = shared(&w.conn).cache().get(ta());

    // Release by A, reclaim by B (no cache invalidation).
    w.resolver.set_guild(G1, None);
    w.resolver.set_guild(G1, Some(tb()));

    let out = w
        .conn
        .route_settled(&api, guild_msg(G1, C1, "u", "after"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(
        w.a.inbox.all().len(),
        1,
        "stale cache routed reclaimed G1 to A"
    );
    assert_eq!(w.b.inbox.all().len(), 1);
    assert_eq!(w.b.inbox.all()[0].text, "after");

    // Defense in depth: even A's stale cached state, if handed the event
    // directly, refuses G1 (live claim check, not a snapshot).
    let out = stale_a
        .router()
        .route(
            &api,
            &agents_channel_discord::SpawnHandoff(stale_a.handler().clone()),
            guild_msg(G1, C1, "u", "direct"),
        )
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotAllowed(G1.into()))
    );
    assert_eq!(w.a.inbox.all().len(), 1);
    // And its commands refuse G1 as well.
    let reply = stale_a
        .commands()
        .bind(
            &Invoker {
                guild_id: G1.into(),
                user_id: "admin-a".into(),
                role_ids: vec![],
            },
            C1,
            "assistant",
        )
        .await;
    assert!(
        !reply.starts_with("Bound") && !reply.starts_with("This channel is already"),
        "{reply}"
    );
    assert!(
        w.a.bindings.writes().is_empty(),
        "A wrote a binding in B's guild"
    );
}

#[tokio::test]
async fn guild_reassigned_after_invalidate_and_clear() {
    let w = world();
    let api = FakeApi::default();
    w.conn
        .route_settled(&api, guild_msg(G1, C1, "u", "1"))
        .await
        .unwrap();
    w.resolver.set_guild(G1, Some(tb()));
    shared(&w.conn).cache().invalidate(ta());
    w.conn
        .route_settled(&api, guild_msg(G1, C1, "u", "2"))
        .await
        .unwrap();
    w.resolver.set_guild(G1, Some(ta()));
    shared(&w.conn).cache().clear();
    assert!(shared(&w.conn).cache().is_empty());
    w.conn
        .route_settled(&api, guild_msg(G1, C1, "u", "3"))
        .await
        .unwrap();
    let a: Vec<_> = w.a.inbox.all().into_iter().map(|m| m.text).collect();
    let b: Vec<_> = w.b.inbox.all().into_iter().map(|m| m.text).collect();
    assert_eq!(a, vec!["1", "3"]);
    assert_eq!(b, vec!["2"]);
}

// ------------------------------------------------- store-backed resolution

async fn store_world() -> (
    Store,
    TenantId,
    TenantId,
    Arc<Factory>,
    Arc<Fakes>,
    Arc<Fakes>,
    ConnectionState,
) {
    let store = Store::open_in_memory().await.unwrap();
    let a = store
        .operator()
        .create_tenant("A", "owner-a")
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .create_tenant("B", "owner-b")
        .await
        .unwrap()
        .id;
    store
        .tenant(a)
        .claim_guild(G1, "G1", "owner-a", 100, 20)
        .await
        .unwrap();
    store
        .tenant(b)
        .claim_guild(G2, "G2", "owner-b", 100, 20)
        .await
        .unwrap();
    let factory = Arc::new(Factory::default());
    let fa = factory.add(a, Fakes::new("a", &[(C1, "assistant")], &[]));
    let fb = factory.add(
        b,
        Fakes::new("b", &[(C2, "assistant"), (C1, "assistant")], &[]),
    );
    let resolver: Arc<dyn TenantResolver> = Arc::new(StoreResolver::new(store.operator()));
    let conn = ConnectionState::Shared(SharedConnection::new(resolver, factory.clone(), CONSOLE));
    (store, a, b, factory, fa, fb, conn)
}

#[tokio::test]
async fn suspended_tenants_guild_is_ignored_others_unaffected() {
    let (store, a, _b, _f, fa, fb, conn) = store_world().await;
    let api = FakeApi::default();
    // Warm A's state first so a cached state exists.
    conn.route_settled(&api, guild_msg(G1, C1, "u", "pre"))
        .await
        .unwrap();
    assert_eq!(fa.inbox.all().len(), 1);

    store.operator().suspend(a).await.unwrap();
    let api = FakeApi::default();
    let out = conn
        .route_settled(&api, guild_msg(G1, C1, "u", "while suspended"))
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotLinked(G1.into()))
    );
    assert_eq!(fa.inbox.all().len(), 1, "suspended tenant ran");
    assert!(api.calls().is_empty(), "{:?}", api.calls());
    // Suspended owner's DM: no candidate, silent.
    let out = conn
        .route_settled(&api, dm_msg("owner-a", "dm"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Ignored(_)), "{out:?}");
    assert_eq!(fa.inbox.all().len(), 1);
    assert!(api.calls().is_empty(), "{:?}", api.calls());
    // Slash commands in the suspended guild: not linked.
    assert_eq!(
        conn.guild_command_state(G1).await.err().as_deref(),
        Some(GUILD_NOT_LINKED)
    );

    // Other tenant still works.
    let out = conn
        .route_settled(&api, guild_msg(G2, C2, "u", "b ok"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(fb.inbox.all().len(), 1);
}

#[tokio::test]
async fn store_release_and_reclaim_switches_tenant_without_invalidation() {
    let (store, a, b, _f, fa, fb, conn) = store_world().await;
    let api = FakeApi::default();
    conn.route_settled(&api, guild_msg(G1, C1, "u", "1"))
        .await
        .unwrap();
    assert!(store.tenant(a).release_guild(G1).await.unwrap());
    let out = conn
        .route_settled(&api, guild_msg(G1, C1, "u", "released"))
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotLinked(G1.into()))
    );
    store
        .tenant(b)
        .claim_guild(G1, "G1", "owner-b", 100, 20)
        .await
        .unwrap();
    conn.route_settled(&api, guild_msg(G1, C1, "u", "2"))
        .await
        .unwrap();
    let ta_: Vec<_> = fa.inbox.all().into_iter().map(|m| m.text).collect();
    let tb_: Vec<_> = fb.inbox.all().into_iter().map(|m| m.text).collect();
    assert_eq!(ta_, vec!["1"]);
    assert_eq!(tb_, vec!["2"]);
    match conn.guild_command_state(G1).await {
        Ok(s) => assert_eq!(s.tenant(), Some(b)),
        Err(e) => panic!("{e}"),
    }
}

#[tokio::test]
async fn store_dm_admin_only_user_gets_nothing() {
    let (store, a, _b, _f, fa, fb, conn) = store_world().await;
    store
        .tenant(a)
        .add_member("admin-a", TenantRole::Admin)
        .await
        .unwrap();
    let api = FakeApi::default();
    let out = conn
        .route_settled(&api, dm_msg("admin-a", "hi"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Ignored(_)), "{out:?}");
    assert!(api.calls().is_empty(), "{:?}", api.calls());
    assert!(fa.inbox.all().is_empty() && fb.inbox.all().is_empty());
    assert_eq!(
        conn.dm_command_state("admin-a").await.err().as_deref(),
        Some(agents_channel_discord::commands::NOT_OWNER)
    );
}

#[tokio::test]
async fn store_dm_two_candidates_selection_and_stale_selection() {
    let (store, a, b, _f, fa, fb, conn) = store_world().await;
    // owner-a also becomes owner of B.
    store
        .tenant(b)
        .add_member("owner-a", TenantRole::Owner)
        .await
        .unwrap();
    // B's fakes must treat owner-a as owner too for the router's own check:
    // we re-register B with owner-a among owners.
    let fb2 = {
        let mut f = Fakes::new("b", &[], &[]);
        f.policy = Arc::new(
            AccessPolicy::new(&AccessLists::default()).with_owners(["owner-b", "owner-a"]),
        );
        f.inbox = fb.inbox.clone();
        f
    };
    _f.add(b, fb2);
    shared(&conn).cache().clear();

    // Ambiguous: reply with console link, nothing runs.
    let api = FakeApi::default();
    let out = conn
        .route_settled(&api, dm_msg("owner-a", "which?"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::DmWorkspaceNotChosen);
    let calls = api.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].starts_with("reply dm-owner-a "), "{calls:?}");
    assert!(
        calls[0].contains(&format!("{CONSOLE}/console")),
        "{calls:?}"
    );
    assert!(fa.inbox.all().is_empty() && fb.inbox.all().is_empty());
    match conn.dm_command_state("owner-a").await {
        Err(e) => assert!(e.contains(&format!("{CONSOLE}/console")), "{e}"),
        Ok(_) => panic!("/new must not resolve while ambiguous"),
    }

    // Chosen B.
    store.tenant(b).set_dm_workspace("owner-a").await.unwrap();
    let api = FakeApi::default();
    let out = conn
        .route_settled(&api, dm_msg("owner-a", "to b"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert!(fa.inbox.all().is_empty());
    assert_eq!(fb.inbox.all().len(), 1);
    assert_eq!(fb.inbox.all()[0].route, InboundRoute::OwnerDirect);
    match conn.dm_command_state("owner-a").await {
        Ok(s) => assert_eq!(s.tenant(), Some(b)),
        Err(e) => panic!("{e}"),
    }

    // Add a third shared tenant C owned by owner-a so that suspending B
    // leaves two candidates and a stale selection -> Ambiguous.
    let c = store
        .operator()
        .create_tenant("C", "owner-a")
        .await
        .unwrap()
        .id;
    _f.add(c, Fakes::new("c", &[], &[]));
    store.operator().suspend(b).await.unwrap();
    let api = FakeApi::default();
    let out = conn
        .route_settled(&api, dm_msg("owner-a", "stale"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::DmWorkspaceNotChosen);
    assert_eq!(fb.inbox.all().len(), 1, "suspended selected tenant ran");
    assert!(fa.inbox.all().is_empty());
    let _ = a;
}

// ----------------------------------------------------- direct messages (static)

#[tokio::test]
async fn dm_single_candidate_goes_to_that_tenant_only() {
    let w = world();
    let api = FakeApi::default();
    let out = w
        .conn
        .route_settled(&api, dm_msg("owner-a", "dm to a"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(w.a.inbox.all().len(), 1);
    assert_eq!(w.a.inbox.all()[0].route, InboundRoute::OwnerDirect);
    assert!(w.b.inbox.all().is_empty());
}

#[tokio::test]
async fn dm_ambiguous_replies_with_console_link_and_runs_nothing() {
    let w = world();
    let api = FakeApi::default();
    let out = w
        .conn
        .route_settled(&api, dm_msg("owner-ab", "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::DmWorkspaceNotChosen);
    let calls = api.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        calls[0].contains("https://agents.example.test/console"),
        "{calls:?}"
    );
    assert!(w.a.inbox.all().is_empty() && w.b.inbox.all().is_empty());
    assert!(w.factory.built().is_empty());
}

#[tokio::test]
async fn dm_none_is_silent() {
    let w = world();
    let api = FakeApi::default();
    let out = w
        .conn
        .route_settled(&api, dm_msg("stranger", "hi"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Ignored(_)), "{out:?}");
    assert!(api.calls().is_empty(), "{:?}", api.calls());
    assert!(api.sent().is_empty());
    assert!(w.a.inbox.all().is_empty() && w.b.inbox.all().is_empty());
}

#[tokio::test]
async fn dm_resolver_mistake_still_blocked_by_tenant_owner_check() {
    // Defense in depth: if the resolver handed admin-a's DM to A, A's own
    // owner check still refuses it without reply or reaction.
    let w = world();
    w.resolver.set_dm("admin-a", DmResolution::Tenant(ta()));
    let api = FakeApi::default();
    let out = w
        .conn
        .route_settled(&api, dm_msg("admin-a", "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::DirectMessage));
    assert!(api.calls().is_empty(), "{:?}", api.calls());
    assert!(w.a.inbox.all().is_empty());
}

#[tokio::test]
async fn dm_new_command_state() {
    let w = world();
    match w.conn.dm_command_state("owner-b").await {
        Ok(s) => {
            assert_eq!(s.tenant(), Some(tb()));
            assert!(s.commands().authorize_owner("owner-b").await.is_ok());
            assert!(s.commands().authorize_owner("owner-a").await.is_err());
        }
        Err(e) => panic!("{e}"),
    }
    assert!(w.conn.dm_command_state("stranger").await.is_err());
    let amb = w.conn.dm_command_state("owner-ab").await.err().unwrap();
    assert!(amb.contains(&format!("{CONSOLE}/console")), "{amb}");
}

// ---------------------------------------------------------- slash commands

#[tokio::test]
async fn guild_command_state_unclaimed_is_not_linked() {
    let w = world();
    let err = w.conn.guild_command_state("g-unclaimed").await.err();
    assert_eq!(err.as_deref(), Some(GUILD_NOT_LINKED));
    assert!(GUILD_NOT_LINKED.to_lowercase().contains("isn't linked"));
    assert!(w.factory.built().is_empty());
}

#[tokio::test]
async fn guild_command_state_returns_claiming_tenant() {
    let w = world();
    let s: Arc<TenantState> = w.conn.guild_command_state(G1).await.unwrap();
    assert_eq!(s.tenant(), Some(ta()));
    let s = w.conn.guild_command_state(G2).await.unwrap();
    assert_eq!(s.tenant(), Some(tb()));
}

#[tokio::test]
async fn other_tenants_owner_cannot_run_admin_commands_in_my_guild() {
    let w = world();
    let s = w.conn.guild_command_state(G1).await.unwrap();
    let b_owner = Invoker {
        guild_id: G1.into(),
        user_id: "owner-b".into(),
        role_ids: vec!["role-b".into()],
    };
    let reply = s.commands().bind(&b_owner, "c-new", "assistant").await;
    assert_eq!(reply, agents_channel_discord::commands::NOT_ADMIN);
    let reply = s.commands().unbind(&b_owner, C1).await;
    assert_eq!(reply, agents_channel_discord::commands::NOT_ADMIN);
    let reply = s
        .commands()
        .schedule(&b_owner, C1, agents_channel_discord::ScheduleCommand::List)
        .await;
    assert_eq!(reply, agents_channel_discord::commands::NOT_ADMIN);
    assert!(w.a.bindings.writes().is_empty());
    assert!(w.b.bindings.writes().is_empty());
    assert!(w.a.schedules.calls().is_empty() && w.b.schedules.calls().is_empty());

    // A's admin (and A's admin role) can, and only A's bindings change.
    let a_admin = Invoker {
        guild_id: G1.into(),
        user_id: "someone".into(),
        role_ids: vec!["role-a".into()],
    };
    let reply = s.commands().bind(&a_admin, "c-new", "assistant").await;
    assert!(reply.starts_with("Bound"), "{reply}");
    assert_eq!(w.a.bindings.writes().len(), 1);
    assert!(w.b.bindings.writes().is_empty());
}

#[tokio::test]
async fn tenant_state_commands_refuse_a_guild_of_another_tenant() {
    // A's state, given an invoker in G2 (B's guild), must refuse even for
    // A's admin.
    let w = world();
    let s = w.conn.guild_command_state(G1).await.unwrap();
    let inv = Invoker {
        guild_id: G2.into(),
        user_id: "admin-a".into(),
        role_ids: vec![],
    };
    let reply = s.commands().bind(&inv, C2, "assistant").await;
    assert_eq!(reply, agents_channel_discord::commands::GUILD_NOT_ALLOWED);
    assert!(w.a.bindings.writes().is_empty());
}

// ----------------------------------------------------------------- buttons

fn approve(p: &str) -> String {
    custom_id(p, ButtonAction::Approve)
}

#[tokio::test]
async fn cross_tenant_button_in_guild_reports_not_found() {
    let w = world();
    // A's proposal pressed in B's guild by B's admin.
    let r = w
        .conn
        .handle_button(&press(Some(G2), "admin-b", &[], approve("p-a")))
        .await;
    assert_eq!(r, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    // ...and by A's admin (who is not B's admin) in B's guild.
    let r = w
        .conn
        .handle_button(&press(Some(G2), "admin-a", &["role-a"], approve("p-a")))
        .await;
    assert_eq!(r, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    let r = w
        .conn
        .handle_button(&press(
            Some(G2),
            "admin-b",
            &[],
            custom_id("p-a", ButtonAction::Reject),
        ))
        .await;
    assert_eq!(r, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    assert!(
        w.a.decisions.calls().is_empty(),
        "{:?}",
        w.a.decisions.calls()
    );
    assert!(
        w.b.decisions.calls().is_empty(),
        "{:?}",
        w.b.decisions.calls()
    );
}

#[tokio::test]
async fn cross_tenant_button_in_dm_reports_not_found() {
    let w = world();
    let r = w
        .conn
        .handle_button(&press(None, "owner-b", &[], approve("p-a")))
        .await;
    assert_eq!(r, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    assert!(w.a.decisions.calls().is_empty());
    assert!(w.b.decisions.calls().is_empty());
}

#[tokio::test]
async fn unknown_proposal_reports_not_found_without_backend_call() {
    let w = world();
    for p in ["p-unknown", "00000000-0000-4000-8000-000000000000"] {
        let r = w
            .conn
            .handle_button(&press(Some(G1), "admin-a", &[], approve(p)))
            .await;
        assert_eq!(r, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()), "{p}");
    }
    let r = w
        .conn
        .handle_button(&press(None, "owner-a", &[], approve("p-unknown")))
        .await;
    assert_eq!(r, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    assert!(w.a.decisions.calls().is_empty());
    assert!(w.b.decisions.calls().is_empty());
}

#[tokio::test]
async fn matching_tenant_button_delegated_to_that_tenant_only() {
    let w = world();
    let r = w
        .conn
        .handle_button(&press(Some(G1), "admin-a", &[], approve("p-a")))
        .await;
    // Our fake view fails with a marker -> backend-failure notice, proving
    // delegation reached A's decisions.
    assert!(
        matches!(r, ButtonResponse::Notice(ref n) if n != PROPOSAL_NOT_FOUND),
        "{r:?}"
    );
    assert_eq!(w.a.decisions.calls(), vec!["view p-a"]);
    assert!(w.b.decisions.calls().is_empty());

    let r = w
        .conn
        .handle_button(&press(None, "owner-b", &[], approve("p-b")))
        .await;
    assert!(
        matches!(r, ButtonResponse::Notice(ref n) if n != PROPOSAL_NOT_FOUND),
        "{r:?}"
    );
    assert_eq!(w.b.decisions.calls(), vec!["view p-b"]);
    assert_eq!(w.a.decisions.calls().len(), 1);
}

#[tokio::test]
async fn matching_tenant_button_still_requires_that_tenants_admin() {
    let w = world();
    // B's owner presses A's proposal in A's guild: tenant matches, but B's
    // owner is not A's admin.
    let r = w
        .conn
        .handle_button(&press(Some(G1), "owner-b", &["role-b"], approve("p-a")))
        .await;
    assert!(
        matches!(r, ButtonResponse::Notice(ref n) if n == agents_channel_discord::proposals::NO_PERMISSION),
        "{r:?}"
    );
    assert!(w.a.decisions.calls().is_empty());
    // Admin-only of A in DM (resolver says None) -> ignored.
    let r = w
        .conn
        .handle_button(&press(None, "admin-a", &[], approve("p-a")))
        .await;
    assert_eq!(r, ButtonResponse::Ignore);
    assert!(w.a.decisions.calls().is_empty());
}

#[tokio::test]
async fn button_in_unclaimed_guild_or_non_proposal_is_ignored() {
    let w = world();
    let r = w
        .conn
        .handle_button(&press(Some("g-unclaimed"), "admin-a", &[], approve("p-a")))
        .await;
    assert_eq!(r, ButtonResponse::Ignore);
    let r = w
        .conn
        .handle_button(&press(
            Some(G1),
            "admin-a",
            &[],
            "something-else:p-a".into(),
        ))
        .await;
    assert_eq!(r, ButtonResponse::Ignore);
    // Ambiguous DM press: asked to choose, nothing decided.
    let r = w
        .conn
        .handle_button(&press(None, "owner-ab", &[], approve("p-a")))
        .await;
    assert!(
        matches!(r, ButtonResponse::Notice(ref n) if n.contains("/console")),
        "{r:?}"
    );
    assert!(w.a.decisions.calls().is_empty() && w.b.decisions.calls().is_empty());
}

#[tokio::test]
async fn button_after_guild_reassignment_uses_new_owner() {
    let w = world();
    // Warm A's state, then reassign G1 to B. A's proposal pressed in G1 by
    // A's admin must now be refused.
    let _ = w
        .conn
        .handle_button(&press(Some(G1), "admin-a", &[], approve("p-a")))
        .await;
    assert_eq!(w.a.decisions.calls().len(), 1);
    w.resolver.set_guild(G1, Some(tb()));
    let r = w
        .conn
        .handle_button(&press(Some(G1), "admin-a", &[], approve("p-a")))
        .await;
    assert_eq!(r, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    assert_eq!(w.a.decisions.calls().len(), 1);
    assert!(w.b.decisions.calls().is_empty());
}

// ------------------------------------------------------------- own mode

#[tokio::test]
async fn own_mode_basic_message_unchanged() {
    let f = Fakes::new("a", &[(C1, "assistant")], &[G1]);
    let state = Arc::new(TenantState::new(Some(ta()), f.services(), None));
    let conn = ConnectionState::Own(state);
    let api = FakeApi::default();
    let out = conn
        .route_settled(&api, guild_msg(G1, C1, "u", "own hi"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(f.inbox.all().len(), 1);
    // Own mode keeps using its allow-list.
    let out = conn
        .route_settled(&api, guild_msg(G2, C1, "u", "x"))
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotAllowed(G2.into()))
    );
    // Guild commands always answer with the one tenant.
    assert_eq!(
        conn.guild_command_state("anything").await.unwrap().tenant(),
        Some(ta())
    );
    // Own-mode DM from its owner.
    let out = conn
        .route_settled(&api, dm_msg("owner-a", "dm"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(conn.label(), ta().to_string());
}
