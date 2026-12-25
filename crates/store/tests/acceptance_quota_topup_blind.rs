//! Blind acceptance tests for tenant-quota-topup (usage-metering delta):
//! the top-up ledger, corrections and monthly settlement, derived from the
//! spec only.

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId};
use agents_store::usage::next_month_start;
use agents_store::{
    AgentDefinition, CredentialSource, QuotaEntryKind, Store, StoreError, UsageMeta, UsageRecord,
    month_label,
};
use chrono::{Duration, Utc};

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

async fn tenant_with_agent(store: &Store, name: &str) -> (TenantId, AgentKey) {
    let tenant = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), name)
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
    (tenant, agent)
}

async fn spend(store: &Store, tenant: TenantId, agent: AgentKey, cost: u64) {
    store
        .tenant(tenant)
        .record_usage(&usage(agent, cost))
        .await
        .unwrap();
}

async fn balance(store: &Store, tenant: TenantId) -> u64 {
    store
        .tenant(tenant)
        .topup_balance()
        .await
        .unwrap()
        .balance_micros
}

fn next_month() -> chrono::DateTime<Utc> {
    next_month_start(Utc::now()) + Duration::minutes(1)
}

#[tokio::test]
async fn topup_is_recorded_with_note_and_returns_new_balance() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = tenant_with_agent(&store, "A").await;
    assert_eq!(
        store.tenant(a).topup_balance().await.unwrap(),
        agents_store::TopupBalance {
            balance_micros: 0,
            has_entries: false
        }
    );
    let new = store
        .operator()
        .add_quota_entry(a, 10 * IUSD, "11 月加購")
        .await
        .unwrap();
    assert_eq!(new, Some(10 * USD));
    let b = store.tenant(a).topup_balance().await.unwrap();
    assert_eq!(b.balance_micros, 10 * USD);
    assert!(b.has_entries);
    let ledger = store.tenant(a).quota_ledger().await.unwrap();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].kind, QuotaEntryKind::Topup);
    assert_eq!(ledger[0].amount_micros, 10 * IUSD);
    assert_eq!(ledger[0].note.as_deref(), Some("11 月加購"));
    assert_eq!(ledger[0].month, None);
}

#[tokio::test]
async fn topups_accumulate_and_belong_to_one_tenant_only() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = tenant_with_agent(&store, "A").await;
    let (b, _) = tenant_with_agent(&store, "B").await;
    store
        .operator()
        .add_quota_entry(a, 10 * IUSD, "x")
        .await
        .unwrap();
    let r = store
        .operator()
        .add_quota_entry(a, 5 * IUSD, "y")
        .await
        .unwrap();
    assert_eq!(r, Some(15 * USD));
    assert_eq!(balance(&store, a).await, 15 * USD);
    assert_eq!(balance(&store, b).await, 0);
    assert!(!store.tenant(b).topup_balance().await.unwrap().has_entries);
    assert!(store.tenant(b).quota_ledger().await.unwrap().is_empty());
}

/// "更正加購": 100 then -90 with a note → balance drops by 90.
#[tokio::test]
async fn correction_reduces_the_balance() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = tenant_with_agent(&store, "A").await;
    store
        .operator()
        .add_quota_entry(a, 100 * IUSD, "typo")
        .await
        .unwrap();
    let r = store
        .operator()
        .add_quota_entry(a, -90 * IUSD, "should have been 10")
        .await
        .unwrap();
    assert_eq!(r, Some(10 * USD));
    let ledger = store.tenant(a).quota_ledger().await.unwrap();
    assert_eq!(ledger.len(), 2);
    assert_eq!(ledger[1].kind, QuotaEntryKind::Adjust);
    assert_eq!(ledger[1].amount_micros, -90 * IUSD);
    assert_eq!(ledger[1].note.as_deref(), Some("should have been 10"));
}

/// "更正不能讓餘額為負": balance 5, correction -10 → refused, balance 5.
#[tokio::test]
async fn correction_below_zero_is_refused() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = tenant_with_agent(&store, "A").await;
    store
        .operator()
        .add_quota_entry(a, 5 * IUSD, "x")
        .await
        .unwrap();
    let err = store
        .operator()
        .add_quota_entry(a, -10 * IUSD, "too much")
        .await;
    assert!(err.is_err(), "{err:?}");
    assert_eq!(balance(&store, a).await, 5 * USD);
    assert_eq!(store.tenant(a).quota_ledger().await.unwrap().len(), 1);
    // Exactly to zero is fine.
    let r = store
        .operator()
        .add_quota_entry(a, -5 * IUSD, "refund")
        .await
        .unwrap();
    assert_eq!(r, Some(0));
}

#[tokio::test]
async fn correction_without_any_topup_is_refused() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = tenant_with_agent(&store, "A").await;
    assert!(store.operator().add_quota_entry(a, -1, "x").await.is_err());
    assert!(store.tenant(a).quota_ledger().await.unwrap().is_empty());
}

