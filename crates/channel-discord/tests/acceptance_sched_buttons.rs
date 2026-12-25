//! Blind acceptance (agent-schedules task 3.2): proposal buttons use the
//! existing admin rule on the real tenant-scoped store (a console member of
//! the tenant, or a holder of one of the tenant's admin roles in that
//! guild). Anyone else gets an ephemeral "no permission" and the proposal
//! is neither decided nor even looked up.

use std::sync::{Arc, Mutex};

use agents_channel_discord::proposals::{NO_PERMISSION, custom_id};
use agents_channel_discord::{
    BackendError, ButtonAction, ButtonPress, ButtonResponse, Decided, ProposalButtons,
    ProposalDecisions, ProposalView, StoreAccess,
};
use agents_core::TenantRole;
use agents_store::{Store, TenantStore};
use async_trait::async_trait;

const GUILD_A: &str = "500000000000000001";
const GUILD_B: &str = "500000000000000002";
const OWNER_A: &str = "100";
const OWNER_B: &str = "200";
const VIEWER_A: &str = "300";
const STRANGER: &str = "400";
const ROLE_A: &str = "900";
const PROPOSAL: &str = "8a4f3c1e-0000-4000-8000-000000000001";

/// Records every lookup and decision; never finds anything.
#[derive(Default)]
struct Spy {
    calls: Mutex<Vec<String>>,
}

impl Spy {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ProposalDecisions for Spy {
    async fn view(&self, id: &str) -> Result<Option<ProposalView>, BackendError> {
        self.calls.lock().unwrap().push(format!("view {id}"));
        Ok(None)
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
        Ok(Decided::NotFound)
    }
}

struct World {
    a: TenantStore,
    b: TenantStore,
}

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
    ta.allow_guild(GUILD_A).await.unwrap();
    ta.add_admin_role(GUILD_A, ROLE_A).await.unwrap();
    ta.add_member(VIEWER_A, TenantRole::Admin).await.unwrap();
    let tb = store.tenant(b);
    tb.allow_guild(GUILD_B).await.unwrap();
    World { a: ta, b: tb }
}

fn buttons(ts: &TenantStore, spy: &Arc<Spy>) -> ProposalButtons {
    ProposalButtons::new(Arc::new(StoreAccess::new(ts.clone())), spy.clone())
}

fn press(guild: Option<&str>, user: &str, roles: &[&str]) -> ButtonPress {
    ButtonPress {
        guild_id: guild.map(str::to_owned),
        channel_id: "thread-1".into(),
        message_id: "card-1".into(),
        user_id: user.into(),
        role_ids: roles.iter().map(|r| (*r).to_owned()).collect(),
        custom_id: custom_id(PROPOSAL, ButtonAction::Approve),
    }
}

fn denied() -> ButtonResponse {
    ButtonResponse::Notice(NO_PERMISSION.into())
}

#[tokio::test]
async fn acc_members_of_another_tenant_are_not_admins_here() {
    let w = world().await;
    let spy = Arc::new(Spy::default());
    let out = buttons(&w.a, &spy)
        .handle(&press(Some(GUILD_A), OWNER_B, &[]))
        .await;
    assert_eq!(out, denied());
    assert!(spy.calls().is_empty(), "{:?}", spy.calls());
}

#[tokio::test]
async fn acc_strangers_and_unrelated_roles_are_refused_without_a_lookup() {
    let w = world().await;
    let spy = Arc::new(Spy::default());
    let b = buttons(&w.a, &spy);
    assert_eq!(
        b.handle(&press(Some(GUILD_A), STRANGER, &[])).await,
        denied()
    );
    assert_eq!(
        b.handle(&press(Some(GUILD_A), STRANGER, &["901", "902"]))
            .await,
        denied()
    );
    assert!(spy.calls().is_empty(), "{:?}", spy.calls());
}

#[tokio::test]
async fn acc_admin_role_counts_only_in_its_own_guild() {
    let w = world().await;
    let spy = Arc::new(Spy::default());
    // Tenant B's bot: A's role id means nothing there.
    let out = buttons(&w.b, &spy)
        .handle(&press(Some(GUILD_B), STRANGER, &[ROLE_A]))
        .await;
    assert_eq!(out, denied());
    // Tenant A's bot, but pressed in a guild A does not allow.
    let out = buttons(&w.a, &spy)
        .handle(&press(Some(GUILD_B), OWNER_A, &[ROLE_A]))
        .await;
    assert_eq!(out, denied());
    assert!(spy.calls().is_empty(), "{:?}", spy.calls());
}

#[tokio::test]
async fn acc_console_members_and_role_holders_reach_the_proposal() {
    let w = world().await;
    for (user, roles) in [
        (OWNER_A, &[][..]),
        (VIEWER_A, &[][..]),
        (STRANGER, &[ROLE_A][..]),
    ] {
        let spy = Arc::new(Spy::default());
        let out = buttons(&w.a, &spy)
            .handle(&press(Some(GUILD_A), user, roles))
            .await;
        assert!(
            matches!(out, ButtonResponse::Notice(ref n) if n != NO_PERMISSION),
            "{user}: {out:?}"
        );
        assert_eq!(spy.calls(), vec![format!("view {PROPOSAL}")], "{user}");
    }
}

/// owner-dm-agent: in direct messages only the tenant's owners decide
/// (previously DM presses were ignored for everyone).
#[tokio::test]
async fn acc_presses_in_direct_messages_are_for_owners_only() {
    let w = world().await;
    let spy = Arc::new(Spy::default());
    let out = buttons(&w.a, &spy).handle(&press(None, OWNER_A, &[])).await;
    assert!(
        matches!(out, ButtonResponse::Notice(ref n) if n != NO_PERMISSION),
        "{out:?}"
    );
    assert_eq!(spy.calls(), vec![format!("view {PROPOSAL}")]);

    // An admin member, an admin-role holder, another tenant's owner.
    for (user, roles) in [
        (VIEWER_A, &[][..]),
        (STRANGER, &[ROLE_A][..]),
        (OWNER_B, &[][..]),
    ] {
        let spy = Arc::new(Spy::default());
        let out = buttons(&w.a, &spy).handle(&press(None, user, roles)).await;
        assert_eq!(out, denied(), "{user}");
        assert!(spy.calls().is_empty(), "{user}: {:?}", spy.calls());
    }
}
