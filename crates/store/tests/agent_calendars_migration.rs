//! gcal-multi-calendar, migration 0021: `agent_calendars` becomes one row
//! per (agent, calendar) with one default; existing dedicated calendars
//! become their agent's default.

use std::path::{Path, PathBuf};

use agents_core::{AgentKey, TenantId};
use agents_store::{CalendarInsert, Store};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

async fn db_before_0021(dir: &Path) -> (PathBuf, SqlitePool) {
    let old = dir.join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0021" {
            std::fs::copy(e.path(), old.join(&name)).unwrap();
        }
    }
    let path = dir.join("agents.db");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(true),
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

#[tokio::test]
async fn existing_calendars_become_defaults_and_more_can_be_added() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_before_0021(dir.path()).await;
    let tenant = TenantId::random();
    let with_cal = AgentKey::random();
    let without = AgentKey::random();
    sqlx::query(
        "INSERT INTO tenants (id, name, status, created_at, updated_at)
         VALUES (?, 't', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .bind(tenant.to_string())
    .execute(&pool)
    .await
    .unwrap();
    for (key, slug) in [(with_cal, "a"), (without, "b")] {
        sqlx::query(
            "INSERT INTO agents (agent_key, tenant_id, slug, name, model, effort, network,
                instructions, created_at, updated_at)
             VALUES (?, ?, ?, 'A', 'm', 'low', 'none', 'i',
                '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(key.to_string())
        .bind(tenant.to_string())
        .bind(slug)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO agent_calendars (agent_key, tenant_id, calendar_id, summary, created_at, updated_at)
         VALUES (?, ?, 'old@group.calendar.google.com', 'oh my agent · A',
                 '2026-11-05T00:00:00Z', '2026-11-08T00:00:00Z')",
    )
    .bind(with_cal.to_string())
    .bind(tenant.to_string())
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let ts = store.tenant(tenant);
    let a = ts.agent(with_cal).await.unwrap();
    let cals = a.agent_calendars().await.unwrap();
    assert_eq!(cals.len(), 1);
    assert_eq!(cals[0].calendar_id, "old@group.calendar.google.com");
    assert_eq!(cals[0].summary, "oh my agent · A");
    assert!(cals[0].is_default);

    // A second calendar is not the default.
    assert_eq!(
        a.insert_agent_calendar("new@group", "專案 X")
            .await
            .unwrap(),
        CalendarInsert::Inserted { is_default: false }
    );
    let b = ts.agent(without).await.unwrap();
    assert!(b.agent_calendars().await.unwrap().is_empty());

    // Deleting the agent still cascades.
    let raw = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .foreign_keys(true),
    )
    .await
    .unwrap();
    sqlx::query("DELETE FROM agents WHERE agent_key = ?")
        .bind(with_cal.to_string())
        .execute(&raw)
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_calendars")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(n, 0);
}
