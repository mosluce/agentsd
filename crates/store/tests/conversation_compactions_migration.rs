//! conversation-compaction, migration 0022: `model_usage.call_kind` (existing
//! rows are `turn`) and the `conversation_compactions` table.

use std::path::{Path, PathBuf};

use agents_core::{AgentKey, RunId, TenantId};
use agents_store::{CallKind, Store, UsageMeta, UsageRecord};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

async fn db_before_0022(dir: &Path) -> (PathBuf, SqlitePool) {
    let old = dir.join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0022" {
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

fn record(agent: AgentKey) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: "bedrock".to_owned(),
        model: "claude-sonnet-5".to_owned(),
        input_tokens: 10,
        output_tokens: 5,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: 100,
    }
}

#[tokio::test]
async fn existing_usage_rows_become_turns_and_compaction_calls_are_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_before_0022(dir.path()).await;
    let tenant = TenantId::random();
    let agent = AgentKey::random();
    sqlx::query(
        "INSERT INTO tenants (id, name, status, created_at, updated_at)
         VALUES (?, 't', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .bind(tenant.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO model_usage
            (created_at, tenant_id, agent_key, run_id, provider, model, input_tokens,
             output_tokens, cache_creation_tokens, cache_read_tokens, cost_micros,
             credential_source, priced)
         VALUES ('2026-11-01T00:00:00Z', ?, ?, 'r', 'bedrock', 'm', 1, 1, 0, 0, 1,
                 'platform', 1)",
    )
    .bind(tenant.to_string())
    .bind(agent.to_string())
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let ts = store.tenant(tenant);
    ts.record_usage(&record(agent)).await.unwrap();
    ts.record_usage_with(&record(agent), UsageMeta::default())
        .await
        .unwrap();
    ts.record_usage_kind(&record(agent), UsageMeta::default(), CallKind::Compaction)
        .await
        .unwrap();

    let raw = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .foreign_keys(true),
    )
    .await
    .unwrap();
    let kinds: Vec<String> = sqlx::query_scalar("SELECT call_kind FROM model_usage ORDER BY id")
        .fetch_all(&raw)
        .await
        .unwrap();
    assert_eq!(kinds, ["turn", "turn", "turn", "compaction"]);

    // The CHECK constraint rejects other values.
    let bad = sqlx::query("UPDATE model_usage SET call_kind = 'other' WHERE id = 1")
        .execute(&raw)
        .await;
    assert!(bad.is_err());

    // The table exists and starts empty.
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM conversation_compactions")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(n, 0);
}
