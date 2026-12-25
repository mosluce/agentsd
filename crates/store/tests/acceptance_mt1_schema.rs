//! Acceptance (multi-tenancy wave 1, task 3.1): migrating an existing 0002
//! database, and test agents registered under stable slug-derived keys.

use std::path::Path;

use agents_core::AgentKey;
use agents_core::testing::TEST_TENANT_ID;
use agents_core::testing::agent_spec;
use agents_store::Store;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

#[tokio::test]
async fn migrating_a_0002_database_drops_old_tables() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for f in ["0001_initial.sql", "0002_conversations_usage.sql"] {
        std::fs::copy(src.join(f), old.join(f)).unwrap();
    }
    let path = dir.path().join("agents.db");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::migrate::Migrator::new(old.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(tables.iter().any(|t| t == "sessions"));
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(&raw)
            .await
            .unwrap();
    assert!(!tables.iter().any(|t| t == "sessions"));
    for t in [
        "channel_bindings",
        "schedules",
        "schedule_runs",
        "drive_credentials",
        "drive_files",
        "conversations",
        "messages",
        "model_usage",
    ] {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = 'tenant_id'",
        )
        .bind(t)
        .fetch_one(&raw)
        .await
        .unwrap();
        assert_eq!(n, 1, "{t} has no tenant_id");
    }
    store.operator().create_tenant("t", "u").await.unwrap();
}

#[tokio::test]
async fn test_agents_land_in_the_test_tenant_with_stable_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let specs = vec![agent_spec("alpha"), agent_spec("beta")];
    {
        let store = Store::open(&path).await.unwrap();
        agents_store::testing::register_test_agents(&store, &specs)
            .await
            .unwrap();
        agents_store::testing::register_test_agents(&store, &specs)
            .await
            .unwrap();
    }
    let store = Store::open(&path).await.unwrap();
    agents_store::testing::register_test_agents(&store, &specs)
        .await
        .unwrap();
    let ts = store.tenant(TEST_TENANT_ID);
    let keys: Vec<AgentKey> = ts
        .list_agents()
        .await
        .unwrap()
        .iter()
        .map(|r| r.key)
        .collect();
    assert_eq!(keys, vec![specs[0].key, specs[1].key]);
    assert!(ts.agent(specs[0].key).await.is_ok());
    assert_eq!(store.operator().list_tenants().await.unwrap().len(), 1);
    // A test-tenant agent is not reachable from another tenant.
    let other = store.operator().create_tenant("o", "u").await.unwrap();
    assert!(store.tenant(other.id).agent(specs[0].key).await.is_err());
}
