//! Multi-tenancy task 6.1: router, commands and access checks scoped to the
//! tenant whose bot received the event, on the real tenant-scoped store.
//!
//! Spec scenarios: "指定不屬於本租戶的 Agent", "以另一個租戶的 Agent id 綁定",
//! "console 成員執行管理指令", "非管理者執行管理指令",
//! "bot 被加入未允許的 guild".

mod common;

use std::sync::Arc;

use agents_channel_discord::commands::{GUILD_NOT_ALLOWED, NOT_ADMIN};
use agents_channel_discord::{
    Backends, Bindings, Commands, IgnoreReason, Invoker, MessageEvent, MessageRouter, RouteOutcome,
    StoreAccess, StoreAgents, StoreBindings,
};
use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, TenantId, TenantRole};
use agents_store::{AgentDefinition, Store, TenantStore};
use common::{FakeApi, Inbox, Recorder, author};

const GUILD: &str = "500000000000000001";
const OTHER_GUILD: &str = "500000000000000002";
const OWNER_A: &str = "100";
const OWNER_B: &str = "200";
const ROLE: &str = "900";

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("{slug} name"),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

struct World {
    store: Store,
    a: TenantId,
    b: TenantId,
}

/// Tenant A: agents `assistant`, `writer`; guild GUILD; admin role ROLE in
/// GUILD. Tenant B: agents `assistant`, `secret-b`; guild OTHER_GUILD.
async fn world() -> World {
    let store = Store::open_in_memory().await.unwrap();
    let a = store
        .operator()
        .create_tenant("A", OWNER_A)
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .create_tenant("B", OWNER_B)
        .await
        .unwrap()
        .id;
    let ta = store.tenant(a);
    ta.create_agent(def("assistant")).await.unwrap();
    ta.create_agent(def("writer")).await.unwrap();
    ta.allow_guild(GUILD).await.unwrap();
    ta.add_admin_role(GUILD, ROLE).await.unwrap();
    let tb = store.tenant(b);
    tb.create_agent(def("assistant")).await.unwrap();
    tb.create_agent(def("secret-b")).await.unwrap();
    tb.allow_guild(OTHER_GUILD).await.unwrap();
    World { store, a, b }
}

fn commands(ts: &TenantStore, recorder: &Arc<Recorder>) -> Commands {
    Commands::new(
        Arc::new(StoreAccess::new(ts.clone())),
        Backends {
            bindings: Arc::new(StoreBindings::new(ts.clone(), "discord")),
            agents: Arc::new(StoreAgents::new(ts.clone())),
            schedules: recorder.clone(),
        },
    )
}

fn router(ts: &TenantStore) -> MessageRouter {
    MessageRouter::new(
        Arc::new(StoreAccess::new(ts.clone())),
        Arc::new(StoreBindings::new(ts.clone(), "discord")),
        Arc::new(StoreAgents::new(ts.clone())),
    )
    .with_tenant(ts.tenant_id())
}

fn user(guild: &str, id: &str, roles: &[&str]) -> Invoker {
    Invoker {
        guild_id: guild.into(),
        user_id: id.into(),
        role_ids: roles.iter().map(|r| r.to_string()).collect(),
    }
}

fn mention(guild: &str, channel: &str) -> MessageEvent {
    MessageEvent {
        guild_id: Some(guild.into()),
        channel_id: channel.into(),
        message_id: "m1".into(),
        author: author("7"),
        author_is_bot: false,
        mentions_bot: true,
        text: "hello".into(),
        attachments: vec![],
        placement: None,
    }
}

async fn bound(ts: &TenantStore, channel: &str) -> Option<String> {
    StoreBindings::new(ts.clone(), "discord")
        .get(channel)
        .await
        .unwrap()
        .map(|a| a.to_string())
}

#[tokio::test]
async fn binding_an_agent_of_another_tenant_is_unknown() {
    let w = world().await;
    let ta = w.store.tenant(w.a);
    let rec = Arc::new(Recorder::default());
    let cmds = commands(&ta, &rec);
    let owner = user(GUILD, OWNER_A, &[]);

    assert!(cmds.bind(&owner, "c1", "writer").await.contains("Bound"));
    let foreign = cmds.bind(&owner, "c1", "secret-b").await;
    let missing = cmds.bind(&owner, "c1", "no-such-agent").await;
    // Same reply shape: nothing reveals that `secret-b` exists elsewhere.
    assert_eq!(foreign, "Unknown agent `secret-b`.");
    assert_eq!(missing, "Unknown agent `no-such-agent`.");
    assert_eq!(bound(&ta, "c1").await.as_deref(), Some("writer"));
}

