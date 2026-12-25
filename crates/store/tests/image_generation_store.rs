//! image-generation task 4.1: the per-agent toggle (default off, switchable,
//! isolated between tenants) and migration 0025 (existing `model_usage`
//! rows are kept; the `image_generation` call kind and the image token
//! columns are accepted).

use std::path::{Path, PathBuf};

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId};
use agents_store::{AgentDefinition, ImageTokens, Store, TenantStore, UsageMeta, UsageRecord};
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

fn image_record(agent: AgentKey) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: "openai".to_owned(),
        model: "gpt-image-2.6".to_owned(),
        input_tokens: 100,
        output_tokens: 4000,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: 128_500,
    }
}

#[tokio::test]
async fn new_agents_read_off_and_the_toggle_switches() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let key = ts.create_agent(def("writer")).await.unwrap().key;
    assert_eq!(ts.image_generation_enabled(key).await.unwrap(), Some(false));

    assert!(ts.set_image_generation_enabled(key, true).await.unwrap());
    assert_eq!(ts.image_generation_enabled(key).await.unwrap(), Some(true));
    assert!(ts.set_image_generation_enabled(key, false).await.unwrap());
    assert_eq!(ts.image_generation_enabled(key).await.unwrap(), Some(false));
}

#[tokio::test]
async fn an_unknown_agent_has_no_toggle() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let ghost = AgentKey::random();
    assert_eq!(ts.image_generation_enabled(ghost).await.unwrap(), None);
    assert!(!ts.set_image_generation_enabled(ghost, true).await.unwrap());
    assert_eq!(ts.image_generation_enabled(ghost).await.unwrap(), None);
}

#[tokio::test]
async fn tenants_cannot_read_or_change_each_others_toggle() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "A").await;
    let b = tenant(&store, "B").await;
    let key_a = a.create_agent(def("writer")).await.unwrap().key;
    let key_b = b.create_agent(def("writer")).await.unwrap().key;
    assert_ne!(key_a, key_b);

    // B addresses A's agent: invisible and untouched.
    assert_eq!(b.image_generation_enabled(key_a).await.unwrap(), None);
    assert!(!b.set_image_generation_enabled(key_a, true).await.unwrap());
    assert_eq!(
        a.image_generation_enabled(key_a).await.unwrap(),
        Some(false)
    );

    // Turning A's on leaves B's agent of the same slug off.
    assert!(a.set_image_generation_enabled(key_a, true).await.unwrap());
    assert_eq!(a.image_generation_enabled(key_a).await.unwrap(), Some(true));
    assert_eq!(
        b.image_generation_enabled(key_b).await.unwrap(),
        Some(false)
    );
}

async fn db_before_0025(dir: &Path) -> (PathBuf, SqlitePool) {
    let old = dir.join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0025" {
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
async fn migration_keeps_usage_rows_and_accepts_image_calls() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_before_0025(dir.path()).await;
    let tenant_id = TenantId::random();
    let agent = AgentKey::random();
    sqlx::query(
        "INSERT INTO tenants (id, name, status, created_at, updated_at)
         VALUES (?, 't', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .bind(tenant_id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    // The image call below is stamped with the real clock, so the old rows
    // and the month queried must use it too (a fixed date broke once the
    // calendar moved past that month).
    let now = chrono::Utc::now();
    for (kind, tokens) in [("turn", 11_i64), ("compaction", 22)] {
        sqlx::query(
            "INSERT INTO model_usage
                (created_at, tenant_id, agent_key, run_id, provider, model, input_tokens,
                 output_tokens, cache_creation_tokens, cache_read_tokens, cost_micros,
                 credential_source, priced, call_kind)
             VALUES (?, ?, ?, 'r', 'bedrock', 'm', ?, 1, 0, 0, 7,
                     'platform', 1, ?)",
        )
        .bind(now)
        .bind(tenant_id.to_string())
        .bind(agent.to_string())
        .bind(tokens)
        .bind(kind)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let ts = store.tenant(tenant_id);
    ts.record_image_usage(
        &image_record(agent),
        UsageMeta::default(),
        ImageTokens {
            image_input_tokens: 1000,
            image_output_tokens: 4000,
        },
    )
    .await
    .unwrap();

    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let rows: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT call_kind, input_tokens, image_input_tokens, image_output_tokens
         FROM model_usage ORDER BY id",
    )
    .fetch_all(&raw)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("turn".to_owned(), 11, 0, 0),
            ("compaction".to_owned(), 22, 0, 0),
            ("image_generation".to_owned(), 100, 1000, 4000),
        ]
    );
    // The recorded cost counts toward the tenant's month like any call.
    let month = ts.month_usage(now).await.unwrap();
    assert_eq!(month.cost_micros, 7 + 7 + 128_500);
}
