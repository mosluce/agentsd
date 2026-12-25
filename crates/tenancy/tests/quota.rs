//! Multi-tenancy 4.3: the per-tenant monthly spend cache.

use std::sync::{Arc, Mutex};

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId};
use agents_store::usage::next_month_start;
use agents_store::{AgentDefinition, Store, UsageRecord};
use agents_tenancy::{Now, QuotaTracker};
use chrono::{DateTime, Duration, Utc};

fn usage(agent: AgentKey, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        input_tokens: 1,
        output_tokens: 1,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

struct World {
    store: Store,
    tenant: TenantId,
    agent: AgentKey,
    clock: Arc<Mutex<DateTime<Utc>>>,
}

impl World {
    async fn new() -> Self {
        let store = Store::open_in_memory().await.unwrap();
        let tenant = store
            .operator()
            .ensure_tenant(agents_core::TenantId::random(), "T")
            .await
            .unwrap()
            .id;
        let agent = store
            .tenant(tenant)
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
            .key;
        Self {
            store,
            tenant,
            agent,
            clock: Arc::new(Mutex::new(Utc::now())),
        }
    }

    fn tracker(&self, default_quota: u64) -> QuotaTracker {
        let clock = self.clock.clone();
        let now: Now = Arc::new(move || *clock.lock().unwrap());
        QuotaTracker::with_clock(self.store.clone(), default_quota, now)
    }

    /// Stores a usage record and reports it to the tracker, like the loop.
    async fn spend(&self, q: &QuotaTracker, tenant: TenantId, cost: u64) {
        self.store
            .tenant(tenant)
            .record_usage(&usage(self.agent, cost))
            .await
            .unwrap();
        q.record(tenant, cost).await;
    }
}

#[tokio::test]
async fn spend_exactly_equal_to_the_quota_blocks() {
    let w = World::new().await;
    let q = w.tracker(1_000);
    assert!(!q.exhausted(w.tenant).await);
    w.spend(&q, w.tenant, 999).await;
    assert!(!q.exhausted(w.tenant).await, "below the quota");
    w.spend(&q, w.tenant, 1).await;
    let state = q.state(w.tenant).await.unwrap();
    assert_eq!((state.spent_micros, state.quota_micros), (1_000, 1_000));
    assert!(state.exhausted(), "equal to the quota");
    assert_eq!(state.remaining_micros(), 0);
    assert!(q.exhausted(w.tenant).await);
}

#[tokio::test]
async fn startup_rebuild_counts_earlier_spend() {
    let w = World::new().await;
    for _ in 0..3 {
        w.store
            .tenant(w.tenant)
            .record_usage(&usage(w.agent, 400))
            .await
            .unwrap();
    }
    let q = w.tracker(1_000);
    q.rebuild().await.unwrap();
    let state = q.state(w.tenant).await.unwrap();
    assert_eq!(state.spent_micros, 1_200);
    assert!(state.exhausted());
    // Lazily loaded tenants see the same.
    let q2 = w.tracker(1_000);
    assert_eq!(q2.state(w.tenant).await.unwrap().spent_micros, 1_200);
}

#[tokio::test]
async fn month_rollover_resets_the_spend() {
    let w = World::new().await;
    let q = w.tracker(500);
    w.spend(&q, w.tenant, 500).await;
    assert!(q.exhausted(w.tenant).await);

    // Into the next UTC month: the spend starts from 0 again.
    let next = next_month_start(Utc::now()) + Duration::minutes(1);
    *w.clock.lock().unwrap() = next;
    let state = q.state(w.tenant).await.unwrap();
    assert_eq!(state.spent_micros, 0);
    assert!(!q.exhausted(w.tenant).await);
}

#[tokio::test]
async fn operator_quota_override_applies_after_refresh() {
    let w = World::new().await;
    let other = w
        .store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "U")
        .await
        .unwrap()
        .id;
    let q = w.tracker(50_000_000);
    w.spend(&q, w.tenant, 100).await;
    assert_eq!(q.state(w.tenant).await.unwrap().quota_micros, 50_000_000);

    w.store
        .operator()
        .set_monthly_quota(w.tenant, Some(100))
        .await
        .unwrap();
    q.refresh_limits(w.tenant).await.unwrap();
    assert!(q.exhausted(w.tenant).await);
    // Other tenants keep the default.
    assert_eq!(q.state(other).await.unwrap().quota_micros, 50_000_000);
    assert!(!q.exhausted(other).await);

    // A zero quota blocks everything.
    w.store
        .operator()
        .set_monthly_quota(other, Some(0))
        .await
        .unwrap();
    q.refresh_limits(other).await.unwrap();
    assert!(q.exhausted(other).await);
}

#[tokio::test]
async fn spend_is_per_tenant() {
    let w = World::new().await;
    let other = w
        .store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "U")
        .await
        .unwrap()
        .id;
    let q = w.tracker(100);
    w.spend(&q, w.tenant, 100).await;
    assert!(q.exhausted(w.tenant).await);
    assert!(!q.exhausted(other).await);
    q.forget(w.tenant).await;
    // Forgetting only drops the cache; the store still has the spend.
    assert!(q.exhausted(w.tenant).await);
}

