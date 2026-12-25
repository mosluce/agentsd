//! Acceptance tests (multi-tenancy wave 2, track C, round 1): the agent
//! slug snapshot in usage records (design D13, migration 0004).

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId};
use agents_store::{AgentDefinition, Store, UsageRecord};
use chrono::{Duration, Utc};

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: "claude-opus-5-5".into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

fn usage(agent: AgentKey, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        input_tokens: 10,
        output_tokens: 5,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

fn slug_of(rows: &[agents_store::AgentUsage], key: AgentKey) -> Option<String> {
    rows.iter()
        .find(|r| r.agent_key == key)
        .and_then(|r| r.agent_slug.as_ref().map(|s| s.as_str().to_owned()))
}

#[tokio::test]
async fn slug_snapshot_survives_rename_and_delete() {
    let store = Store::open_in_memory().await.unwrap();
    let t = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "T")
        .await
        .unwrap()
        .id;
    let ts = store.tenant(t);
    let key = ts.create_agent(def("assistant")).await.unwrap().key;
    ts.record_usage(&usage(key, 100)).await.unwrap();
    let from = Utc::now() - Duration::hours(1);

    let rows = ts.usage_by_agent(from, Utc::now()).await.unwrap();
    assert_eq!(slug_of(&rows, key).as_deref(), Some("assistant"));

    // Renaming does not rewrite earlier snapshots.
    ts.update_agent(key, def("helper")).await.unwrap().unwrap();
    let rows = ts.usage_by_agent(from, Utc::now()).await.unwrap();
    assert_eq!(slug_of(&rows, key).as_deref(), Some("assistant"));

    // A later call records the new slug, and the latest one is shown.
    ts.record_usage(&usage(key, 100)).await.unwrap();
    let rows = ts.usage_by_agent(from, Utc::now()).await.unwrap();
    assert_eq!(slug_of(&rows, key).as_deref(), Some("helper"));
    assert_eq!(
        rows.iter()
            .find(|r| r.agent_key == key)
            .unwrap()
            .summary
            .calls,
        2
    );

    // Deleting the agent keeps the usage and its slug.
    assert!(ts.delete_agent(key).await.unwrap());
    let rows = ts.usage_by_agent(from, Utc::now()).await.unwrap();
    assert_eq!(slug_of(&rows, key).as_deref(), Some("helper"));
    let op_rows = store
        .operator()
        .usage_by_agent(t, from, Utc::now())
        .await
        .unwrap();
    assert!(!op_rows.is_empty());
}

#[tokio::test]
async fn slug_snapshot_is_tenant_scoped() {
    let store = Store::open_in_memory().await.unwrap();
    let a = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "A")
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "B")
        .await
        .unwrap()
        .id;
    let ka = store
        .tenant(a)
        .create_agent(def("secret-project"))
        .await
        .unwrap()
        .key;
    let kb = store
        .tenant(b)
        .create_agent(def("assistant"))
        .await
        .unwrap()
        .key;
    // A usage row recorded under B with A's agent key must not pick up A's
    // slug (no cross-tenant lookup).
    store.tenant(b).record_usage(&usage(ka, 1)).await.unwrap();
    store.tenant(b).record_usage(&usage(kb, 1)).await.unwrap();
    let from = Utc::now() - Duration::hours(1);
    let rows = store
        .tenant(b)
        .usage_by_agent(from, Utc::now())
        .await
        .unwrap();
    assert_eq!(slug_of(&rows, ka), None);
    assert_eq!(slug_of(&rows, kb).as_deref(), Some("assistant"));
    // A sees none of B's rows.
    let rows_a = store
        .tenant(a)
        .usage_by_agent(from, Utc::now())
        .await
        .unwrap();
    assert!(rows_a.is_empty());
}
