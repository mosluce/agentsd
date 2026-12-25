//! shared-discord-bot 2.1: [`StoreResolver`] over a real store — suspended
//! and `own` mode claimants are filtered, and the four direct-message
//! outcomes (single, several chosen, several not chosen, none), including a
//! chosen workspace that is no longer a candidate.

use agents_channel_discord::{DmResolution, StoreResolver, TenantResolver};
use agents_core::{TenantId, TenantRole};
use agents_store::{MasterKey, NewBot, SecretString, Store};

const MAX: u32 = 100;
const PER: u32 = 20;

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

async fn claim(store: &Store, t: TenantId, guild: &str) {
    store
        .tenant(t)
        .claim_guild(guild, "Guild", "installer", MAX, PER)
        .await
        .unwrap();
}

#[tokio::test]
async fn guild_tenant_filters_suspended_and_own_mode_claimants() {
    let store = Store::open_in_memory().await.unwrap();
    let r = StoreResolver::new(store.operator());
    let a = tenant(&store, "A", "owner-a").await;
    let b = tenant(&store, "B", "owner-b").await;
    claim(&store, a, "g1").await;
    claim(&store, b, "g2").await;

    assert_eq!(r.guild_tenant("g1").await, Some(a));
    assert_eq!(r.guild_tenant("g2").await, Some(b));
    assert_eq!(r.guild_tenant("unclaimed").await, None);

    store.operator().suspend(a).await.unwrap();
    assert_eq!(r.guild_tenant("g1").await, None);
    assert_eq!(r.guild_tenant("g2").await, Some(b), "others unaffected");
    store.operator().resume(a).await.unwrap();
    assert_eq!(r.guild_tenant("g1").await, Some(a));

    // Defensive: a claimant that has become `own` (normally its claims are
    // released on the switch) no longer resolves.
    store.tenant(b).set_bot(&key(), &bot("b")).await.unwrap();
    assert_eq!(r.guild_tenant("g2").await, None);
}

#[tokio::test]
async fn dm_tenant_single_candidate_is_used() {
    let store = Store::open_in_memory().await.unwrap();
    let r = StoreResolver::new(store.operator());
    let a = tenant(&store, "A", "u").await;
    assert_eq!(r.dm_tenant("u").await, DmResolution::Tenant(a));
}

#[tokio::test]
async fn dm_tenant_several_candidates_need_a_valid_choice() {
    let store = Store::open_in_memory().await.unwrap();
    let r = StoreResolver::new(store.operator());
    let a = tenant(&store, "A", "u").await;
    let b = tenant(&store, "B", "u").await;
    let c = tenant(&store, "C", "u").await;

    // Several, none chosen.
    assert_eq!(r.dm_tenant("u").await, DmResolution::Ambiguous);

    // Several, chosen.
    store.tenant(b).set_dm_workspace("u").await.unwrap();
    assert_eq!(r.dm_tenant("u").await, DmResolution::Tenant(b));
    store.tenant(a).set_dm_workspace("u").await.unwrap();
    assert_eq!(r.dm_tenant("u").await, DmResolution::Tenant(a));

    // The chosen one is suspended: no longer a candidate, so not chosen.
    store.operator().suspend(a).await.unwrap();
    assert_eq!(r.dm_tenant("u").await, DmResolution::Ambiguous);
    // Down to one candidate (C becomes `own`): that one, whatever was chosen.
    store.tenant(c).set_bot(&key(), &bot("c")).await.unwrap();
    assert_eq!(r.dm_tenant("u").await, DmResolution::Tenant(b));
}

#[tokio::test]
async fn dm_tenant_none_for_admins_and_own_mode_owners() {
    let store = Store::open_in_memory().await.unwrap();
    let r = StoreResolver::new(store.operator());
    let a = tenant(&store, "A", "owner-a").await;
    store
        .tenant(a)
        .add_member("admin-a", TenantRole::Admin)
        .await
        .unwrap();
    assert_eq!(r.dm_tenant("admin-a").await, DmResolution::None);
    assert_eq!(r.dm_tenant("stranger").await, DmResolution::None);

    // An `own` tenant is never a candidate (its DMs go through its own bot).
    let own = tenant(&store, "Own", "owner-own").await;
    store
        .tenant(own)
        .set_bot(&key(), &bot("own"))
        .await
        .unwrap();
    assert_eq!(r.dm_tenant("owner-own").await, DmResolution::None);
    // Owner of shared A and own C: A.
    store
        .tenant(own)
        .add_member("owner-a", TenantRole::Owner)
        .await
        .unwrap();
    assert_eq!(r.dm_tenant("owner-a").await, DmResolution::Tenant(a));
}

#[tokio::test]
async fn proposal_tenant_rejects_malformed_and_unknown_ids() {
    let store = Store::open_in_memory().await.unwrap();
    let r = StoreResolver::new(store.operator());
    assert_eq!(r.proposal_tenant("not-a-uuid").await, None);
    assert_eq!(
        r.proposal_tenant("00000000-0000-4000-8000-000000000000")
            .await,
        None
    );
}
