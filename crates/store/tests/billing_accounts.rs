//! billing-accounts tasks 1.8 / 2.5: accounts, payers, cycles and
//! sub-limits at the store level.

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId, TenantRole};
use agents_store::{
    AgentDefinition, PayerError, PersonId, Store, StoreError, UsageRecord, next_reset,
};
use chrono::Utc;

async fn agent(store: &Store, t: TenantId) -> AgentKey {
    store
        .tenant(t)
        .create_agent(AgentDefinition {
            slug: AgentId::new("a").unwrap(),
            name: "a".into(),
            model: "claude-opus-5-5".into(),
            effort: Effort::Medium,
            network: NetworkMode::None,
            instructions: String::new(),
            connectors: vec![],
            resources: None,
            disabled: false,
        })
        .await
        .unwrap()
        .key
}

async fn spend(store: &Store, t: TenantId, key: AgentKey, micros: u64) {
    store
        .tenant(t)
        .record_usage(&UsageRecord {
            agent_key: key,
            conversation_id: None,
            run_id: RunId::new(),
            provider: "anthropic".into(),
            model: "m".into(),
            input_tokens: 1,
            output_tokens: 1,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            cost_micros: micros,
        })
        .await
        .unwrap();
}

fn person(id: &str) -> PersonId {
    PersonId::from_stored(id)
}