#[tokio::test]
async fn note_is_required() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = tenant_with_agent(&store, "A").await;
    for note in ["", "   "] {
        let r = store.operator().add_quota_entry(a, 10 * IUSD, note).await;
        assert!(
            matches!(r, Err(StoreError::InvalidArgument(_))),
            "{note:?}: {r:?}"
        );
    }
    assert!(store.tenant(a).quota_ledger().await.unwrap().is_empty());
    assert_eq!(balance(&store, a).await, 0);
}

#[tokio::test]
async fn zero_amount_is_neither_topup_nor_correction() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = tenant_with_agent(&store, "A").await;
    let r = store.operator().add_quota_entry(a, 0, "nothing").await;
    assert!(r.is_err(), "{r:?}");
    assert!(store.tenant(a).quota_ledger().await.unwrap().is_empty());
}

#[tokio::test]
async fn unknown_tenant_writes_nothing() {
    let store = Store::open_in_memory().await.unwrap();
    let ghost = TenantId::random();
    let r = store
        .operator()
        .add_quota_entry(ghost, 10 * IUSD, "x")
        .await
        .unwrap();
    assert_eq!(r, None);
    assert!(store.tenant(ghost).quota_ledger().await.unwrap().is_empty());
}

/// "月底結算": quota 20, balance 30, month spend 32 → settle 12, balance 18.
#[tokio::test]
async fn month_end_settlement_takes_the_overflow() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, agent) = tenant_with_agent(&store, "A").await;
    store
        .operator()
        .add_quota_entry(a, 30 * IUSD, "x")
        .await
        .unwrap();
    spend(&store, a, agent, 20 * USD).await;
    spend(&store, a, agent, 12 * USD).await;

    // The month is not closed yet: nothing settled, balance untouched.
    let n = store
        .tenant(a)
        .settle_quota_months(Utc::now(), 20 * USD)
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert_eq!(balance(&store, a).await, 30 * USD);

    let n = store
        .tenant(a)
        .settle_quota_months(next_month(), 20 * USD)
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(balance(&store, a).await, 18 * USD);
    let ledger = store.tenant(a).quota_ledger().await.unwrap();
    let settlements: Vec<_> = ledger
        .iter()
        .filter(|e| e.kind == QuotaEntryKind::Settlement)
        .collect();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].amount_micros, -12 * IUSD);
    assert_eq!(
        settlements[0].month.as_deref(),
        Some(&*month_label(Utc::now()))
    );
}

/// "超出部分大於餘額": overflow 10.4 against balance 10 → settle 10, balance 0.
#[tokio::test]
async fn settlement_is_capped_at_the_balance() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, agent) = tenant_with_agent(&store, "A").await;
    store
        .operator()
        .add_quota_entry(a, 10 * IUSD, "x")
        .await
        .unwrap();
    spend(&store, a, agent, 30_400_000).await;
    store
        .tenant(a)
        .settle_quota_months(next_month(), 20 * USD)
        .await
        .unwrap();
    let b = store.tenant(a).topup_balance().await.unwrap();
    assert_eq!(b.balance_micros, 0);
    assert!(b.has_entries);
    let s: Vec<_> = store
        .tenant(a)
        .quota_ledger()
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == QuotaEntryKind::Settlement)
        .collect();
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].amount_micros, -10 * IUSD);
}

/// "加購跨月保留": spend under the monthly quota leaves the top-up intact.
#[tokio::test]
async fn unused_topup_carries_over() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, agent) = tenant_with_agent(&store, "A").await;
    store
        .operator()
        .add_quota_entry(a, 10 * IUSD, "x")
        .await
        .unwrap();
    spend(&store, a, agent, 19 * USD).await;
    store
        .tenant(a)
        .settle_quota_months(next_month(), 20 * USD)
        .await
        .unwrap();
    assert_eq!(balance(&store, a).await, 10 * USD);
    // Exactly at the quota: still nothing taken.
    let store = Store::open_in_memory().await.unwrap();
    let (a, agent) = tenant_with_agent(&store, "A").await;
    store
        .operator()
        .add_quota_entry(a, 10 * IUSD, "x")
        .await
        .unwrap();
    spend(&store, a, agent, 20 * USD).await;
    store
        .tenant(a)
        .settle_quota_months(next_month(), 20 * USD)
        .await
        .unwrap();
    assert_eq!(balance(&store, a).await, 10 * USD);
}

