//! Blind acceptance tests for tenant-quota-topup through `QuotaTracker`
//! (usage-metering "每租戶月度額度" / "加購額度" / "每月結算加購扣除" and the
//! agent-runtime exhaustion rule), derived from the spec only.

use std::sync::{Arc, Mutex};

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId};
use agents_store::usage::next_month_start;
use agents_store::{
    AgentDefinition, CredentialSource, QuotaEntryKind, Store, UsageMeta, UsageRecord, month_label,
};
use agents_tenancy::{Now, QuotaTracker};
use chrono::{DateTime, Duration, Utc};

const USD: u64 = 1_000_000;
const IUSD: i64 = 1_000_000;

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

async fn new_agent(store: &Store, tenant: TenantId) -> AgentKey {
    store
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
        .key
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
        let agent = new_agent(&store, tenant).await;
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

    async fn spend_as(&self, q: &QuotaTracker, tenant: TenantId, agent: AgentKey, cost: u64) {
        self.store
            .tenant(tenant)
            .record_usage(&usage(agent, cost))
            .await
            .unwrap();
        q.record(tenant, cost).await;
    }

    async fn spend(&self, q: &QuotaTracker, cost: u64) {
        self.spend_as(q, self.tenant, self.agent, cost).await;
    }

    async fn topup(&self, tenant: TenantId, micros: i64) {
        self.store
            .operator()
            .add_quota_entry(tenant, micros, "blind test")
            .await
            .unwrap()
            .unwrap();
    }

    fn next_month(&self) {
        let mut c = self.clock.lock().unwrap();
        *c = next_month_start(*c) + Duration::minutes(1);
    }
}

/// "月度額度用完但仍有加購餘額": quota 20, top-up 10, spent 25 → not used up.
#[tokio::test]
async fn monthly_spent_but_topup_left_is_not_exhausted() {
    let w = World::new().await;
    w.topup(w.tenant, 10 * IUSD).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 25 * USD).await;
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!(
        (s.spent_micros, s.quota_micros, s.topup_micros),
        (25 * USD, 20 * USD, 10 * USD)
    );
    assert!(!s.exhausted());
    assert!(s.on_topup());
    assert_eq!(s.monthly_remaining_micros(), 0);
    assert_eq!(s.topup_remaining_micros(), 5 * USD);
    assert_eq!(s.remaining_micros(), 5 * USD);
    assert!(!q.exhausted(w.tenant).await);
}

/// "月度額度與加購都用完": spent 30 == 20 + 10 → used up (boundary).
#[tokio::test]
async fn spend_equal_to_quota_plus_topup_is_exhausted() {
    let w = World::new().await;
    w.topup(w.tenant, 10 * IUSD).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 30 * USD - 1).await;
    assert!(!q.exhausted(w.tenant).await, "one micro below");
    assert_eq!(q.state(w.tenant).await.unwrap().remaining_micros(), 1);
    w.spend(&q, 1).await;
    let s = q.state(w.tenant).await.unwrap();
    assert!(s.exhausted());
    assert_eq!(s.remaining_micros(), 0);
    assert_eq!(s.topup_remaining_micros(), 0);
    assert!(q.exhausted(w.tenant).await);
}

/// Before the monthly quota is spent the run is not "on top-up".
#[tokio::test]
async fn under_monthly_quota_is_not_on_topup() {
    let w = World::new().await;
    w.topup(w.tenant, 10 * IUSD).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 5 * USD).await;
    let s = q.state(w.tenant).await.unwrap();
    assert!(!s.on_topup());
    assert_eq!(s.monthly_remaining_micros(), 15 * USD);
    assert_eq!(s.topup_remaining_micros(), 10 * USD);
    assert_eq!(s.remaining_micros(), 25 * USD);
}

/// No top-up: exhausted exactly at the monthly quota (agent-runtime
/// "額度已用盡時收到訊息" precondition).
#[tokio::test]
async fn without_topup_quota_alone_decides() {
    let w = World::new().await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 20 * USD).await;
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!(s.topup_micros, 0);
    assert!(s.exhausted());
    assert!(!s.on_topup());
}

