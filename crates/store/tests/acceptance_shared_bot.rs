//! Blind acceptance for shared-discord-bot task group 1.

use agents_core::{TenantId, TenantRole};
use agents_store::{
    BotMode, BotStatus, ClaimOutcome, DmWorkspaceError, MasterKey, NewBot, SecretString, Store,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

fn key() -> MasterKey {
    MasterKey::from_base64(&STANDARD.encode([9u8; 32])).unwrap()
}

fn bot(id: &str) -> NewBot {
    NewBot {
        application_id: format!("app-{id}"),
        bot_user_id: format!("bot-{id}"),
        bot_name: "B".into(),
        token: SecretString::new("token-token-token"),
    }
}

async fn tenant(s: &Store, name: &str, owner: &str) -> TenantId {
    s.operator().create_tenant(name, owner).await.unwrap().id
}

async fn claim(s: &Store, t: TenantId, g: &str, total: u32, per: u32) -> ClaimOutcome {
    s.tenant(t)
        .claim_guild(g, "G", "u", total, per)
        .await
        .unwrap()
}

#[tokio::test]
async fn cross_tenant_claim_is_rejected_and_opaque() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let b = tenant(&s, "b", "ub").await;
    assert_eq!(claim(&s, a, "g1", 100, 20).await, ClaimOutcome::Claimed);
    let out = claim(&s, b, "g1", 100, 20).await;
    assert_eq!(out, ClaimOutcome::TakenByOther);
    let dbg = format!("{out:?}");
    assert!(!dbg.contains(&a.to_string()) && !dbg.contains(&b.to_string()));
    assert_eq!(
        s.operator().guild_claim_tenant("g1").await.unwrap(),
        Some(a)
    );
    // B cannot release A's guild.
    assert!(!s.tenant(b).release_guild("g1").await.unwrap());
    assert_eq!(
        s.operator().guild_claim_tenant("g1").await.unwrap(),
        Some(a)
    );
    assert_eq!(s.tenant(a).guild_claims().await.unwrap().len(), 1);
    assert!(s.tenant(b).guild_claims().await.unwrap().is_empty());
    // A can release its own.
    assert!(s.tenant(a).release_guild("g1").await.unwrap());
    assert!(!s.tenant(a).release_guild("g1").await.unwrap());
}

#[tokio::test]
async fn reclaim_is_already_owned_and_count_unchanged() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    assert_eq!(claim(&s, a, "g1", 100, 20).await, ClaimOutcome::Claimed);
    assert_eq!(
        claim(&s, a, "g1", 100, 20).await,
        ClaimOutcome::AlreadyOwned
    );
    assert_eq!(s.operator().claim_count().await.unwrap(), 1);
    // AlreadyOwned even when at limits.
    assert_eq!(claim(&s, a, "g1", 1, 1).await, ClaimOutcome::AlreadyOwned);
}

#[tokio::test]
async fn per_tenant_limit_20() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    for i in 0..20 {
        assert_eq!(
            claim(&s, a, &format!("g{i}"), 100, 20).await,
            ClaimOutcome::Claimed
        );
    }
    assert_eq!(
        claim(&s, a, "g20", 100, 20).await,
        ClaimOutcome::TenantLimit
    );
    assert_eq!(s.operator().claim_count().await.unwrap(), 20);
    assert!(
        s.operator()
            .guild_claim_tenant("g20")
            .await
            .unwrap()
            .is_none()
    );
    // another tenant is unaffected
    let b = tenant(&s, "b", "ub").await;
    assert_eq!(claim(&s, b, "g20", 100, 20).await, ClaimOutcome::Claimed);
}

#[tokio::test]
async fn total_capacity_then_release_frees_slot() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let b = tenant(&s, "b", "ub").await;
    assert_eq!(claim(&s, a, "g1", 2, 20).await, ClaimOutcome::Claimed);
    assert_eq!(claim(&s, a, "g2", 2, 20).await, ClaimOutcome::Claimed);
    assert_eq!(claim(&s, b, "g3", 2, 20).await, ClaimOutcome::Capacity);
    assert!(s.tenant(a).release_guild("g1").await.unwrap());
    assert_eq!(claim(&s, b, "g3", 2, 20).await, ClaimOutcome::Claimed);
    assert_eq!(s.operator().claim_count().await.unwrap(), 2);
}

