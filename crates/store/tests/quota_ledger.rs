//! tenant-quota-topup tasks 1.2–1.4: the top-up ledger, operator entries
//! and monthly settlement.

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId};
use agents_store::usage::next_month_start;
use agents_store::{
    AgentDefinition, QuotaEntryKind, Store, StoreError, TenantEventKind, UsageRecord, month_label,
};
use chrono::{Duration, Utc};

const USD: i64 = 1_000_000;

async fn tenant(store: &Store, name: &str) -> (TenantId, AgentKey) {
    // Ownerless: an account of its own, calendar-month cycles (billing-accounts).
    let id = store
        .operator()
        .ensure_tenant(TenantId::random(), name)
        .await
        .unwrap()
        .id;
    let key = store
        .tenant(id)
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
    (id, key)
}

async fn spend(store: &Store, t: TenantId, agent: AgentKey, micros: i64) {
    store
        .tenant(t)
        .record_usage(&UsageRecord {
            agent_key: agent,
            conversation_id: None,
            run_id: RunId::new(),
            provider: "anthropic".into(),
            model: "m".into(),
            input_tokens: 1,
            output_tokens: 1,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            cost_micros: u64::try_from(micros).unwrap(),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn topup_and_correction_update_the_balance_and_notify() {
    let store = Store::open_in_memory().await.unwrap();
    let (t, _) = tenant(&store, "A").await;
    let (other, _) = tenant(&store, "B").await;
    let op = store.operator();
    let cursor = op.latest_event_id().await.unwrap();

    assert_eq!(
        op.add_quota_entry(t, 100 * USD, "  11 月加購  ")
            .await
            .unwrap(),
        Some(100_000_000)
    );
    assert_eq!(
        op.add_quota_entry(t, -90 * USD, "應為 10").await.unwrap(),
        Some(10_000_000)
    );

    let bal = store.tenant(t).topup_balance().await.unwrap();
    assert_eq!(bal.balance_micros, 10_000_000);
    assert!(bal.has_entries);
    let none = store.tenant(other).topup_balance().await.unwrap();
    assert_eq!(none.balance_micros, 0);
    assert!(!none.has_entries);

    let ledger = store.tenant(t).quota_ledger().await.unwrap();
    assert_eq!(ledger.len(), 2);
    assert_eq!(ledger[0].kind, QuotaEntryKind::Topup);
    assert_eq!(ledger[0].note.as_deref(), Some("11 月加購"));
    assert_eq!(ledger[1].kind, QuotaEntryKind::Adjust);
    assert_eq!(ledger[1].amount_micros, -90 * USD);
    assert!(store.tenant(other).quota_ledger().await.unwrap().is_empty());

    let events = op.events_after(cursor, 10).await.unwrap();
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|e| e.tenant_id == t && e.kind == TenantEventKind::QuotaChanged)
    );
}

#[tokio::test]
async fn invalid_entries_are_refused_without_writing() {
    let store = Store::open_in_memory().await.unwrap();
    let (t, _) = tenant(&store, "A").await;
    let op = store.operator();
    op.add_quota_entry(t, 5 * USD, "start").await.unwrap();
    let cursor = op.latest_event_id().await.unwrap();

    // Correction below 0.
    assert!(matches!(
        op.add_quota_entry(t, -10 * USD, "too much").await,
        Err(StoreError::InvalidArgument(_))
    ));
    // Missing / blank / too long note, zero amount.
    for (amount, note) in [
        (USD, ""),
        (USD, "   "),
        (USD, &"x".repeat(201) as &str),
        (0, "zero"),
    ] {
        assert!(matches!(
            op.add_quota_entry(t, amount, note).await,
            Err(StoreError::InvalidArgument(_))
        ));
    }
    // 200 characters is fine.
    op.add_quota_entry(t, USD, &"字".repeat(200)).await.unwrap();
    // Unknown tenant.
    assert_eq!(
        op.add_quota_entry(TenantId::random(), USD, "x")
            .await
            .unwrap(),
        None
    );

    let ledger = store.tenant(t).quota_ledger().await.unwrap();
    assert_eq!(ledger.len(), 2);
    assert_eq!(
        store
            .tenant(t)
            .topup_balance()
            .await
            .unwrap()
            .balance_micros,
        6_000_000
    );
    assert_eq!(op.events_after(cursor, 10).await.unwrap().len(), 1);
}

/// usage-metering「月底結算」: quota 20, balance 30, spend 32 → 12 taken.
#[tokio::test]
async fn month_end_settlement_takes_the_overflow() {
    let store = Store::open_in_memory().await.unwrap();
    let (t, a) = tenant(&store, "A").await;
    store
        .operator()
        .add_quota_entry(t, 30 * USD, "x")
        .await
        .unwrap();
    spend(&store, t, a, 32 * USD).await;
    let ts = store.tenant(t);

    // Within the month nothing is settled.
    assert_eq!(
        ts.settle_quota_months(Utc::now(), 20_000_000)
            .await
            .unwrap(),
        0
    );

    let next = next_month_start(Utc::now()) + Duration::minutes(1);
    assert_eq!(ts.settle_quota_months(next, 20_000_000).await.unwrap(), 1);
    assert_eq!(ts.topup_balance().await.unwrap().balance_micros, 18_000_000);
    let last = ts.quota_ledger().await.unwrap().pop().unwrap();
    assert_eq!(last.kind, QuotaEntryKind::Settlement);
    assert_eq!(last.amount_micros, -12 * USD);
    assert_eq!(last.month, Some(month_label(Utc::now())));

    // usage-metering「平台重啟不重複結算」.
    assert_eq!(ts.settle_quota_months(next, 20_000_000).await.unwrap(), 0);
    assert_eq!(ts.topup_balance().await.unwrap().balance_micros, 18_000_000);
}

/// usage-metering「超出部分大於餘額」: capped at the balance.
#[tokio::test]
async fn settlement_is_capped_at_the_balance() {
    let store = Store::open_in_memory().await.unwrap();
    let (t, a) = tenant(&store, "A").await;
    store
        .operator()
        .add_quota_entry(t, 10 * USD, "x")
        .await
        .unwrap();
    spend(&store, t, a, 30_400_000).await;
    let ts = store.tenant(t);
    let next = next_month_start(Utc::now()) + Duration::minutes(1);
    ts.settle_quota_months(next, 20_000_000).await.unwrap();
    assert_eq!(ts.topup_balance().await.unwrap().balance_micros, 0);
    assert_eq!(
        ts.quota_ledger()
            .await
            .unwrap()
            .pop()
            .unwrap()
            .amount_micros,
        -10 * USD
    );
}

#[tokio::test]
async fn month_without_overflow_settles_at_zero_and_skips_gaps_once() {
    let store = Store::open_in_memory().await.unwrap();
    let (t, a) = tenant(&store, "A").await;
    store
        .operator()
        .add_quota_entry(t, 10 * USD, "x")
        .await
        .unwrap();
    spend(&store, t, a, 5 * USD).await;
    let ts = store.tenant(t);
    // Three months later: this month and the two empty ones are settled.
    let mut later = Utc::now();
    for _ in 0..3 {
        later = next_month_start(later);
    }
    assert_eq!(ts.settle_quota_months(later, 20_000_000).await.unwrap(), 3);
    assert_eq!(ts.topup_balance().await.unwrap().balance_micros, 10_000_000);
    assert!(
        ts.quota_ledger()
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == QuotaEntryKind::Settlement)
            .all(|e| e.amount_micros == 0)
    );
}

