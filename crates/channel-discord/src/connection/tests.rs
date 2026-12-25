//! Shared-connection routing (shared-discord-bot tasks 2.2–2.5) with fakes:
//! a [`StaticResolver`], per-tenant static access / bindings / agents, an
//! inbox per tenant and a recording [`FakeApi`].

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use agents_core::AgentId;
use agents_core::channel::{InboundMessage, InboundRoute};
use agents_core::testing::agent_spec;

use super::*;
use crate::access::{AccessLists, AccessPolicy};
use crate::backend::StaticAgentDirectory;
use crate::commands::tests::{MemBindings, Recorder};
use crate::commands::{Backends, NOT_ADMIN};
use crate::inbound::PlacementV1;
use crate::proposals::{ButtonAction, Decided, ProposalDecisions, ProposalView, custom_id};
use crate::resolver::StaticResolver;
use crate::router::tests::log_capture::Capture;
use crate::router::tests::{FakeApi, payload};

const G1: &str = "1001";
const G2: &str = "1002";
const UNCLAIMED: &str = "1003";
/// Each tenant binds its own channel to its own `assistant`.
const C1: &str = "c1";
const C2: &str = "c2";
const DM: &str = "dm-1";
const CONSOLE: &str = "https://agents.example.test";

#[derive(Default)]
struct Inbox(Mutex<Vec<InboundMessage>>);

#[async_trait]
impl InboundHandler for Inbox {
    async fn handle(&self, msg: InboundMessage) {
        self.0.lock().unwrap().push(msg);
    }
}