#[tokio::test]
async fn remove_claim_by_guild_and_tenant_delete_free_guilds() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let b = tenant(&s, "b", "ub").await;
    claim(&s, a, "g1", 100, 20).await;
    claim(&s, a, "g2", 100, 20).await;
    assert_eq!(
        s.operator().remove_claim_by_guild("g1").await.unwrap(),
        Some(a)
    );
    assert_eq!(
        s.operator().remove_claim_by_guild("g1").await.unwrap(),
        None
    );
    assert_eq!(
        s.operator().remove_claim_by_guild("nope").await.unwrap(),
        None
    );
    assert_eq!(claim(&s, b, "g1", 100, 20).await, ClaimOutcome::Claimed);
    assert_eq!(s.operator().claim_count().await.unwrap(), 2);
    s.tenant(a).delete_tenant().await.unwrap();
    assert_eq!(s.operator().claim_count().await.unwrap(), 1);
    assert!(
        s.operator()
            .guild_claim_tenant("g2")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(claim(&s, b, "g2", 100, 20).await, ClaimOutcome::Claimed);
}

#[tokio::test]
async fn bot_mode_derivation() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let t = s.tenant(a);
    assert_eq!(t.bot_mode().await.unwrap(), BotMode::Shared);
    t.set_bot(&key(), &bot("a")).await.unwrap();
    assert_eq!(t.bot_mode().await.unwrap(), BotMode::Own);
    t.set_bot_status(BotStatus::Invalid).await.unwrap();
    assert_eq!(t.bot_mode().await.unwrap(), BotMode::Own);
    t.set_bot_status(BotStatus::IntentMissing).await.unwrap();
    assert_eq!(t.bot_mode().await.unwrap(), BotMode::Own);
    assert!(t.remove_bot().await.unwrap());
    assert_eq!(t.bot_mode().await.unwrap(), BotMode::Shared);
}

#[tokio::test]
async fn switch_to_own_moves_claims_to_allowed_guilds() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let b = tenant(&s, "b", "ub").await;
    let c = tenant(&s, "c", "uc").await;
    claim(&s, a, "g2", 100, 20).await;
    claim(&s, a, "g1", 100, 20).await;
    claim(&s, b, "gb", 100, 20).await;
    let (info, released) = s
        .tenant(a)
        .register_bot_from_shared(&key(), &bot("a"))
        .await
        .unwrap();
    assert_eq!(info.application_id, "app-a");
    let mut r = released.clone();
    r.sort();
    assert_eq!(r, vec!["g1".to_string(), "g2".to_string()]);
    let mut allowed = s.tenant(a).guilds().await.unwrap();
    allowed.sort();
    assert_eq!(allowed, vec!["g1".to_string(), "g2".to_string()]);
    assert!(s.tenant(a).guild_claims().await.unwrap().is_empty());
    assert_eq!(s.tenant(a).bot_mode().await.unwrap(), BotMode::Own);
    // others untouched
    assert_eq!(
        s.operator().guild_claim_tenant("gb").await.unwrap(),
        Some(b)
    );
    assert_eq!(s.operator().claim_count().await.unwrap(), 1);
    // freed for others
    assert_eq!(claim(&s, c, "g1", 100, 20).await, ClaimOutcome::Claimed);
}

#[tokio::test]
async fn switch_to_own_failure_leaves_claims_intact() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    claim(&s, a, "g1", 100, 20).await;
    // Another tenant already uses this bot user id -> BotAlreadyRegistered.
    let other = tenant(&s, "o", "uo").await;
    s.tenant(other).set_bot(&key(), &bot("dup")).await.unwrap();
    let err = s
        .tenant(a)
        .register_bot_from_shared(&key(), &bot("dup"))
        .await;
    assert!(matches!(
        err,
        Err(agents_store::StoreError::BotAlreadyRegistered)
    ));
    assert_eq!(s.tenant(a).bot_mode().await.unwrap(), BotMode::Shared);
    assert_eq!(s.tenant(a).guild_claims().await.unwrap().len(), 1);
    assert_eq!(
        s.operator().guild_claim_tenant("g1").await.unwrap(),
        Some(a)
    );
    assert!(s.tenant(a).guilds().await.unwrap().is_empty());
}