/// "平台重啟不重複結算" and "同一月份只結算一次": repeated settlement calls,
/// a reopened store and a clock moved further ahead never settle a month
/// twice.
#[tokio::test]
async fn settlement_is_once_per_month_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let a;
    {
        let store = Store::open(&path).await.unwrap();
        let (t, agent) = tenant_with_agent(&store, "A").await;
        a = t;
        store
            .operator()
            .add_quota_entry(a, 30 * IUSD, "x")
            .await
            .unwrap();
        spend(&store, a, agent, 32 * USD).await;
        let n = store
            .tenant(a)
            .settle_quota_months(next_month(), 20 * USD)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let n = store
            .tenant(a)
            .settle_quota_months(next_month(), 20 * USD)
            .await
            .unwrap();
        assert_eq!(n, 0);
        assert_eq!(balance(&store, a).await, 18 * USD);
    }
    let store = Store::open(&path).await.unwrap();
    let n = store
        .tenant(a)
        .settle_quota_months(next_month(), 20 * USD)
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert_eq!(balance(&store, a).await, 18 * USD);
    // Two months on: the empty month in between costs nothing.
    let later = next_month_start(next_month()) + Duration::days(3);
    store
        .tenant(a)
        .settle_quota_months(later, 20 * USD)
        .await
        .unwrap();
    assert_eq!(balance(&store, a).await, 18 * USD);
    let this_month = month_label(Utc::now());
    let settled_this_month = store
        .tenant(a)
        .quota_ledger()
        .await
        .unwrap()
        .into_iter()
        .filter(|e| {
            e.kind == QuotaEntryKind::Settlement && e.month.as_deref() == Some(&*this_month)
        })
        .count();
    assert_eq!(settled_this_month, 1);
    // A different quota passed later does not re-settle the month either.
    store.tenant(a).settle_quota_months(later, 0).await.unwrap();
    assert_eq!(balance(&store, a).await, 18 * USD);
}

/// Settlement only applies to tenants with ledger rows.
#[tokio::test]
async fn tenant_without_topups_is_not_settled() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, agent) = tenant_with_agent(&store, "A").await;
    spend(&store, a, agent, 50 * USD).await;
    let n = store
        .tenant(a)
        .settle_quota_months(next_month(), 20 * USD)
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert!(store.tenant(a).quota_ledger().await.unwrap().is_empty());
    let b = store.tenant(a).topup_balance().await.unwrap();
    assert_eq!((b.balance_micros, b.has_entries), (0, false));
}

/// Tenant-key usage is not platform spend and is not settled.
#[tokio::test]
async fn tenant_key_usage_is_not_settled() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, agent) = tenant_with_agent(&store, "A").await;
    store
        .operator()
        .add_quota_entry(a, 10 * IUSD, "x")
        .await
        .unwrap();
    spend(&store, a, agent, 25 * USD).await;
    store
        .tenant(a)
        .record_usage_with(
            &usage(agent, 100 * USD),
            UsageMeta {
                source: CredentialSource::Tenant,
                priced: true,
            },
        )
        .await
        .unwrap();
    store
        .tenant(a)
        .settle_quota_months(next_month(), 20 * USD)
        .await
        .unwrap();
    assert_eq!(balance(&store, a).await, 5 * USD);
}

/// Settlement is per tenant: another tenant's spend does not touch A.
#[tokio::test]
async fn settlement_is_per_tenant() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = tenant_with_agent(&store, "A").await;
    let (b, agent_b) = tenant_with_agent(&store, "B").await;
    store
        .operator()
        .add_quota_entry(a, 10 * IUSD, "x")
        .await
        .unwrap();
    store
        .operator()
        .add_quota_entry(b, 10 * IUSD, "x")
        .await
        .unwrap();
    spend(&store, b, agent_b, 25 * USD).await;
    for t in [a, b] {
        store
            .tenant(t)
            .settle_quota_months(next_month(), 20 * USD)
            .await
            .unwrap();
    }
    assert_eq!(balance(&store, a).await, 10 * USD);
    assert_eq!(balance(&store, b).await, 5 * USD);
}

/// After a settlement the correction limit is the settled balance.
#[tokio::test]
async fn correction_after_settlement_respects_settled_balance() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, agent) = tenant_with_agent(&store, "A").await;
    store
        .operator()
        .add_quota_entry(a, 30 * IUSD, "x")
        .await
        .unwrap();
    spend(&store, a, agent, 32 * USD).await;
    store
        .tenant(a)
        .settle_quota_months(next_month(), 20 * USD)
        .await
        .unwrap();
    assert!(
        store
            .operator()
            .add_quota_entry(a, -20 * IUSD, "x")
            .await
            .is_err()
    );
    assert_eq!(balance(&store, a).await, 18 * USD);
    assert_eq!(
        store
            .operator()
            .add_quota_entry(a, -18 * IUSD, "x")
            .await
            .unwrap(),
        Some(0)
    );
}

/// Months before the first ledger row are never settled: overflow spent in
/// a month before the tenant first topped up is not taken from the top-up.
#[tokio::test]
async fn months_before_first_topup_are_not_settled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let store = Store::open(&path).await.unwrap();
    let (a, agent) = tenant_with_agent(&store, "A").await;
    spend(&store, a, agent, 50 * USD).await;
    // Move that usage into the previous month, directly in the database.
    let prev = agents_store::usage::month_start(Utc::now()) - Duration::days(3);
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("UPDATE model_usage SET created_at = ?")
        .bind(prev)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    // Sanity: the store now sees no spend this month.
    store
        .operator()
        .add_quota_entry(a, 10 * IUSD, "x")
        .await
        .unwrap();
    store
        .tenant(a)
        .settle_quota_months(next_month(), 20 * USD)
        .await
        .unwrap();
    assert_eq!(balance(&store, a).await, 10 * USD);
    let prev_label = month_label(prev);
    assert!(
        store
            .tenant(a)
            .quota_ledger()
            .await
            .unwrap()
            .iter()
            .all(|e| e.month.as_deref() != Some(&*prev_label))
    );
}
