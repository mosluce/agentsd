//! run-cost-trace, migration 0028: the `runs` table is backfilled from
//! `model_usage` (model_calls counts only `turn` rows, scheduled
//! conversations carry their schedule id, nothing is guessed).

use std::path::{Path, PathBuf};

use agents_core::{AgentKey, TenantId};
use agents_store::{RunResultKind, Store, TriggerKind};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

async fn db_before_0028(dir: &Path) -> (PathBuf, SqlitePool) {
    let old = dir.join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0028" {
            std::fs::copy(e.path(), old.join(&name)).unwrap();
        }
    }
    let path = dir.join("agents.db");
    // Foreign keys off so the test can seed conversations without agents.
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(false),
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

async fn conversation(
    pool: &SqlitePool,
    id: &str,
    t: TenantId,
    a: AgentKey,
    kind: &str,
    key: &str,
) {
    sqlx::query(
        "INSERT INTO conversations
            (id, tenant_id, agent_key, channel_kind, conversation_key, created_at)
         VALUES (?, ?, ?, ?, ?, '2026-11-01T00:00:00Z')",
    )
    .bind(id)
    .bind(t.to_string())
    .bind(a.to_string())
    .bind(kind)
    .bind(key)
    .execute(pool)
    .await
    .unwrap();
}

async fn usage(
    pool: &SqlitePool,
    (t, a): (TenantId, AgentKey),
    run: &str,
    at: &str,
    kind: &str,
    conversation: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO model_usage
            (created_at, tenant_id, agent_key, agent_slug, conversation_id, run_id, provider,
             model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
             cost_micros, credential_source, priced, call_kind)
         VALUES (?, ?, ?, 'helper', ?, ?, 'bedrock', 'm', 1, 1, 0, 0, 1, 'platform', 1, ?)",
    )
    .bind(at)
    .bind(t.to_string())
    .bind(a.to_string())
    .bind(conversation)
    .bind(run)
    .bind(kind)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn backfill_counts_turns_only_and_derives_trigger_from_the_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_before_0028(dir.path()).await;
    let tenant = TenantId::random();
    let agent = AgentKey::random();
    let who = (tenant, agent);
    let schedule = "11111111-2222-3333-4444-555555555555";
    let chat_conv = "aaaaaaaa-0000-0000-0000-000000000001";
    let sched_conv = "aaaaaaaa-0000-0000-0000-000000000002";
    conversation(&pool, chat_conv, tenant, agent, "line", "group:C1").await;
    conversation(
        &pool,
        sched_conv,
        tenant,
        agent,
        "discord",
        &format!("schedule:{schedule}"),
    )
    .await;

    // Two turns and a compaction: model_calls = 2, earliest time wins.
    usage(
        &pool,
        who,
        "run-chat",
        "2026-11-01T10:00:05Z",
        "turn",
        Some(chat_conv),
    )
    .await;
    usage(
        &pool,
        who,
        "run-chat",
        "2026-11-01T10:00:01Z",
        "turn",
        Some(chat_conv),
    )
    .await;
    usage(
        &pool,
        who,
        "run-chat",
        "2026-11-01T10:01:00Z",
        "compaction",
        Some(chat_conv),
    )
    .await;
    // Only an image call: model_calls = 0.
    usage(
        &pool,
        who,
        "run-img",
        "2026-11-02T00:00:00Z",
        "image_generation",
        None,
    )
    .await;
    // A scheduled conversation.
    usage(
        &pool,
        who,
        "run-sched",
        "2026-11-03T00:00:00Z",
        "turn",
        Some(sched_conv),
    )
    .await;
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let op = store.operator();

    let chat = op.get_run("run-chat").await.unwrap().unwrap();
    assert_eq!(chat.model_calls, 2);
    assert_eq!(chat.result, RunResultKind::Unknown);
    assert_eq!(chat.ended_at, None);
    assert_eq!(chat.trace_path, None);
    assert_eq!(chat.trigger, TriggerKind::Message);
    assert_eq!(chat.channel_kind.as_deref(), Some("line"));
    assert_eq!(chat.schedule_id, None);
    assert_eq!(chat.started_at.to_rfc3339(), "2026-11-01T10:00:01+00:00");
    assert_eq!(chat.tenant_id, tenant);
    assert_eq!(chat.agent_key, agent);
    assert_eq!(chat.agent_slug.as_ref().unwrap().as_str(), "helper");

    let img = op.get_run("run-img").await.unwrap().unwrap();
    assert_eq!(img.model_calls, 0);
    assert_eq!(img.trigger, TriggerKind::Unknown);
    assert_eq!(img.channel_kind, None);

    let sched = op.get_run("run-sched").await.unwrap().unwrap();
    assert_eq!(sched.trigger, TriggerKind::Schedule);
    assert_eq!(sched.schedule_id.unwrap().to_string(), schedule);
    assert_eq!(sched.model_calls, 1);

    // The run-id lookup index exists.
    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let idx: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'model_usage_run'",
    )
    .fetch_one(&raw)
    .await
    .unwrap();
    assert_eq!(idx, 1);
}
