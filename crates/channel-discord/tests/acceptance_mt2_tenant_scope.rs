//! Acceptance (multi-tenancy wave 2, track E, task 6.1): Discord router,
//! commands and access checks are scoped to the tenant whose bot received
//! the event. Black-box tests on the public API and the real store.
//!
//! Spec scenarios (discord-channel): "指定不屬於本租戶的 Agent",
//! "console 成員執行管理指令", "非管理者執行管理指令",
//! "bot 被加入未允許的 guild", "提及 bot 的受管理身分組".

mod common;

use std::sync::Arc;

use agents_channel_discord::commands::{GUILD_NOT_ALLOWED, NOT_ADMIN};
use agents_channel_discord::router::{clean_text, managed_role_ids, mentions_bot};
use agents_channel_discord::{
    Backends, Bindings, Commands, IgnoreReason, Invoker, MessageEvent, MessageRouter, RouteOutcome,
    ScheduleCommand, StoreAccess, StoreAgents, StoreBindings,
};
use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, TenantId, TenantRole};
use agents_store::{AgentDefinition, Store, TenantStore};
use common::{FakeApi, Inbox, Recorder, author};

const GUILD_A: &str = "610000000000000001";
const GUILD_B: &str = "610000000000000002";
const OWNER_A: &str = "3001";
const OWNER_B: &str = "3002";
const ROLE_A: &str = "4001";
const BOT_A: &str = "9001";

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("{slug} display"),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

struct Two {
    store: Store,
    a: TenantId,
    b: TenantId,
}

/// Both tenants own an agent called `helper`; B also owns `only-b`.
async fn two_tenants() -> Two {
    let store = Store::open_in_memory().await.unwrap();
    let a = store
        .operator()
        .create_tenant("Tenant A", OWNER_A)
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .create_tenant("Tenant B", OWNER_B)
        .await
        .unwrap()
        .id;
    let ta = store.tenant(a);
    ta.create_agent(def("helper")).await.unwrap();
    ta.create_agent(def("only-a")).await.unwrap();
    ta.allow_guild(GUILD_A).await.unwrap();
    ta.add_admin_role(GUILD_A, ROLE_A).await.unwrap();
    let tb = store.tenant(b);
    tb.create_agent(def("helper")).await.unwrap();
    tb.create_agent(def("only-b")).await.unwrap();
    tb.allow_guild(GUILD_B).await.unwrap();
    Two { store, a, b }
}

