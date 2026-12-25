//! Blind acceptance: 租戶的預設 Agent scenarios (store level).

use std::path::Path;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, TenantId};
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
    let id: TenantId = store.operator().create_tenant(name, "o").await.unwrap().id;
    store.tenant(id)
}

async fn mk(ts: &TenantStore, slug: &str) -> AgentKey {
    ts.create_agent(def(slug)).await.unwrap().key
}

#[tokio::test]
async fn first_agent_auto_default_later_ones_do_not_change_it() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    assert_eq!(ts.default_agent().await.unwrap(), None);
    let w = mk(&ts, "w").await;
    assert_eq!(ts.default_agent().await.unwrap(), Some(w));
    let _r = mk(&ts, "r").await;
    assert_eq!(ts.default_agent().await.unwrap(), Some(w));
}

#[tokio::test]
async fn other_tenants_first_agent_does_not_touch_this_tenant() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "A").await;
    let b = tenant(&store, "B").await;
    let wa = mk(&a, "w").await;
    assert_eq!(b.default_agent().await.unwrap(), None);
    let wb = mk(&b, "w").await;
    assert_eq!(a.default_agent().await.unwrap(), Some(wa));
    assert_eq!(b.default_agent().await.unwrap(), Some(wb));
}

#[tokio::test]
async fn owner_unset_then_creating_another_keeps_unset() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let _w = mk(&ts, "w").await;
    ts.set_default_agent(None).await.unwrap();
    let _r = mk(&ts, "r").await;
    assert_eq!(ts.default_agent().await.unwrap(), None);
}

#[tokio::test]
async fn deleting_default_leaves_unset_without_reassign() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let w = mk(&ts, "w").await;
    let _r = mk(&ts, "r").await;
    assert!(ts.delete_agent(w).await.unwrap());
    assert_eq!(ts.default_agent().await.unwrap(), None);
}

#[tokio::test]
async fn deleting_non_default_keeps_default() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let w = mk(&ts, "w").await;
    let r = mk(&ts, "r").await;
    assert!(ts.delete_agent(r).await.unwrap());
    assert_eq!(ts.default_agent().await.unwrap(), Some(w));
}

#[tokio::test]
async fn deleting_all_agents_then_creating_one_makes_it_default_again() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let w = mk(&ts, "w").await;
    assert!(ts.delete_agent(w).await.unwrap());
    assert_eq!(ts.default_agent().await.unwrap(), None);
    // "建立前沒有任何 Agent" and unset: becomes default.
    let n = mk(&ts, "n").await;
    assert_eq!(ts.default_agent().await.unwrap(), Some(n));
}

async fn old_db(dir: &Path) -> (std::path::PathBuf, SqlitePool) {
    let old = dir.join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0012" {
            std::fs::copy(e.path(), old.join(&name)).unwrap();
        }
    }
    let path = dir.join("agents.db");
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
    (path, pool)
}

async fn ins_agent(pool: &SqlitePool, key: &str, tenant: &str, slug: &str, at: &str) {
    sqlx::query(
        "INSERT INTO agents (agent_key, tenant_id, slug, name, model, effort, network,
            instructions, created_at, updated_at)
         VALUES (?, ?, ?, ?, 'm', 'low', 'none', 'i', ?, ?)",
    )
    .bind(key)
    .bind(tenant)
    .bind(slug)
    .bind(slug)
    .bind(at)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn upgrade_backfills_earliest_agent_per_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = old_db(dir.path()).await;
    for t in ["t1", "t2", "t3"] {
        sqlx::query(
            "INSERT INTO tenants (id, name, status, created_at, updated_at)
             VALUES (?, ?, 'active', 'x', 'x')",
        )
        .bind(t)
        .bind(t)
        .execute(&pool)
        .await
        .unwrap();
    }
    // Insert the later one first so insertion order != creation order.
    ins_agent(&pool, "kr", "t1", "r", "2026-01-02T00:00:00Z").await;
    ins_agent(&pool, "kw", "t1", "w", "2026-01-01T00:00:00Z").await;
    ins_agent(&pool, "kx", "t2", "x", "2026-03-01T00:00:00Z").await;
    pool.close().await;

    let _s = Store::open(&path).await.unwrap();
    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    for (t, want) in [("t1", Some("kw")), ("t2", Some("kx")), ("t3", None)] {
        let got: Option<String> =
            sqlx::query_scalar("SELECT default_agent_key FROM tenants WHERE id = ?")
                .bind(t)
                .fetch_one(&raw)
                .await
                .unwrap();
        assert_eq!(got.as_deref(), want, "tenant {t}");
    }
}
