//! Blind acceptance tests: Discord direct messages and admin checks under
//! the account model (console-line-login specs discord-direct-messages and
//! discord-channel).

mod common;

use std::sync::Arc;

use agents_channel_discord::{
    AccessPolicy as _AccessPolicyAlias, Backends, Commands, DmResolution, IgnoreReason, Invoker,
    MessageEvent, MessageRouter, RouteOutcome, StoreAccess, StoreAgents, StoreBindings,
    StoreResolver, TenantAccess, TenantResolver,
};
use agents_core::{TenantId, TenantRole};
use agents_store::{
    IdentityKind, IdentityProfile, MasterKey, NewBot, PersonId, SecretString, Store,
};
use chrono::Utc;
use common::{FakeApi, Inbox, Recorder, author};

const _: Option<_AccessPolicyAlias> = None;

fn key() -> MasterKey {
    MasterKey::from_bytes(&[3u8; 32]).unwrap()
}

fn bot(id: &str) -> NewBot {
    NewBot {
        application_id: format!("app-{id}"),
        bot_user_id: format!("bot-{id}"),
        bot_name: format!("bot-{id}"),
        token: SecretString::new(
            "QUFBQUFBQUFBQUFBQUFBQUFB.Gtoken.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
    }
}

async fn tenant(store: &Store, name: &str, owner: &str) -> TenantId {
    store
        .operator()
        .create_tenant(name, owner)
        .await
        .unwrap()
        .id
}

async fn set_dm(store: &Store, person: &str, t: TenantId) {
    store
        .accounts()
        .set_dm_workspace(&PersonId::from_stored(person), t, Utc::now())
        .await
        .expect("set dm workspace");
}

fn dm_event(user: &str, text: &str) -> MessageEvent {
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

async fn bind_line(store: &Store, person: &str, line_user: &str) {
    store
        .accounts()
        .bind_identity(
            &PersonId::from_stored(person),
            &IdentityProfile {
                kind: IdentityKind::Line,
                ext_id: line_user.to_owned(),
                display_name: "n".to_owned(),
                username: String::new(),
            },
            Utc::now(),
        )
        .await
        .expect("bind line");
}

// Scenario: 解除 Discord 身分後私訊
#[tokio::test]
async fn dm_after_unbinding_discord_identity_is_ignored_silently() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "A", "owner-a").await;
    // The owner's account also has LINE, so Discord can be unbound.
    bind_line(&store, "owner-a", "Uline").await;
    let accounts = store.accounts();
    let p = PersonId::from_stored("owner-a");

    // Before: the Discord account is the owner.
    let access = StoreAccess::new(store.tenant(a));
    assert!(access.check_owner("owner-a").await.unwrap());
    let r = StoreResolver::new(store.operator());
    assert_eq!(r.dm_tenant("owner-a").await, DmResolution::Tenant(a));

    accounts
        .unbind_identity(&p, IdentityKind::Discord)
        .await
        .expect("unbind");
    assert_eq!(
        accounts
            .person_by_identity(IdentityKind::Discord, "owner-a")
            .await
            .unwrap(),
        None
    );

    // Own-bot path: ignored, no run, no reply.
    assert!(!access.check_owner("owner-a").await.unwrap());
    let router = MessageRouter::new(
        Arc::new(StoreAccess::new(store.tenant(a))),
        Arc::new(StoreBindings::new(store.tenant(a), "discord")),
        Arc::new(StoreAgents::new(store.tenant(a))),
    )
    .with_tenant(a);
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router
        .route(&api, &inbox, dm_event("owner-a", "hello"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Ignored(_)), "{out:?}");
    assert!(inbox.all().is_empty(), "ran");
    assert!(api.calls().is_empty(), "replied: {:?}", api.calls());

    // Shared-bot path: no candidate, so nothing to reply to.
    assert_eq!(r.dm_tenant("owner-a").await, DmResolution::None);
}

// Scenario: 擁有多個 shared 租戶且已選定
#[tokio::test]
async fn several_shared_tenants_with_choice_resolves_to_chosen() {
    let store = Store::open_in_memory().await.unwrap();
    let r = StoreResolver::new(store.operator());
    let a = tenant(&store, "A", "u").await;
    let b = tenant(&store, "B", "u").await;
    assert_eq!(r.dm_tenant("u").await, DmResolution::Ambiguous);
    set_dm(&store, "u", b).await;
    assert_eq!(r.dm_tenant("u").await, DmResolution::Tenant(b));
    set_dm(&store, "u", a).await;
    assert_eq!(r.dm_tenant("u").await, DmResolution::Tenant(a));
    set_dm(&store, "u", b).await;
    assert_eq!(r.dm_tenant("u").await, DmResolution::Tenant(b));
}

// Scenario: 選定的工作區不是 shared 模式
#[tokio::test]
async fn chosen_own_mode_workspace_is_not_a_shared_candidate() {
    let store = Store::open_in_memory().await.unwrap();
    let r = StoreResolver::new(store.operator());
    let a = tenant(&store, "A", "u").await;
    let b = tenant(&store, "B", "u").await;
    let c = tenant(&store, "C", "u").await;
    store.tenant(c).set_bot(&key(), &bot("c")).await.unwrap();
    set_dm(&store, "u", c).await;
    // Candidates are A and B only; the choice (C) is not among them.
    assert_eq!(r.dm_tenant("u").await, DmResolution::Ambiguous);
    let _ = (a, b);
    // The workspace choice itself is kept for LINE.
    assert_eq!(
        store
            .accounts()
            .dm_workspace(&PersonId::from_stored("u"))
            .await
            .unwrap(),
        Some(c)
    );
}

// Scenario: 只綁定 LINE 的成員
#[tokio::test]
async fn line_only_member_discord_account_cannot_bind() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "A", "owner-a").await;
    let ta = store.tenant(a);
    ta.allow_guild("g1").await.unwrap();
    bind_line(&store, "owner-a", "Uline").await;
    store
        .accounts()
        .unbind_identity(&PersonId::from_stored("owner-a"), IdentityKind::Discord)
        .await
        .expect("unbind discord");

    let access = StoreAccess::new(ta.clone());
    // A Discord account that belongs to no account (here: the id the
    // unbound owner used to have, and a random one).
    for who in ["owner-a", "stranger"] {
        let inv = Invoker {
            guild_id: "g1".into(),
            user_id: who.into(),
            role_ids: vec![],
        };
        assert!(!access.check_admin(&inv).await.unwrap(), "{who} is admin");
        assert!(!access.check_owner(who).await.unwrap(), "{who} is owner");
    }

    // /agent bind is refused.
    let rec = Arc::new(Recorder::default());
    let cmds = Commands::new(
        Arc::new(StoreAccess::new(ta.clone())),
        Backends {
            bindings: Arc::new(StoreBindings::new(ta.clone(), "discord")),
            agents: Arc::new(StoreAgents::new(ta.clone())),
            schedules: rec,
        },
    );
    let inv = Invoker {
        guild_id: "g1".into(),
        user_id: "owner-a".into(),
        role_ids: vec![],
    };
    let reply = cmds.bind(&inv, "c1", "assistant").await;
    assert_eq!(reply, agents_channel_discord::commands::NOT_ADMIN);
    // Control: a Discord-bound admin member is allowed to be admin.
    ta.add_member("admin-x", TenantRole::Admin).await.unwrap();
    let inv = Invoker {
        guild_id: "g1".into(),
        user_id: "admin-x".into(),
        role_ids: vec![],
    };
    assert!(access.check_admin(&inv).await.unwrap());
    let _: IgnoreReason = IgnoreReason::DirectMessage;
}