/// usage-metering "租戶 Key 的成本不計入額度": 10 USD on platform
/// credentials and 300 USD (estimated) on the tenant's own key against a
/// 50 USD quota: the spend is 10 USD, the quota is not used up — on first
/// load and after a rebuild.
#[tokio::test]
async fn tenant_key_costs_do_not_count_toward_the_quota() {
    use agents_store::{CredentialSource, UsageMeta};
    let w = World::new().await;
    let tenant_meta = UsageMeta {
        source: CredentialSource::Tenant,
        priced: true,
    };
    w.store
        .tenant(w.tenant)
        .record_usage(&usage(w.agent, 10_000_000))
        .await
        .unwrap();
    w.store
        .tenant(w.tenant)
        .record_usage_with(&usage(w.agent, 300_000_000), tenant_meta)
        .await
        .unwrap();
    let q = w.tracker(50_000_000);
    let state = q.state(w.tenant).await.unwrap();
    assert_eq!(state.spent_micros, 10_000_000);
    assert!(!q.exhausted(w.tenant).await);

    let q = w.tracker(50_000_000);
    q.rebuild().await.unwrap();
    assert_eq!(q.state(w.tenant).await.unwrap().spent_micros, 10_000_000);
    assert!(!q.exhausted(w.tenant).await);
}

// ----- tenant-quota-topup (tasks 2.1, 2.2) ---------------------------------

const USD: u64 = 1_000_000;

impl World {
    async fn topup(&self, tenant: TenantId, usd: i64) {
        self.store
            .operator()
            .add_quota_entry(tenant, usd * 1_000_000, "test")
            .await
            .unwrap()
            .unwrap();
    }
}

/// usage-metering「月度額度用完但仍有加購餘額」與「月度額度與加購都用完」.
#[tokio::test]
async fn topup_extends_the_quota_until_both_are_spent() {
    let w = World::new().await;
    w.topup(w.tenant, 10).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, w.tenant, 25 * USD).await;
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!(s.topup_micros, 10 * USD);
    assert!(!s.exhausted());
    assert!(s.on_topup());
    assert_eq!(s.monthly_remaining_micros(), 0);
    assert_eq!(s.topup_remaining_micros(), 5 * USD);
    assert_eq!(s.remaining_micros(), 5 * USD);
    assert!(!q.exhausted(w.tenant).await);

    w.spend(&q, w.tenant, 5 * USD).await;
    let s = q.state(w.tenant).await.unwrap();
    assert!(s.exhausted());
    assert!(!s.on_topup());
    assert_eq!(s.topup_remaining_micros(), 0);
    assert!(q.exhausted(w.tenant).await);
}

/// usage-metering「額度用盡後加購」: the operator's top-up applies on refresh
/// (the `QuotaChanged` event), only to that tenant.
#[tokio::test]
async fn topup_after_exhaustion_unblocks_on_refresh() {
    let w = World::new().await;
    let other = w
        .store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "U")
        .await
        .unwrap()
        .id;
    let q = w.tracker(20 * USD);
    w.spend(&q, w.tenant, 20 * USD).await;
    w.spend(&q, other, 20 * USD).await;
    assert!(q.exhausted(w.tenant).await);

    w.topup(w.tenant, 10).await;
    q.refresh_limits(w.tenant).await.unwrap();
    assert!(!q.exhausted(w.tenant).await);
    assert!(q.exhausted(other).await);
    assert_eq!(q.state(other).await.unwrap().topup_micros, 0);
}

/// usage-metering「月底結算」through the tracker: the new month starts at 0
/// spend with the overflow taken from the balance.
#[tokio::test]
async fn month_rollover_settles_the_topup() {
    let w = World::new().await;
    w.topup(w.tenant, 30).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, w.tenant, 32 * USD).await;
    assert_eq!(
        q.state(w.tenant).await.unwrap().topup_remaining_micros(),
        18 * USD
    );

    *w.clock.lock().unwrap() = next_month_start(Utc::now()) + Duration::minutes(1);
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!(s.spent_micros, 0);
    assert_eq!(s.topup_micros, 18 * USD);

    // A fresh tracker (restart) sees the same, without settling twice.
    let q2 = w.tracker(20 * USD);
    q2.rebuild().await.unwrap();
    assert_eq!(q2.state(w.tenant).await.unwrap().topup_micros, 18 * USD);
}

/// usage-metering「加購跨月保留」.
#[tokio::test]
async fn unused_topup_carries_over() {
    let w = World::new().await;
    w.topup(w.tenant, 10).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, w.tenant, 5 * USD).await;
    *w.clock.lock().unwrap() = next_month_start(Utc::now()) + Duration::minutes(1);
    assert_eq!(q.state(w.tenant).await.unwrap().topup_micros, 10 * USD);
}