#[tokio::test]
async fn tenant_without_topups_is_never_settled() {
    let store = Store::open_in_memory().await.unwrap();
    let (t, a) = tenant(&store, "A").await;
    spend(&store, t, a, 50 * USD).await;
    let ts = store.tenant(t);
    let next = next_month_start(Utc::now()) + Duration::minutes(1);
    assert_eq!(ts.settle_quota_months(next, 20_000_000).await.unwrap(), 0);
    assert!(ts.quota_ledger().await.unwrap().is_empty());
}

#[tokio::test]
async fn settlement_is_per_tenant() {
    let store = Store::open_in_memory().await.unwrap();
    let (t, a) = tenant(&store, "A").await;
    let (u, b) = tenant(&store, "B").await;
    let op = store.operator();
    op.add_quota_entry(t, 10 * USD, "x").await.unwrap();
    op.add_quota_entry(u, 10 * USD, "x").await.unwrap();
    spend(&store, t, a, 25 * USD).await;
    spend(&store, u, b, USD).await;
    let next = next_month_start(Utc::now()) + Duration::minutes(1);
    store
        .tenant(t)
        .settle_quota_months(next, 20_000_000)
        .await
        .unwrap();
    store
        .tenant(u)
        .settle_quota_months(next, 20_000_000)
        .await
        .unwrap();
    assert_eq!(
        store
            .tenant(t)
            .topup_balance()
            .await
            .unwrap()
            .balance_micros,
        5_000_000
    );
    assert_eq!(
        store
            .tenant(u)
            .topup_balance()
            .await
            .unwrap()
            .balance_micros,
        10_000_000
    );
}