/// "額度用盡後加購": exhausted, operator tops up 10 → next check passes;
/// other tenants unchanged.
#[tokio::test]
async fn topup_after_exhaustion_unblocks_without_restart() {
    let w = World::new().await;
    let other = w
        .store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "U")
        .await
        .unwrap()
        .id;
    let other_agent = new_agent(&w.store, other).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 20 * USD).await;
    w.spend_as(&q, other, other_agent, 20 * USD).await;
    assert!(q.exhausted(w.tenant).await);
    assert!(q.exhausted(other).await);

    w.topup(w.tenant, 10 * IUSD).await;
    q.refresh_limits(w.tenant).await.unwrap();
    assert!(!q.exhausted(w.tenant).await);
    assert!(q.state(w.tenant).await.unwrap().on_topup());
    assert!(q.exhausted(other).await);
    assert_eq!(q.state(other).await.unwrap().topup_micros, 0);
    // A fresh tracker (restart) agrees.
    let q2 = w.tracker(20 * USD);
    assert!(!q2.exhausted(w.tenant).await);
}

/// "更正加購" on a live tracker: the correction lowers what is available.
#[tokio::test]
async fn correction_lowers_available_quota() {
    let w = World::new().await;
    w.topup(w.tenant, 100 * IUSD).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 50 * USD).await;
    assert!(!q.exhausted(w.tenant).await);
    w.topup(w.tenant, -90 * IUSD).await;
    q.refresh_limits(w.tenant).await.unwrap();
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!(s.topup_micros, 10 * USD);
    assert!(s.exhausted(), "50 spent >= 20 + 10");
}

/// "加購跨月保留".
#[tokio::test]
async fn unused_topup_carries_into_next_month() {
    let w = World::new().await;
    w.topup(w.tenant, 10 * IUSD).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 15 * USD).await;
    w.next_month();
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!(s.spent_micros, 0);
    assert_eq!(s.topup_micros, 10 * USD);
}

/// "月底結算" + "跨月重置" + "平台重啟不重複結算".
#[tokio::test]
async fn rollover_settles_once_and_resets_spend() {
    let w = World::new().await;
    w.topup(w.tenant, 30 * IUSD).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 32 * USD).await;
    assert!(!q.exhausted(w.tenant).await);
    let month = month_label(*w.clock.lock().unwrap());

    w.next_month();
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!(s.spent_micros, 0);
    assert_eq!(s.topup_micros, 18 * USD);
    assert!(!s.exhausted());

    // Restarts: rebuild and lazy load must not settle again.
    for _ in 0..2 {
        let q2 = w.tracker(20 * USD);
        q2.rebuild().await.unwrap();
        assert_eq!(q2.state(w.tenant).await.unwrap().topup_micros, 18 * USD);
        let q3 = w.tracker(20 * USD);
        assert_eq!(q3.state(w.tenant).await.unwrap().topup_micros, 18 * USD);
    }
    q.refresh_limits(w.tenant).await.unwrap();
    assert_eq!(q.state(w.tenant).await.unwrap().topup_micros, 18 * USD);

    let settlements: Vec<_> = w
        .store
        .tenant(w.tenant)
        .quota_ledger()
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == QuotaEntryKind::Settlement && e.month.as_deref() == Some(&*month))
        .collect();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].amount_micros, -12 * IUSD);
    assert_eq!(
        w.store
            .tenant(w.tenant)
            .topup_balance()
            .await
            .unwrap()
            .balance_micros,
        18 * USD
    );
}

/// "超出部分大於餘額": overflow 10.4 vs balance 10 → balance 0, not negative;
/// next month starts with the plain monthly quota.
#[tokio::test]
async fn overflow_beyond_balance_settles_to_zero() {
    let w = World::new().await;
    w.topup(w.tenant, 10 * IUSD).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 29 * USD).await;
    assert!(!q.exhausted(w.tenant).await);
    // The last call crosses the line.
    w.spend(&q, 1_400_000).await;
    assert!(q.exhausted(w.tenant).await);
    assert_eq!(q.state(w.tenant).await.unwrap().remaining_micros(), 0);

    w.next_month();
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!((s.spent_micros, s.topup_micros), (0, 0));
    assert!(!s.exhausted());
    let b = w.store.tenant(w.tenant).topup_balance().await.unwrap();
    assert_eq!(b.balance_micros, 0);
    assert!(b.has_entries);
}