/// 「一個帳號一個計費帳戶」「兩個工作區共用額度」.
#[tokio::test]
async fn one_account_per_person_pays_for_all_its_workspaces() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let w1 = op.create_tenant("W1", "p").await.unwrap();
    let w2 = op.create_tenant("W2", "p").await.unwrap();
    let w3 = op.create_tenant("W3", "q").await.unwrap();
    assert_eq!(w1.billing_account_id, w2.billing_account_id);
    assert_ne!(w1.billing_account_id, w3.billing_account_id);
    let billing = store.billing();
    let account = billing
        .account_of_person(&person("p"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(Some(account.id), w1.billing_account_id);
    assert_eq!(account.cycle_anchor_day, chrono::Datelike::day(&Utc::now()));
    assert_eq!(
        billing.tenants_of(account.id).await.unwrap(),
        [w1.id, w2.id]
    );

    let (k1, k2, k3) = (
        agent(&store, w1.id).await,
        agent(&store, w2.id).await,
        agent(&store, w3.id).await,
    );
    spend(&store, w1.id, k1, 6).await;
    spend(&store, w2.id, k2, 4).await;
    spend(&store, w3.id, k3, 100).await;
    let cycle = billing.current_cycle(account.id, Utc::now()).await.unwrap();
    assert_eq!(
        billing
            .spend(account.id, cycle.starts_at, cycle.ends_at)
            .await
            .unwrap(),
        10,
        "both workspaces, not the other account's"
    );
    let by_tenant = billing
        .spend_by_tenant(account.id, cycle.starts_at, cycle.ends_at)
        .await
        .unwrap();
    assert_eq!(by_tenant.len(), 2);
}

/// 「週期中更換付費者」「另一位 owner 接手付費」「admin 嘗試接手」.
#[tokio::test]
async fn usage_stays_with_the_payer_at_the_time() {
    let store = Store::open_in_memory().await.unwrap();
    let w = store.operator().create_tenant("W", "p").await.unwrap();
    let ts = store.tenant(w.id);
    ts.add_member("q", TenantRole::Owner).await.unwrap();
    ts.add_member("adm", TenantRole::Admin).await.unwrap();
    let key = agent(&store, w.id).await;
    let billing = store.billing();
    let b = w.billing_account_id.unwrap();
    spend(&store, w.id, key, 3).await;

    assert_eq!(
        billing
            .take_over_payment(w.id, &person("adm"))
            .await
            .unwrap(),
        Err(PayerError::NotOwner)
    );
    assert!(
        billing
            .account_of_person(&person("q"))
            .await
            .unwrap()
            .is_none()
    );
    let c = billing
        .take_over_payment(w.id, &person("q"))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(b, c, "Q got an account of their own");
    spend(&store, w.id, key, 2).await;

    let now = Utc::now();
    let far = now + chrono::Duration::days(1);
    let from = now - chrono::Duration::days(1);
    assert_eq!(billing.spend(b, from, far).await.unwrap(), 3);
    assert_eq!(billing.spend(c, from, far).await.unwrap(), 2);
    assert_eq!(store.operator().payer_account(w.id).await.unwrap(), Some(c));
}

/// tenant-management「降級付費者」「接手付費後降級」.
#[tokio::test]
async fn the_payer_steps_down_only_after_a_take_over() {
    let store = Store::open_in_memory().await.unwrap();
    let w = store.operator().create_tenant("W", "p").await.unwrap();
    let ts = store.tenant(w.id);
    ts.add_member("q", TenantRole::Owner).await.unwrap();
    assert!(matches!(
        ts.set_member_role("p", TenantRole::Admin).await,
        Err(StoreError::PayingMember)
    ));
    assert!(matches!(
        ts.remove_member("p").await,
        Err(StoreError::PayingMember)
    ));
    assert_eq!(
        ts.member("p").await.unwrap().unwrap().role,
        TenantRole::Owner
    );
    store
        .billing()
        .take_over_payment(w.id, &person("q"))
        .await
        .unwrap()
        .unwrap();
    assert!(ts.set_member_role("p", TenantRole::Admin).await.unwrap());
    assert!(ts.remove_member("p").await.unwrap());
}

/// 「子上限」: only the payer sets it; a new payer clears it.
#[tokio::test]
async fn sublimits_belong_to_the_payer() {
    let store = Store::open_in_memory().await.unwrap();
    let w = store.operator().create_tenant("W", "p").await.unwrap();
    store
        .tenant(w.id)
        .add_member("q", TenantRole::Owner)
        .await
        .unwrap();
    let billing = store.billing();
    assert_eq!(
        billing
            .set_sublimit(w.id, &person("q"), Some(5))
            .await
            .unwrap(),
        Err(PayerError::NotPayer)
    );
    billing
        .set_sublimit(w.id, &person("p"), Some(5))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        billing.payer(w.id).await.unwrap().unwrap().sublimit_micros,
        Some(5)
    );
    billing
        .take_over_payment(w.id, &person("q"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        billing.payer(w.id).await.unwrap().unwrap().sublimit_micros,
        None,
        "cleared with the payer change"
    );
}

/// 「營運者變更起算日」: the current cycle ends at the new day's next
/// occurrence; later cycles follow the new day.
#[tokio::test]
async fn changing_the_anchor_moves_the_current_cycle_end() {
    let store = Store::open_in_memory().await.unwrap();
    let w = store.operator().create_tenant("W", "p").await.unwrap();
    let account = w.billing_account_id.unwrap();
    let billing = store.billing();
    let now = Utc::now();
    let before = billing.current_cycle(account, now).await.unwrap();
    for day in [1, 15, 31] {
        assert!(billing.set_anchor(account, day, now).await.unwrap());
        let cycle = billing.current_cycle(account, now).await.unwrap();
        assert_eq!(
            cycle.starts_at, before.starts_at,
            "usage stays in the cycle"
        );
        assert_eq!(cycle.ends_at, next_reset(now, day));
        let next = billing.current_cycle(account, cycle.ends_at).await.unwrap();
        assert_eq!(next.starts_at, cycle.ends_at);
        assert_eq!(next.ends_at, next_reset(cycle.ends_at, day));
    }
    assert!(billing.set_anchor(account, 0, now).await.is_err());
    assert!(billing.set_anchor(account, 32, now).await.is_err());
}

/// 「週期結束結算」with a mid-month anchor, and once per cycle.
#[tokio::test]
async fn a_closed_cycle_settles_its_overflow_once() {
    let store = Store::open_in_memory().await.unwrap();
    let w = store.operator().create_tenant("W", "p").await.unwrap();
    let account = w.billing_account_id.unwrap();
    let key = agent(&store, w.id).await;
    let billing = store.billing();
    billing
        .add_quota_entry(account, 30, "order")
        .await
        .unwrap()
        .unwrap();
    spend(&store, w.id, key, 32).await;
    let cycle = billing.current_cycle(account, Utc::now()).await.unwrap();
    // The cycle ends: 32 spent against a quota of 20 takes 12.
    let later = cycle.ends_at;
    billing.current_cycle(account, later).await.unwrap();
    assert_eq!(
        billing
            .settle_closed_cycles(account, later, 20)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        billing.topup_balance(account).await.unwrap().balance_micros,
        18
    );
    assert_eq!(
        billing
            .settle_closed_cycles(account, later, 20)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        billing.topup_balance(account).await.unwrap().balance_micros,
        18
    );
    let ledger = billing.ledger(account).await.unwrap();
    assert_eq!(ledger.last().unwrap().cycle_start, Some(cycle.starts_at));
}
