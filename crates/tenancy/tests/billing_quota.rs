//! billing-accounts task 4.6: the quota tracker shares an account's pool
//! across its tenants and applies per-tenant sub-limits.

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId};
use agents_store::{AgentDefinition, PersonId, Store, UsageRecord};
use agents_tenancy::QuotaTracker;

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

async fn spend(store: &Store, q: &QuotaTracker, t: TenantId, key: AgentKey, micros: u64) {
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
    q.record(t, micros).await;
}

/// 「兩個工作區共用額度」「不同帳戶互不影響」「同帳戶的其他租戶用盡額度」.
#[tokio::test]
async fn an_account_pool_is_shared_by_its_tenants() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let w1 = op.create_tenant("W1", "p").await.unwrap().id;
    let w2 = op.create_tenant("W2", "p").await.unwrap().id;
    let w3 = op.create_tenant("W3", "q").await.unwrap().id;
    let q = QuotaTracker::new(store.clone(), 10);
    q.rebuild().await.unwrap();
    let (k1, k2) = (agent(&store, w1).await, agent(&store, w2).await);
    spend(&store, &q, w1, k1, 6).await;
    assert!(!q.exhausted(w2).await);
    spend(&store, &q, w2, k2, 4).await;
    assert!(q.exhausted(w1).await, "the shared 10 is spent");
    assert!(q.exhausted(w2).await);
    assert!(!q.exhausted(w3).await, "another account");
    let s = q.state(w1).await.unwrap();
    assert_eq!((s.spent_micros, s.tenant_spent_micros), (10, 6));
    // A fresh tracker (restart) sees the same from the store.
    let fresh = QuotaTracker::new(store.clone(), 10);
    assert!(fresh.exhausted(w2).await);
}

/// 「子上限用完」「帳戶先用盡」.
#[tokio::test]
async fn a_sublimit_stops_one_tenant_only() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let w1 = op.create_tenant("W1", "p").await.unwrap().id;
    let w2 = op.create_tenant("W2", "p").await.unwrap().id;
    store
        .billing()
        .set_sublimit(w1, &PersonId::from_stored("p"), Some(5))
        .await
        .unwrap()
        .unwrap();
    let q = QuotaTracker::new(store.clone(), 50);
    q.rebuild().await.unwrap();
    let k1 = agent(&store, w1).await;
    spend(&store, &q, w1, k1, 5).await;
    let s = q.state(w1).await.unwrap();
    assert!(s.sublimit_reached() && !s.account_exhausted());
    assert!(q.exhausted(w1).await);
    assert!(!q.exhausted(w2).await, "the other workspace keeps running");
}

/// 「更換付費者」: after the event, the tracker uses the new account.
#[tokio::test]
async fn refresh_follows_a_new_payer() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let w = op.create_tenant("W", "p").await.unwrap().id;
    op.create_tenant("Q's", "q").await.unwrap();
    store
        .tenant(w)
        .add_member("q", agents_core::TenantRole::Owner)
        .await
        .unwrap();
    let q = QuotaTracker::new(store.clone(), 10);
    let k = agent(&store, w).await;
    spend(&store, &q, w, k, 10).await;
    assert!(q.exhausted(w).await);
    store
        .billing()
        .take_over_payment(w, &PersonId::from_stored("q"))
        .await
        .unwrap()
        .unwrap();
    q.refresh_limits(w).await.unwrap();
    assert!(!q.exhausted(w).await, "Q's account has spent nothing");
}