/// Clock jumps two months: the empty month in between takes nothing.
#[tokio::test]
async fn clock_jump_over_an_empty_month() {
    let w = World::new().await;
    w.topup(w.tenant, 30 * IUSD).await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 25 * USD).await;
    w.next_month();
    w.next_month();
    assert_eq!(q.state(w.tenant).await.unwrap().topup_micros, 25 * USD);
    // And again from a fresh tracker.
    assert_eq!(
        w.tracker(20 * USD)
            .state(w.tenant)
            .await
            .unwrap()
            .topup_micros,
        25 * USD
    );
}

/// A tenant that never topped up gets no ledger rows on rollover.
#[tokio::test]
async fn rollover_without_topup_writes_nothing() {
    let w = World::new().await;
    let q = w.tracker(20 * USD);
    w.spend(&q, 30 * USD).await;
    assert!(q.exhausted(w.tenant).await);
    w.next_month();
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!((s.spent_micros, s.topup_micros), (0, 0));
    assert!(!s.exhausted());
    assert!(
        w.store
            .tenant(w.tenant)
            .quota_ledger()
            .await
            .unwrap()
            .is_empty()
    );
}

/// "租戶 Key 的成本不計入額度" with a top-up: tenant-key costs neither eat
/// the top-up nor count toward exhaustion, and are not settled.
#[tokio::test]
async fn tenant_key_usage_does_not_touch_topup() {
    let w = World::new().await;
    w.topup(w.tenant, 10 * IUSD).await;
    w.store
        .tenant(w.tenant)
        .record_usage(&usage(w.agent, 25 * USD))
        .await
        .unwrap();
    w.store
        .tenant(w.tenant)
        .record_usage_with(
            &usage(w.agent, 500 * USD),
            UsageMeta {
                source: CredentialSource::Tenant,
                priced: true,
            },
        )
        .await
        .unwrap();
    let q = w.tracker(20 * USD);
    q.rebuild().await.unwrap();
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!(s.spent_micros, 25 * USD);
    assert!(!s.exhausted());
    assert_eq!(s.topup_remaining_micros(), 5 * USD);
    w.next_month();
    assert_eq!(q.state(w.tenant).await.unwrap().topup_micros, 5 * USD);
}

/// Top-up and a per-tenant quota override combine.
#[tokio::test]
async fn topup_combines_with_quota_override() {
    let w = World::new().await;
    w.topup(w.tenant, 10 * IUSD).await;
    let q = w.tracker(50 * USD);
    w.spend(&q, 25 * USD).await;
    w.store
        .operator()
        .set_monthly_quota(w.tenant, Some(20 * USD))
        .await
        .unwrap();
    q.refresh_limits(w.tenant).await.unwrap();
    let s = q.state(w.tenant).await.unwrap();
    assert_eq!(s.quota_micros, 20 * USD);
    assert!(s.on_topup());
    assert!(!s.exhausted());
    w.spend(&q, 5 * USD).await;
    assert!(q.exhausted(w.tenant).await);
    // Refresh keeps the spend.
    q.refresh_limits(w.tenant).await.unwrap();
    assert_eq!(q.state(w.tenant).await.unwrap().spent_micros, 30 * USD);
}

/// Top-ups and settlement are per tenant.
#[tokio::test]
async fn topup_and_settlement_are_tenant_isolated() {
    let w = World::new().await;
    let other = w
        .store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "U")
        .await
        .unwrap()
        .id;
    let other_agent = new_agent(&w.store, other).await;
    w.topup(w.tenant, 10 * IUSD).await;
    w.topup(other, 10 * IUSD).await;
    let q = w.tracker(20 * USD);
    w.spend_as(&q, other, other_agent, 26 * USD).await;
    w.spend(&q, USD).await;
    w.next_month();
    q.rebuild().await.unwrap();
    assert_eq!(q.state(w.tenant).await.unwrap().topup_micros, 10 * USD);
    assert_eq!(q.state(other).await.unwrap().topup_micros, 4 * USD);
}