#[tokio::test]
async fn same_slug_binds_to_the_own_tenants_agent() {
    let w = world().await;
    let (ta, tb) = (w.store.tenant(w.a), w.store.tenant(w.b));
    let rec = Arc::new(Recorder::default());
    commands(&ta, &rec)
        .bind(&user(GUILD, OWNER_A, &[]), "c1", "assistant")
        .await;
    let binding = ta.channel_binding("discord", "c1").await.unwrap().unwrap();
    let own = ta
        .agent_record_by_slug(&AgentId::new("assistant").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(binding.agent_key, own.key);
    // Tenant B sees no binding for the same channel.
    assert_eq!(bound(&tb, "c1").await, None);
}

#[tokio::test]
async fn console_member_may_run_management_commands() {
    let w = world().await;
    let ta = w.store.tenant(w.a);
    ta.add_member("101", TenantRole::Admin).await.unwrap();
    let rec = Arc::new(Recorder::default());
    let cmds = commands(&ta, &rec);

    // Owner and admin members, without any Discord role.
    let reply = cmds.bind(&user(GUILD, OWNER_A, &[]), "c1", "writer").await;
    assert!(reply.contains("Bound"), "{reply}");
    let reply = cmds.bind(&user(GUILD, "101", &[]), "c2", "assistant").await;
    assert!(reply.contains("Bound"), "{reply}");
    // Holder of the tenant's admin role in this guild.
    let reply = cmds.unbind(&user(GUILD, "555", &[ROLE]), "c2").await;
    assert!(reply.contains("Unbound"), "{reply}");
}

#[tokio::test]
async fn non_admins_are_refused() {
    let w = world().await;
    let ta = w.store.tenant(w.a);
    let rec = Arc::new(Recorder::default());
    let cmds = commands(&ta, &rec);
    // A member of another tenant, a stranger, a role id that is an admin role
    // of a different guild, and a user whose id equals the role id.
    let tb = w.store.tenant(w.b);
    tb.add_admin_role(OTHER_GUILD, "901").await.unwrap();
    for outsider in [
        user(GUILD, OWNER_B, &[]),
        user(GUILD, "555", &["1", "2"]),
        user(GUILD, "555", &["901"]),
        user(GUILD, ROLE, &[]),
    ] {
        assert_eq!(cmds.bind(&outsider, "c1", "writer").await, NOT_ADMIN);
    }
    // The admin role only counts in the guild it was configured for.
    ta.allow_guild("500000000000000003").await.unwrap();
    assert_eq!(
        cmds.bind(&user("500000000000000003", "555", &[ROLE]), "c1", "writer")
            .await,
        NOT_ADMIN
    );
    assert_eq!(bound(&ta, "c1").await, None);
    assert!(rec.calls().is_empty());
}

#[tokio::test]
async fn guild_not_allowed_for_this_tenant_is_ignored() {
    let w = world().await;
    let ta = w.store.tenant(w.a);
    let rec = Arc::new(Recorder::default());
    commands(&ta, &rec)
        .bind(&user(GUILD, OWNER_A, &[]), "c1", "writer")
        .await;

    // OTHER_GUILD is allowed by tenant B, not by tenant A.
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router(&ta)
        .route(&api, &inbox, mention(OTHER_GUILD, "c1"))
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotAllowed(OTHER_GUILD.into()))
    );
    assert!(api.calls().is_empty(), "no reply: {:?}", api.calls());
    assert!(inbox.all().is_empty(), "no run");

    // Commands answer that the server is not allowed, even for the owner.
    let reply = commands(&ta, &rec)
        .bind(&user(OTHER_GUILD, OWNER_A, &[]), "c9", "writer")
        .await;
    assert_eq!(reply, GUILD_NOT_ALLOWED);
    assert_eq!(bound(&ta, "c9").await, None);

    // In the allowed guild the same mention is dispatched.
    let out = router(&ta)
        .route(&api, &inbox, mention(GUILD, "c1"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
}

#[tokio::test]
async fn another_tenants_binding_is_invisible() {
    let w = world().await;
    let (ta, tb) = (w.store.tenant(w.a), w.store.tenant(w.b));
    let rec = Arc::new(Recorder::default());
    // Tenant B binds a channel; tenant A's bot sees nothing bound there.
    tb.allow_guild(GUILD).await.unwrap();
    commands(&tb, &rec)
        .bind(&user(GUILD, OWNER_B, &[]), "shared", "secret-b")
        .await;
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router(&ta)
        .route(&api, &inbox, mention(GUILD, "shared"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::NotBound);
    assert!(inbox.all().is_empty());
}

#[tokio::test]
async fn only_owners_of_this_tenant_pass_the_owner_check() {
    use agents_channel_discord::TenantAccess;
    let w = world().await;
    let ta = w.store.tenant(w.a);
    ta.add_member("101", TenantRole::Admin).await.unwrap();
    let access = StoreAccess::new(ta.clone());
    assert!(access.check_owner(OWNER_A).await.unwrap());
    // An admin member, an outsider and another tenant's owner are not.
    assert!(!access.check_owner("101").await.unwrap());
    assert!(!access.check_owner("555").await.unwrap());
    assert!(!access.check_owner(OWNER_B).await.unwrap());
    // A demoted owner is no longer one.
    ta.add_member("102", TenantRole::Owner).await.unwrap();
    assert!(access.check_owner("102").await.unwrap());
    ta.set_member_role("102", TenantRole::Admin).await.unwrap();
    assert!(!access.check_owner("102").await.unwrap());
}