fn commands(ts: &TenantStore, rec: &Arc<Recorder>) -> Commands {
    Commands::new(
        Arc::new(StoreAccess::new(ts.clone())),
        Backends {
            bindings: Arc::new(StoreBindings::new(ts.clone(), "discord")),
            agents: Arc::new(StoreAgents::new(ts.clone())),
            schedules: rec.clone(),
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

fn who(guild: &str, user: &str, roles: &[&str]) -> Invoker {
    Invoker {
        guild_id: guild.into(),
        user_id: user.into(),
        role_ids: roles.iter().map(|r| r.to_string()).collect(),
    }
}

fn mention(guild: &str, channel: &str, text: &str) -> MessageEvent {
    MessageEvent {
        guild_id: Some(guild.into()),
        channel_id: channel.into(),
        message_id: "msg-1".into(),
        author: author("777"),
        author_is_bot: false,
        mentions_bot: true,
        text: text.into(),
        attachments: vec![],
        placement: None,
    }
}

async fn bound_slug(ts: &TenantStore, channel: &str) -> Option<String> {
    StoreBindings::new(ts.clone(), "discord")
        .get(channel)
        .await
        .unwrap()
        .map(|a| a.to_string())
}

#[tokio::test]
async fn foreign_slug_foreign_key_and_unknown_get_identical_reply_and_keep_binding() {
    let w = two_tenants().await;
    let (ta, tb) = (w.store.tenant(w.a), w.store.tenant(w.b));
    let rec = Arc::new(Recorder::default());
    let cmds = commands(&ta, &rec);
    let owner = who(GUILD_A, OWNER_A, &[]);
    assert!(cmds.bind(&owner, "ch-1", "only-a").await.contains("only-a"));

    // B's agent key, rendered as text (a UUID is a syntactically valid slug).
    let b_key = tb
        .agent_record_by_slug(&AgentId::new("only-b").unwrap())
        .await
        .unwrap()
        .unwrap()
        .key
        .to_string();

    let foreign = cmds.bind(&owner, "ch-1", "only-b").await;
    let unknown = cmds.bind(&owner, "ch-1", "never-existed").await;
    let by_key = cmds.bind(&owner, "ch-1", &b_key).await;
    assert_eq!(
        foreign.replace("only-b", "X"),
        unknown.replace("never-existed", "X"),
        "foreign and unknown agents must be indistinguishable"
    );
    assert_eq!(
        by_key.replace(&b_key, "X"),
        unknown.replace("never-existed", "X")
    );
    assert!(!foreign.contains("only-b display"), "{foreign}");
    assert_eq!(bound_slug(&ta, "ch-1").await.as_deref(), Some("only-a"));
    assert_eq!(bound_slug(&tb, "ch-1").await, None);
}

#[tokio::test]
async fn same_slug_in_two_tenants_routes_to_own_agent_only() {
    let w = two_tenants().await;
    let (ta, tb) = (w.store.tenant(w.a), w.store.tenant(w.b));
    let rec = Arc::new(Recorder::default());
    let reply = commands(&ta, &rec)
        .bind(&who(GUILD_A, OWNER_A, &[]), "ch-a", "helper")
        .await;
    assert!(reply.contains("helper"), "{reply}");

    let key_a = ta
        .agent_record_by_slug(&AgentId::new("helper").unwrap())
        .await
        .unwrap()
        .unwrap()
        .key;
    let key_b = tb
        .agent_record_by_slug(&AgentId::new("helper").unwrap())
        .await
        .unwrap()
        .unwrap()
        .key;
    assert_ne!(
        key_a, key_b,
        "same slug must not share a key across tenants"
    );
    let binding = ta
        .channel_binding("discord", "ch-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(binding.agent_key, key_a);

    // A's bot dispatches; B's bot (other tenant, other allow-list) never
    // sees A's binding even for the same channel id.
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router(&ta)
        .route(&api, &inbox, mention(GUILD_A, "ch-a", "hi"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Dispatched(_)), "{out:?}");
    assert_eq!(inbox.all().len(), 1);

    tb.allow_guild(GUILD_A).await.unwrap();
    let inbox_b = Inbox::default();
    let out = router(&tb)
        .route(
            &FakeApi::default(),
            &inbox_b,
            mention(GUILD_A, "ch-a", "hi"),
        )
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::NotBound);
    assert!(inbox_b.all().is_empty());
}

#[tokio::test]
async fn any_console_member_or_tenant_role_holder_is_admin() {
    let w = two_tenants().await;
    let ta = w.store.tenant(w.a);
    ta.add_member("3101", TenantRole::Admin).await.unwrap();
    let rec = Arc::new(Recorder::default());
    let cmds = commands(&ta, &rec);

    for (n, admin) in [
        who(GUILD_A, OWNER_A, &[]),
        who(GUILD_A, "3101", &[]),
        who(GUILD_A, "5555", &["1", ROLE_A]),
    ]
    .into_iter()
    .enumerate()
    {
        let ch = format!("ch-{n}");
        let reply = cmds.bind(&admin, &ch, "helper").await;
        assert_ne!(reply, NOT_ADMIN, "{admin:?}");
        assert_eq!(bound_slug(&ta, &ch).await.as_deref(), Some("helper"));
    }
}

#[tokio::test]
async fn non_members_and_foreign_members_are_refused_everywhere() {
    let w = two_tenants().await;
    let (ta, tb) = (w.store.tenant(w.a), w.store.tenant(w.b));
    tb.add_admin_role(GUILD_A, "4999").await.unwrap();
    tb.add_member("3201", TenantRole::Admin).await.unwrap();
    let rec = Arc::new(Recorder::default());
    let cmds = commands(&ta, &rec);

    for outsider in [
        who(GUILD_A, OWNER_B, &[]),
        who(GUILD_A, "3201", &[]),
        // B's admin role in the same guild is not A's admin role.
        who(GUILD_A, "5555", &["4999"]),
        who(GUILD_A, "5555", &[]),
    ] {
        assert_eq!(cmds.bind(&outsider, "ch-x", "helper").await, NOT_ADMIN);
        assert_eq!(cmds.unbind(&outsider, "ch-x").await, NOT_ADMIN);
        assert_eq!(
            cmds.schedule(&outsider, "ch-x", ScheduleCommand::List)
                .await,
            NOT_ADMIN
        );
    }
    assert_eq!(bound_slug(&ta, "ch-x").await, None);
    assert!(rec.calls().is_empty(), "{:?}", rec.calls());

    // A removed member loses admin rights immediately.
    ta.add_member("3301", TenantRole::Admin).await.unwrap();
    assert_ne!(
        cmds.bind(&who(GUILD_A, "3301", &[]), "ch-y", "helper")
            .await,
        NOT_ADMIN
    );
    ta.remove_member("3301").await.unwrap();
    assert_eq!(
        cmds.unbind(&who(GUILD_A, "3301", &[]), "ch-y").await,
        NOT_ADMIN
    );
}

#[tokio::test]
async fn guild_not_allowed_is_ignored_and_commands_say_so() {
    let w = two_tenants().await;
    let ta = w.store.tenant(w.a);
    let rec = Arc::new(Recorder::default());
    let cmds = commands(&ta, &rec);
    let owner = who(GUILD_A, OWNER_A, &[]);
    cmds.bind(&owner, "ch-a", "helper").await;

    // Unknown guild and the other tenant's guild: no reply, no run.
    for guild in ["620000000000000009", GUILD_B] {
        let api = FakeApi::default();
        let inbox = Inbox::default();
        let out = router(&ta)
            .route(&api, &inbox, mention(guild, "ch-a", "hello"))
            .await
            .unwrap();
        assert_eq!(
            out,
            RouteOutcome::Ignored(IgnoreReason::GuildNotAllowed(guild.into()))
        );
        assert!(api.calls().is_empty(), "{:?}", api.calls());
        assert!(inbox.all().is_empty());

        // Every management command, even from the owner or a role holder.
        for invoker in [who(guild, OWNER_A, &[]), who(guild, "5555", &[ROLE_A])] {
            assert_eq!(
                cmds.bind(&invoker, "ch-z", "helper").await,
                GUILD_NOT_ALLOWED
            );
            assert_eq!(cmds.unbind(&invoker, "ch-z").await, GUILD_NOT_ALLOWED);
            assert_eq!(
                cmds.schedule(&invoker, "ch-z", ScheduleCommand::List).await,
                GUILD_NOT_ALLOWED
            );
        }
    }
    assert!(rec.calls().is_empty());
    assert_eq!(bound_slug(&ta, "ch-z").await, None);

    // Disallowing a guild takes effect for the next event (hot reload).
    ta.disallow_guild(GUILD_A).await.unwrap();
    let inbox = Inbox::default();
    let out = router(&ta)
        .route(&FakeApi::default(), &inbox, mention(GUILD_A, "ch-a", "hi"))
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotAllowed(GUILD_A.into()))
    );
    assert!(inbox.all().is_empty());
}

#[tokio::test]
async fn managed_role_mention_counts_as_bot_mention_and_dispatches() {
    // Guild roles as (role id, tags.bot_id): our bot's managed role, another
    // bot's managed role and a plain role.
    let roles = [
        ("8001", Some(BOT_A)),
        ("8002", Some("9999")),
        ("8003", None),
    ];
    let managed = managed_role_ids(roles.iter().copied(), BOT_A);
    assert_eq!(managed, vec!["8001".to_owned()]);

    assert!(mentions_bot([], ["8001"], BOT_A, &managed));
    assert!(mentions_bot([BOT_A], [], BOT_A, &managed));
    assert!(!mentions_bot([], ["8002", "8003"], BOT_A, &managed));
    assert!(!mentions_bot(["9999"], [], BOT_A, &managed));
    assert_eq!(
        clean_text("<@&8001> what is up?", BOT_A, &managed),
        "what is up?"
    );

    // The routed result is the same as a direct mention: a thread is created
    // and the bound agent receives the cleaned question.
    let w = two_tenants().await;
    let ta = w.store.tenant(w.a);
    let rec = Arc::new(Recorder::default());
    commands(&ta, &rec)
        .bind(&who(GUILD_A, OWNER_A, &[]), "ch-a", "helper")
        .await;
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let mut ev = mention(
        GUILD_A,
        "ch-a",
        &clean_text("<@&8001> what is up?", BOT_A, &managed),
    );
    ev.mentions_bot = mentions_bot([], ["8001"], BOT_A, &managed);
    let out = router(&ta).route(&api, &inbox, ev).await.unwrap();
    let RouteOutcome::Dispatched(conv) = out else {
        panic!("expected dispatch, got {out:?}");
    };
    assert_eq!(conv.channel_key, "ch-a");
    assert_ne!(conv.conversation_key, "ch-a", "a thread was created");
    assert!(
        api.calls()
            .iter()
            .any(|c| c.starts_with("thread_from ch-a")),
        "{:?}",
        api.calls()
    );
    let got = inbox.all();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].text, "what is up?");
}
