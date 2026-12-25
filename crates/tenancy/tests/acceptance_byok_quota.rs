//! Blind acceptance (tenant-byok-providers, usage-metering 每租戶月度額度 /
//! 租戶 Key 的成本不計入額度; design D7): the monthly spend counts only
//! platform-source usage.

use std::sync::{Arc, Mutex};

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId};
use agents_store::{AgentDefinition, CredentialSource, Store, UsageMeta, UsageRecord};
use agents_tenancy::{Now, QuotaTracker};
use chrono::{DateTime, Utc};

const USD: u64 = 1_000_000;

fn record(agent: AgentKey, provider: &str, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: provider.into(),
        model: "m".into(),
        input_tokens: 10,
        output_tokens: 10,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

async fn world() -> (Store, TenantId, AgentKey) {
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
            model: "gpt-6.1-sol".into(),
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
    (store, tenant, agent)
}

fn tracker(store: &Store, quota: u64) -> QuotaTracker {
    let clock: Arc<Mutex<DateTime<Utc>>> = Arc::new(Mutex::new(Utc::now()));
    let now: Now = Arc::new(move || *clock.lock().unwrap());
    QuotaTracker::with_clock(store.clone(), quota, now)
}

fn meta(source: CredentialSource) -> UsageMeta {
    UsageMeta {
        source,
        priced: true,
    }
}

/// 租戶 Key 的成本不計入額度: $10 platform + $300 own key, quota $50 →
/// spent $10, not exhausted (both on a lazy load and after a rebuild).
#[tokio::test]
async fn tenant_key_cost_is_not_counted_toward_the_monthly_quota() {
    let (store, tenant, agent) = world().await;
    let ts = store.tenant(tenant);
    ts.record_usage_with(
        &record(agent, "anthropic", 10 * USD),
        meta(CredentialSource::Platform),
    )
    .await
    .unwrap();
    ts.record_usage_with(
        &record(agent, "openai", 300 * USD),
        meta(CredentialSource::Tenant),
    )
    .await
    .unwrap();

    let q = tracker(&store, 50 * USD);
    let state = q.state(tenant).await.unwrap();
    assert_eq!(state.spent_micros, 10 * USD);
    assert_eq!(state.quota_micros, 50 * USD);
    assert!(!state.exhausted());
    assert!(!q.exhausted(tenant).await);

    let q2 = tracker(&store, 50 * USD);
    q2.rebuild().await.unwrap();
    assert_eq!(q2.state(tenant).await.unwrap().spent_micros, 10 * USD);
}

/// Only platform usage can exhaust the quota.
#[tokio::test]
async fn platform_usage_alone_exhausts_the_quota() {
    let (store, tenant, agent) = world().await;
    let ts = store.tenant(tenant);
    ts.record_usage_with(
        &record(agent, "openai", 49 * USD),
        meta(CredentialSource::Tenant),
    )
    .await
    .unwrap();
    assert!(!tracker(&store, 50 * USD).exhausted(tenant).await);
    // `record_usage` records a priced platform call.
    ts.record_usage(&record(agent, "anthropic", 50 * USD))
        .await
        .unwrap();
    let state = tracker(&store, 50 * USD).state(tenant).await.unwrap();
    assert_eq!(state.spent_micros, 50 * USD);
    assert!(state.exhausted());
}