#[tokio::test]
async fn switch_shared_to_own_alone_releases_and_copies() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    claim(&s, a, "g1", 100, 20).await;
    let released = s.tenant(a).switch_shared_to_own().await.unwrap();
    assert_eq!(released, vec!["g1".to_string()]);
    assert_eq!(s.tenant(a).guilds().await.unwrap(), vec!["g1".to_string()]);
    assert_eq!(s.operator().claim_count().await.unwrap(), 0);
}

#[tokio::test]
async fn dm_workspace_selection_rules() {
    let s = Store::open_in_memory().await.unwrap();
    let t1 = tenant(&s, "t1", "u1").await;
    let t2 = tenant(&s, "t2", "u1").await;
    // owner of two shared tenants selects either
    s.tenant(t1).set_dm_workspace("u1").await.unwrap();
    assert_eq!(s.operator().dm_workspace("u1").await.unwrap(), Some(t1));
    s.tenant(t2).set_dm_workspace("u1").await.unwrap();
    assert_eq!(s.operator().dm_workspace("u1").await.unwrap(), Some(t2));

    // not an owner at all / admin-only
    s.tenant(t1)
        .add_member("adm", TenantRole::Admin)
        .await
        .unwrap();
    assert!(matches!(
        s.tenant(t1).set_dm_workspace("adm").await,
        Err(DmWorkspaceError::NotOwner)
    ));
    assert!(matches!(
        s.tenant(t1).set_dm_workspace("stranger").await,
        Err(DmWorkspaceError::NotOwner)
    ));
    assert_eq!(s.operator().dm_workspace("adm").await.unwrap(), None);

    // suspended
    let t3 = tenant(&s, "t3", "u3").await;
    s.operator().suspend(t3).await.unwrap();
    assert!(matches!(
        s.tenant(t3).set_dm_workspace("u3").await,
        Err(DmWorkspaceError::Suspended)
    ));

    // own mode: selectable since console-line-login (the setting is shared
    // with LINE 1:1), but never a candidate for the shared bot's DMs.
    let t4 = tenant(&s, "t4", "u4").await;
    s.tenant(t4).set_bot(&key(), &bot("t4")).await.unwrap();
    s.tenant(t4).set_dm_workspace("u4").await.unwrap();
    assert_eq!(s.operator().dm_workspace("u4").await.unwrap(), Some(t4));
    assert!(
        s.operator()
            .dm_candidate_tenants("u4")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn dm_candidates_filter_and_independence() {
    let s = Store::open_in_memory().await.unwrap();
    let ok = tenant(&s, "ok", "u1").await;
    let susp = tenant(&s, "susp", "u1").await;
    let own = tenant(&s, "own", "u1").await;
    let adm = tenant(&s, "adm", "other").await;
    s.tenant(adm)
        .add_member("u1", TenantRole::Admin)
        .await
        .unwrap();
    s.tenant(own).set_bot(&key(), &bot("own")).await.unwrap();
    s.operator().suspend(susp).await.unwrap();
    assert_eq!(
        s.operator().dm_candidate_tenants("u1").await.unwrap(),
        vec![ok]
    );
    assert!(
        s.operator()
            .dm_candidate_tenants("nobody")
            .await
            .unwrap()
            .is_empty()
    );
    s.operator().resume(susp).await.unwrap();
    let mut c = s.operator().dm_candidate_tenants("u1").await.unwrap();
    c.sort_by_key(|t| t.to_string());
    let mut e = vec![ok, susp];
    e.sort_by_key(|t| t.to_string());
    assert_eq!(c, e);

    // two owners of the same tenant select independently
    s.tenant(ok)
        .add_member("u2", TenantRole::Owner)
        .await
        .unwrap();
    s.tenant(ok).set_dm_workspace("u1").await.unwrap();
    assert_eq!(s.operator().dm_workspace("u2").await.unwrap(), None);
    s.tenant(susp).set_dm_workspace("u2").await.unwrap_err(); // u2 not owner of susp
    s.tenant(ok).set_dm_workspace("u2").await.unwrap();
    s.tenant(susp).set_dm_workspace("u1").await.unwrap();
    assert_eq!(s.operator().dm_workspace("u1").await.unwrap(), Some(susp));
    assert_eq!(s.operator().dm_workspace("u2").await.unwrap(), Some(ok));
}
