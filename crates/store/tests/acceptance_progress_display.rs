//! Blind acceptance (discord-progress-feedback, agent-management
//! "Agent 的進度顯示設定"): store-level behavior of `progress_display`.

use std::path::Path;
use std::str::FromStr;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, ProgressDisplay, TenantId};
use agents_store::{AgentDefinition, Store, TenantStore};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: "x".into(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

async fn tenant(store: &Store, name: &str) -> TenantStore {
    let id: TenantId = store
        .operator()
        .create_tenant(name, "owner")
        .await
        .unwrap()
        .id;
    store.tenant(id)
}

async fn agent(ts: &TenantStore, slug: &str) -> AgentKey {
    ts.create_agent(def(slug)).await.unwrap().key
}

const ALL: [ProgressDisplay; 4] = [
    ProgressDisplay::Off,
    ProgressDisplay::Delete,
    ProgressDisplay::Collapse,
    ProgressDisplay::Keep,
];

async fn raw_pool(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

#[tokio::test]
async fn new_agent_defaults_to_delete() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let k = agent(&ts, "a1").await;
    assert_eq!(
        ts.progress_display(k).await.unwrap(),
        Some(ProgressDisplay::Delete)
    );
}

#[tokio::test]
async fn round_trip_all_values_leaves_siblings_unchanged() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let k1 = agent(&ts, "a1").await;
    let k2 = agent(&ts, "a2").await;
    for v in ALL {
        assert!(ts.set_progress_display(k1, v).await.unwrap());
        assert_eq!(ts.progress_display(k1).await.unwrap(), Some(v));
        assert_eq!(
            ts.progress_display(k2).await.unwrap(),
            Some(ProgressDisplay::Delete)
        );
    }
}

#[tokio::test]
async fn other_tenant_cannot_read_or_write() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "A").await;
    let b = tenant(&store, "B").await;
    let k = agent(&a, "a1").await;
    a.set_progress_display(k, ProgressDisplay::Keep)
        .await
        .unwrap();
    assert_eq!(b.progress_display(k).await.unwrap(), None);
    assert!(
        !b.set_progress_display(k, ProgressDisplay::Off)
            .await
            .unwrap()
    );
    assert_eq!(
        a.progress_display(k).await.unwrap(),
        Some(ProgressDisplay::Keep)
    );
}

#[test]
fn from_str_accepts_four_and_rejects_others() {
    for (s, v) in [
        ("off", ProgressDisplay::Off),
        ("delete", ProgressDisplay::Delete),
        ("collapse", ProgressDisplay::Collapse),
        ("keep", ProgressDisplay::Keep),
    ] {
        assert_eq!(ProgressDisplay::from_str(s).unwrap(), v);
    }
    for bad in ["", "Delete", "on", "KEEP", " keep", "bogus"] {
        assert!(ProgressDisplay::from_str(bad).is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn db_rejects_raw_invalid_value_and_keeps_old() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let store = Store::open(&path).await.unwrap();
    let raw = raw_pool(&path).await;
    let ts = tenant(&store, "A").await;
    let k = agent(&ts, "a1").await;
    ts.set_progress_display(k, ProgressDisplay::Collapse)
        .await
        .unwrap();
    let res = sqlx::query("UPDATE agents SET progress_display = 'bogus' WHERE agent_key = ?")
        .bind(k.to_string())
        .execute(&raw)
        .await;
    assert!(res.is_err(), "CHECK constraint should reject");
    assert_eq!(
        ts.progress_display(k).await.unwrap(),
        Some(ProgressDisplay::Collapse)
    );
}

#[tokio::test]
async fn pre_existing_agents_default_to_delete_after_migration() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    // Keep only migrations that do not mention progress_display.
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql")
            && !std::fs::read_to_string(e.path())
                .unwrap()
                .contains("progress_display")
        {
            std::fs::copy(e.path(), old.join(&name)).unwrap();
        }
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
    sqlx::query(
        "INSERT INTO tenants (id, name, status, created_at, updated_at)
         VALUES ('t1', 't', 'active', 'x', 'x')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agents (agent_key, tenant_id, slug, name, model, effort, network,
            instructions, created_at, updated_at)
         VALUES ('k1', 't1', 'a', 'A', 'm', 'low', 'none', 'i', 'x', 'x')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let _store = Store::open(&path).await.unwrap();
    let raw = raw_pool(&path).await;
    let v: String =
        sqlx::query_scalar("SELECT progress_display FROM agents WHERE agent_key = 'k1'")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(v, "delete");
}
