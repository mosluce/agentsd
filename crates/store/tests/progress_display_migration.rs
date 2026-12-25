//! Migration 0011 on a database that already has agents: they get the
//! default `progress_display` of 'delete'.

use std::path::Path;

use agents_store::Store;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

#[tokio::test]
async fn migrating_a_db_with_agents_defaults_progress_display_to_delete() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0011" {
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
    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let v: String =
        sqlx::query_scalar("SELECT progress_display FROM agents WHERE agent_key = 'k1'")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(v, "delete");
}