impl Inbox {
    /// The messages handed to this tenant so far. Routing spawns the
    /// handler, so the spawned tasks get to run first.
    async fn taken(&self) -> Vec<InboundMessage> {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

/// Records every proposal lookup and decision; knows no proposal.
#[derive(Default)]
struct SpyDecisions(Mutex<Vec<String>>);

#[async_trait]
impl ProposalDecisions for SpyDecisions {
    async fn view(&self, id: &str) -> Result<Option<ProposalView>, BackendError> {
        self.0.lock().unwrap().push(format!("view {id}"));
        Ok(None)
    }
    async fn decide(
        &self,
        id: &str,
        _: &str,
        action: ButtonAction,
    ) -> Result<Decided, BackendError> {
        self.0
            .lock()
            .unwrap()
            .push(format!("{} {id}", action.as_str()));
        Ok(Decided::NotFound)
    }
}

impl SpyDecisions {
    fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// One tenant's fakes: admin `admin-<x>`, owner `owner-<x>`, `assistant`
/// bound to `channel`, default agent `assistant`.
struct Tenant {
    id: TenantId,
    inbox: Arc<Inbox>,
    bindings: Arc<MemBindings>,
    decisions: Arc<SpyDecisions>,
    services: TenantServices,
}

fn tenant(name: &str, channel: &str) -> Tenant {
    let inbox = Arc::new(Inbox::default());
    let bindings = Arc::new(MemBindings::with(&[(channel, "assistant")]));
    let decisions = Arc::new(SpyDecisions::default());
    let access = AccessPolicy::new(&AccessLists {
        // Ignored on the shared connection (claims decide), so deliberately
        // permissive here: it must not let another guild through.
        allowed_guilds: vec![G1.into(), G2.into(), UNCLAIMED.into()],
        admin_user_ids: vec![format!("admin-{name}")],
        admin_role_ids: vec![],
    })
    .with_owners([format!("owner-{name}"), "shared-owner".to_owned()]);
    let agents = StaticAgentDirectory::from_specs(&[agent_spec("assistant")])
        .with_default_agent(AgentId::new("assistant").unwrap());
    let services = TenantServices {
        access: Arc::new(access),
        backends: Backends {
            bindings: bindings.clone(),
            agents: Arc::new(agents),
            schedules: Arc::new(Recorder::default()),
        },
        handler: inbox.clone(),
        proposals: decisions.clone(),
    };
    Tenant {
        id: TenantId::random(),
        inbox,
        bindings,
        decisions,
        services,
    }
}

#[derive(Default)]
struct Factory {
    services: Mutex<HashMap<TenantId, TenantServices>>,
    built: AtomicUsize,
}

impl TenantServicesFactory for Factory {
    fn services(&self, tenant: TenantId) -> TenantServices {
        self.built.fetch_add(1, Ordering::SeqCst);
        self.services
            .lock()
            .unwrap()
            .get(&tenant)
            .cloned()
            .expect("services of a known tenant")
    }
}

struct World {
    a: Tenant,
    b: Tenant,
    resolver: Arc<StaticResolver>,
    factory: Arc<Factory>,
    conn: ConnectionState,
}

/// Tenant A claimed G1, tenant B claimed G2; UNCLAIMED is nobody's.
fn world() -> World {
    let a = tenant("a", C1);
    let b = tenant("b", C2);
    let resolver = Arc::new(
        StaticResolver::new()
            .with_guild(G1, a.id)
            .with_guild(G2, b.id),
    );
    let factory = Arc::new(Factory::default());
    {
        let mut s = factory.services.lock().unwrap();
        s.insert(a.id, a.services.clone());
        s.insert(b.id, b.services.clone());
    }
    let conn = ConnectionState::Shared(SharedConnection::new(
        resolver.clone(),
        factory.clone(),
        CONSOLE,
    ));
    World {
        a,
        b,
        resolver,
        factory,
        conn,
    }
}

/// A saved mention in a main channel (inbound-ingress-split: routing is
/// driven by the queue payload).
fn mention(guild: &str, channel: &str, text: &str) -> MessageEvent {
    let mut msg = payload(Some(guild), channel, true, text);
    msg.placement = PlacementV1::Main;
    msg.into()
}

/// A saved direct message.
fn dm(author: &str, text: &str) -> MessageEvent {
    let mut msg = payload(None, DM, false, text);
    msg.author_id = author.into();
    msg.placement = PlacementV1::Main;
    msg.into()
}

fn calls(api: &FakeApi) -> Vec<String> {
    api.calls.lock().unwrap().clone()
}

/// Installs a capturing subscriber for the test's thread. Tests that reach
/// a log call another test captures install one too: `tracing` caches a
/// call site's interest when it is first hit, and a first hit on a thread
/// without any subscriber would disable it for the capturing test.
fn capture() -> (Capture, tracing::subscriber::DefaultGuard) {
    let logs = Capture::default();
    agents_core::testing::ensure_log_capture();
    let guard = tracing::subscriber::set_default(logs.clone());
    (logs, guard)
}

fn shared(conn: &ConnectionState) -> &SharedConnection {
    match conn {
        ConnectionState::Shared(s) => s,
        ConnectionState::Own(_) => panic!("not shared"),
    }
}

// ----- 2.2 cache and own mode ---------------------------------------------

#[tokio::test]
async fn cache_builds_each_tenant_once_until_invalidated() {
    let w = world();
    let cache = shared(&w.conn).cache();
    let first = cache.get(w.a.id);
    let again = cache.get(w.a.id);
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(first.tenant(), Some(w.a.id));
    assert_eq!(w.factory.built.load(Ordering::SeqCst), 1);
    cache.get(w.b.id);
    assert_eq!(cache.len(), 2);

    cache.invalidate(w.a.id);
    assert_eq!(cache.len(), 1);
    let rebuilt = cache.get(w.a.id);
    assert!(!Arc::ptr_eq(&first, &rebuilt));
    assert_eq!(w.factory.built.load(Ordering::SeqCst), 3);

    cache.clear();
    assert!(cache.is_empty());
}

#[tokio::test]
async fn own_connection_hands_everything_to_its_one_tenant() {
    let a = tenant("a", C1);
    let state = Arc::new(TenantState::new(Some(a.id), a.services.clone(), None));
    let conn = ConnectionState::Own(state.clone());
    assert_eq!(conn.label(), a.id.to_string());
    // Commands resolve to the tenant whatever the guild; its own guild
    // check still applies.
    let got = conn.guild_command_state("anything").await.unwrap();
    assert!(Arc::ptr_eq(&got, &state));
    assert!(Arc::ptr_eq(
        &conn.dm_command_state("whoever").await.unwrap(),
        &state
    ));
    let api = FakeApi::default();
    let out = conn
        .route_message(&api, mention(G1, C1, "hello"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(a.inbox.taken().await.len(), 1);
}

// ----- 2.3 messages ---------------------------------------------------------

/// discord-shared-bot「兩個租戶共用 bot」.
#[tokio::test]
async fn two_tenants_share_the_bot_each_guild_goes_to_its_claimant() {
    let w = world();
    let api = FakeApi::default();
    let out = w
        .conn
        .route_message(&api, mention(G1, C1, "from g1"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    let out = w
        .conn
        .route_message(&api, mention(G2, C2, "from g2"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");

    let a: Vec<String> =
        w.a.inbox
            .taken()
            .await
            .into_iter()
            .map(|m| m.text)
            .collect();
    let b: Vec<String> =
        w.b.inbox
            .taken()
            .await
            .into_iter()
            .map(|m| m.text)
            .collect();
    assert_eq!(a, ["from g1"]);
    assert_eq!(b, ["from g2"]);
}

/// A channel bound in tenant B is not a binding of tenant A: a mention of
/// it in A's guild is A's (unbound) channel, never B's agent.
#[tokio::test]
async fn bindings_of_another_tenant_are_never_used() {
    let w = world();
    let api = FakeApi::default();
    let out = w
        .conn
        .route_message(&api, mention(G1, C2, "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::NotBound);
    assert!(w.a.inbox.taken().await.is_empty());
    assert!(w.b.inbox.taken().await.is_empty());
}

/// discord-shared-bot「未認領的 guild」.
#[tokio::test(flavor = "current_thread")]
async fn unclaimed_guild_is_ignored_and_logged() {
    let (logs, _guard) = capture();
    let w = world();
    let api = FakeApi::default();
    let out = w
        .conn
        .route_message(&api, mention(UNCLAIMED, C1, "hello"))
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotLinked(UNCLAIMED.into()))
    );
    assert!(calls(&api).is_empty(), "no reply or reaction");
    assert!(w.a.inbox.taken().await.is_empty() && w.b.inbox.taken().await.is_empty());
    assert_eq!(w.factory.built.load(Ordering::SeqCst), 0);
    let lines = logs.lines();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("WARN") && l.contains(&format!("guild_id={UNCLAIMED}"))),
        "{lines:?}"
    );
}

/// discord-shared-bot「停權租戶的 guild」: the resolver drops a suspended
/// claimant (store-level filter tested in `tests/shared_resolver.rs`);
/// other tenants' guilds keep working.
#[tokio::test(flavor = "current_thread")]
async fn suspended_tenants_guild_is_ignored_others_keep_working() {
    let _logs = capture();
    let w = world();
    // Cached before the suspension: must not matter.
    shared(&w.conn).cache().get(w.a.id);
    w.resolver.set_guild(G1, None);
    let api = FakeApi::default();
    let out = w
        .conn
        .route_message(&api, mention(G1, C1, "hello"))
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotLinked(G1.into()))
    );
    assert!(calls(&api).is_empty());
    assert!(w.a.inbox.taken().await.is_empty());

    let out = w
        .conn
        .route_message(&api, mention(G2, C2, "still here"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(w.b.inbox.taken().await.len(), 1);
}

#[tokio::test]
async fn bot_authors_are_ignored_before_any_lookup() {
    let w = world();
    let api = FakeApi::default();
    let mut ev = mention(G1, C1, "hi");
    ev.author_is_bot = true;
    let out = w.conn.route_message(&api, ev).await.unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::FromBot));
    assert_eq!(w.factory.built.load(Ordering::SeqCst), 0);
}

/// A tenant state used for a guild claimed by someone else (it can only
/// happen through a bug): its guild check is the claim, so it refuses.
#[tokio::test(flavor = "current_thread")]
async fn tenant_state_on_shared_connection_only_serves_its_own_claims() {
    let _logs = capture();
    let w = world();
    let a = shared(&w.conn).cache().get(w.a.id);
    let api = FakeApi::default();
    let out = a
        .router()
        .route(
            &api,
            &SpawnHandoff(a.handler().clone()),
            mention(G2, C1, "hi"),
        )
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotAllowed(G2.into()))
    );
    assert!(w.a.inbox.taken().await.is_empty());
}

/// discord-direct-messages「只擁有一個 shared 租戶」.
#[tokio::test]
async fn owner_of_one_shared_tenant_is_served_by_it() {
    let w = world();
    w.resolver.set_dm("owner-a", DmResolution::Tenant(w.a.id));
    let api = FakeApi::default();
    let out = w
        .conn
        .route_message(&api, dm("owner-a", "remember Falcon"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    let msgs = w.a.inbox.taken().await;
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].route, InboundRoute::OwnerDirect);
    assert!(w.b.inbox.taken().await.is_empty());
}

/// discord-direct-messages「擁有多個 shared 租戶且已選定」and「切換私訊工作區」:
/// each message goes to the chosen tenant's handler only (conversations are
/// keyed per tenant by the platform).
#[tokio::test]
async fn chosen_dm_workspace_gets_the_messages_and_switching_moves_them() {
    let w = world();
    let api = FakeApi::default();
    w.resolver
        .set_dm("shared-owner", DmResolution::Tenant(w.b.id));
    w.conn
        .route_message(&api, dm("shared-owner", "to b"))
        .await
        .unwrap();
    w.resolver
        .set_dm("shared-owner", DmResolution::Tenant(w.a.id));
    w.conn
        .route_message(&api, dm("shared-owner", "to a"))
        .await
        .unwrap();
    let a: Vec<String> =
        w.a.inbox
            .taken()
            .await
            .into_iter()
            .map(|m| m.text)
            .collect();
    let b: Vec<String> =
        w.b.inbox
            .taken()
            .await
            .into_iter()
            .map(|m| m.text)
            .collect();
    assert_eq!(a, ["to a"]);
    assert_eq!(b, ["to b"]);
}

/// discord-direct-messages「擁有多個 shared 租戶但未選定」.
#[tokio::test]
async fn ambiguous_dm_workspace_gets_a_console_link_and_nothing_runs() {
    let w = world();
    w.resolver.set_dm("shared-owner", DmResolution::Ambiguous);
    let api = FakeApi::default();
    let out = w
        .conn
        .route_message(&api, dm("shared-owner", "hello"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::DmWorkspaceNotChosen);
    let calls = calls(&api);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        calls[0].starts_with(&format!("reply {DM} m1 ")),
        "{calls:?}"
    );
    assert!(
        calls[0].contains(&format!("{CONSOLE}/console")),
        "{calls:?}"
    );
    assert!(w.a.inbox.taken().await.is_empty() && w.b.inbox.taken().await.is_empty());
    assert_eq!(w.factory.built.load(Ordering::SeqCst), 0);
}

/// discord-direct-messages「不是任何 shared 租戶的 owner」.
#[tokio::test]
async fn dm_from_a_non_owner_is_ignored_silently() {
    let w = world();
    let api = FakeApi::default();
    let out = w
        .conn
        .route_message(&api, dm("admin-a", "hello"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::DirectMessage));
    assert!(calls(&api).is_empty());
    assert!(w.a.inbox.taken().await.is_empty() && w.b.inbox.taken().await.is_empty());
}

/// The resolved tenant's own owner check still applies.
#[tokio::test]
async fn resolved_dm_tenant_still_checks_its_owners() {
    let w = world();
    w.resolver.set_dm("stranger", DmResolution::Tenant(w.a.id));
    let api = FakeApi::default();
    let out = w
        .conn
        .route_message(&api, dm("stranger", "hello"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::DirectMessage));
    assert!(calls(&api).is_empty());
    assert!(w.a.inbox.taken().await.is_empty());
}

#[test]
fn dm_workspace_reply_links_the_console_once() {
    assert_eq!(
        dm_workspace_reply("https://x.test/"),
        dm_workspace_reply("https://x.test")
    );
    assert!(dm_workspace_reply("https://x.test/").ends_with("https://x.test/console"));
}

// ----- 2.4 slash commands ---------------------------------------------------

fn invoker(guild: &str, user: &str) -> Invoker {
    Invoker {
        guild_id: guild.into(),
        user_id: user.into(),
        role_ids: vec![],
    }
}

/// discord-shared-bot「管理指令的權限」: tenant B's owner in tenant A's guild
/// is judged by tenant A's admins and refused.
#[tokio::test]
async fn other_tenants_owner_cannot_manage_a_claimed_guild() {
    let w = world();
    let state = w.conn.guild_command_state(G1).await.unwrap();
    assert_eq!(state.tenant(), Some(w.a.id));
    let text = state
        .commands()
        .bind(&invoker(G1, "owner-b"), "c9", "assistant")
        .await;
    assert_eq!(text, NOT_ADMIN);
    assert!(!w.a.bindings.snapshot().contains_key("c9"));
    assert!(!w.b.bindings.snapshot().contains_key("c9"));

    // Tenant A's own admin may, and the binding is A's.
    let text = state
        .commands()
        .bind(&invoker(G1, "admin-a"), "c9", "assistant")
        .await;
    assert!(text.starts_with("Bound this channel"), "{text}");
    assert!(w.a.bindings.snapshot().contains_key("c9"));
    assert!(!w.b.bindings.snapshot().contains_key("c9"));
}

#[tokio::test(flavor = "current_thread")]
async fn guild_commands_in_an_unlinked_guild_are_refused() {
    let _logs = capture();
    let w = world();
    let err = w.conn.guild_command_state(UNCLAIMED).await.err().unwrap();
    assert_eq!(err, GUILD_NOT_LINKED);
    let err = w.conn.guild_command_state("").await.err().unwrap();
    assert_eq!(err, GUILD_NOT_LINKED);
}

/// `/new` resolves like a direct message.
#[tokio::test]
async fn new_resolves_by_dm_workspace() {
    let w = world();
    w.resolver.set_dm("owner-a", DmResolution::Tenant(w.a.id));
    w.resolver.set_dm("shared-owner", DmResolution::Ambiguous);
    let state = w.conn.dm_command_state("owner-a").await.unwrap();
    assert_eq!(state.tenant(), Some(w.a.id));
    assert!(state.commands().authorize_owner("owner-a").await.is_ok());

    let err = w.conn.dm_command_state("shared-owner").await.err().unwrap();
    assert!(err.contains(&format!("{CONSOLE}/console")), "{err}");
    let err = w.conn.dm_command_state("nobody").await.err().unwrap();
    assert_eq!(err, NOT_OWNER);
}

// ----- 2.5 proposal buttons -------------------------------------------------

fn press(guild: Option<&str>, user: &str, proposal: &str) -> ButtonPress {
    ButtonPress {
        guild_id: guild.map(str::to_owned),
        channel_id: "t1".into(),
        message_id: "card".into(),
        user_id: user.into(),
        role_ids: vec![],
        custom_id: custom_id(proposal, ButtonAction::Approve),
    }
}

/// discord-shared-bot「跨租戶的按鈕」.
#[tokio::test]
async fn button_with_another_tenants_proposal_is_not_found_and_changes_nothing() {
    let w = world();
    let resolver = StaticResolver::new()
        .with_guild(G1, w.a.id)
        .with_guild(G2, w.b.id)
        .with_proposal("pa", w.a.id)
        .with_proposal("pb", w.b.id);
    let conn = ConnectionState::Shared(SharedConnection::new(
        Arc::new(resolver),
        w.factory.clone(),
        CONSOLE,
    ));

    // In tenant B's guild, even by B's admin, with A's proposal id.
    let out = conn.handle_button(&press(Some(G2), "admin-b", "pa")).await;
    assert_eq!(out, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    // A missing proposal looks the same.
    let out = conn
        .handle_button(&press(Some(G2), "admin-b", "missing"))
        .await;
    assert_eq!(out, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    assert!(w.a.decisions.calls().is_empty(), "A's proposal untouched");
    assert!(w.b.decisions.calls().is_empty());

    // B's own proposal reaches B's decisions (which here know nothing).
    conn.handle_button(&press(Some(G2), "admin-b", "pb")).await;
    assert_eq!(w.b.decisions.calls(), ["view pb"]);
    assert!(w.a.decisions.calls().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn buttons_in_unlinked_guilds_or_from_non_owners_are_ignored() {
    let _logs = capture();
    let w = world();
    let out = w
        .conn
        .handle_button(&press(Some(UNCLAIMED), "admin-a", "pa"))
        .await;
    assert_eq!(out, ButtonResponse::Ignore);
    let out = w.conn.handle_button(&press(None, "nobody", "pa")).await;
    assert_eq!(out, ButtonResponse::Ignore);
    // Not a proposal button at all.
    let mut other = press(Some(G1), "admin-a", "pa");
    other.custom_id = "something-else".into();
    assert_eq!(w.conn.handle_button(&other).await, ButtonResponse::Ignore);
    assert!(w.a.decisions.calls().is_empty());
}

#[tokio::test]
async fn dm_buttons_resolve_by_the_pressers_dm_workspace() {
    let w = world();
    let resolver = StaticResolver::new()
        .with_dm("shared-owner", DmResolution::Tenant(w.b.id))
        .with_dm("torn", DmResolution::Ambiguous)
        .with_proposal("pa", w.a.id)
        .with_proposal("pb", w.b.id);
    let conn = ConnectionState::Shared(SharedConnection::new(
        Arc::new(resolver),
        w.factory.clone(),
        CONSOLE,
    ));
    // DM workspace is B: A's proposal is not found.
    let out = conn.handle_button(&press(None, "shared-owner", "pa")).await;
    assert_eq!(out, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    assert!(w.a.decisions.calls().is_empty());
    conn.handle_button(&press(None, "shared-owner", "pb")).await;
    assert_eq!(w.b.decisions.calls(), ["view pb"]);

    let ButtonResponse::Notice(text) = conn.handle_button(&press(None, "torn", "pa")).await else {
        panic!("expected a notice");
    };
    assert!(text.contains(&format!("{CONSOLE}/console")), "{text}");
    assert!(w.a.decisions.calls().is_empty());
}
