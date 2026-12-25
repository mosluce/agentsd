//! Blind acceptance tests (conversation-compaction), store side:
//! - agent-runtime 「長對話壓縮的記錄」: a compaction is stored with the
//!   conversation, the covered message, the prompt size before, the model
//!   and the time; the newest usable one is used; a rejected one is never
//!   used again; deleting the conversation (with its agent / tenant)
//!   deletes its summaries.
//! - usage-metering 「既有紀錄的呼叫種類」: usage rows default to the
//!   ordinary-turn call kind; only `turn` / `compaction` are allowed.

use agents_core::RunId;
use agents_core::testing::{TEST_TENANT_ID, agent_spec};
use agents_store::testing::{TestTenantExt as _, register_test_agents};
use agents_store::{CompactionKind, NewCompaction, Store, StoreError, UsageRecord};
use chrono::Utc;
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};
use std::path::Path;

async fn raw(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

async fn count(path: &Path, sql: &str) -> i64 {
    let pool = raw(path).await;
    let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    n
}

/// A platform summary block (compaction-platform-summary D5).
fn block(tag: &str) -> serde_json::Value {
    json!({"type": "text", "text": format!("SUMMARY-{tag}")})
}

async fn setup() -> (tempfile::TempDir, std::path::PathBuf, Store) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let store = Store::open(&path).await.unwrap();
    register_test_agents(&store, &[agent_spec("alpha"), agent_spec("beta")])
        .await
        .unwrap();
    (dir, path, store)
}

#[tokio::test]
async fn compaction_is_recorded_with_its_metadata() {
    let (_d, _p, store) = setup().await;
    let alpha = agent_spec("alpha");
    let a = store.test_agent_store(&alpha.id).await;
    let conv = a.create_conversation("discord", "t1").await.unwrap();
    let before = Utc::now() - chrono::Duration::seconds(2);
    let id = a
        .insert_compaction(&NewCompaction {
            conversation_id: conv.id,
            through_seq: 120,
            kind: CompactionKind::Platform,
            block: block("one"),
            model: "claude-sonnet-5".into(),
            prompt_tokens_before: 90_000,
            trigger: agents_store::CompactionTrigger::Threshold,
            prefix_read_at: None,
            kept_tool_results: None,
        })
        .await
        .unwrap();
    let rec = a.latest_usable_compaction(conv.id).await.unwrap().unwrap();
    assert_eq!(rec.id, id);
    assert_eq!(rec.conversation_id, conv.id);
    assert_eq!(rec.through_seq, 120);
    assert_eq!(rec.prompt_tokens_before, 90_000);
    assert_eq!(rec.model, "claude-sonnet-5");
    assert_eq!(rec.block, block("one"), "block stored verbatim");
    assert_eq!(rec.kind, CompactionKind::Platform);
    assert!(
        rec.created_at >= before && rec.created_at <= Utc::now() + chrono::Duration::seconds(2)
    );
    assert!(rec.unusable_at.is_none());
}

#[tokio::test]
async fn newest_usable_compaction_wins_and_rejected_one_is_never_used() {
    let (_d, _p, store) = setup().await;
    let a = store.test_agent_store(&agent_spec("alpha").id).await;
    let conv = a.create_conversation("discord", "t2").await.unwrap();
    assert!(a.latest_usable_compaction(conv.id).await.unwrap().is_none());
    let new = |seq, tag| NewCompaction {
        conversation_id: conv.id,
        through_seq: seq,
        kind: CompactionKind::Platform,
        block: block(tag),
        model: "claude-sonnet-5".into(),
        prompt_tokens_before: 70_000,
        trigger: agents_store::CompactionTrigger::Threshold,
        prefix_read_at: None,
        kept_tool_results: None,
    };
    a.insert_compaction(&new(10, "a")).await.unwrap();
    let second = a.insert_compaction(&new(30, "b")).await.unwrap();
    let rec = a.latest_usable_compaction(conv.id).await.unwrap().unwrap();
    assert_eq!(rec.id, second);
    assert_eq!(rec.through_seq, 30);

    assert!(a.mark_compaction_unusable(second).await.unwrap());
    let after = a.latest_usable_compaction(conv.id).await.unwrap();
    assert!(
        after.as_ref().map(|r| r.id) != Some(second),
        "a rejected summary is never used again"
    );
    assert!(
        !a.mark_compaction_unusable(second).await.unwrap(),
        "already marked"
    );
}

#[tokio::test]
async fn other_agents_cannot_read_or_write_compactions() {
    let (_d, _p, store) = setup().await;
    let a = store.test_agent_store(&agent_spec("alpha").id).await;
    let b = store.test_agent_store(&agent_spec("beta").id).await;
    let conv = a.create_conversation("discord", "t3").await.unwrap();
    let id = a
        .insert_compaction(&NewCompaction {
            conversation_id: conv.id,
            through_seq: 4,
            kind: CompactionKind::Platform,
            block: block("x"),
            model: "claude-sonnet-5".into(),
            prompt_tokens_before: 61_000,
            trigger: agents_store::CompactionTrigger::Threshold,
            prefix_read_at: None,
            kept_tool_results: None,
        })
        .await
        .unwrap();
    assert!(b.latest_usable_compaction(conv.id).await.unwrap().is_none());
    assert!(!b.mark_compaction_unusable(id).await.unwrap());
    let err = b
        .insert_compaction(&NewCompaction {
            conversation_id: conv.id,
            through_seq: 5,
            kind: CompactionKind::Platform,
            block: block("y"),
            model: "claude-sonnet-5".into(),
            prompt_tokens_before: 61_000,
            trigger: agents_store::CompactionTrigger::Threshold,
            prefix_read_at: None,
            kept_tool_results: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
}

#[tokio::test]
async fn deleting_the_agent_deletes_its_summaries() {
    let (_d, path, store) = setup().await;
    let alpha = agent_spec("alpha");
    let beta = agent_spec("beta");
    for spec in [&alpha, &beta] {
        let a = store.test_agent_store(&spec.id).await;
        let conv = a.create_conversation("discord", "t4").await.unwrap();
        a.insert_compaction(&NewCompaction {
            conversation_id: conv.id,
            through_seq: 7,
            kind: CompactionKind::Platform,
            block: block("del"),
            model: "claude-sonnet-5".into(),
            prompt_tokens_before: 90_000,
            trigger: agents_store::CompactionTrigger::Threshold,
            prefix_read_at: None,
            kept_tool_results: None,
        })
        .await
        .unwrap();
    }
    assert_eq!(
        count(&path, "SELECT COUNT(*) FROM conversation_compactions").await,
        2
    );
    assert!(
        store
            .tenant(TEST_TENANT_ID)
            .delete_agent(alpha.key)
            .await
            .unwrap()
    );
    assert_eq!(
        count(&path, "SELECT COUNT(*) FROM conversation_compactions").await,
        1,
        "the deleted agent's conversation summaries are gone, the other agent's stay"
    );
}

#[tokio::test]
async fn deleting_the_tenant_deletes_its_summaries() {
    let (_d, path, store) = setup().await;
    let a = store.test_agent_store(&agent_spec("alpha").id).await;
    let conv = a.create_conversation("discord", "t5").await.unwrap();
    a.insert_compaction(&NewCompaction {
        conversation_id: conv.id,
        through_seq: 7,
        kind: CompactionKind::Platform,
        block: block("t"),
        model: "claude-sonnet-5".into(),
        prompt_tokens_before: 90_000,
        trigger: agents_store::CompactionTrigger::Threshold,
        prefix_read_at: None,
        kept_tool_results: None,
    })
    .await
    .unwrap();
    store.tenant(TEST_TENANT_ID).delete_tenant().await.unwrap();
    assert_eq!(
        count(&path, "SELECT COUNT(*) FROM conversation_compactions").await,
        0
    );
}

#[tokio::test]
async fn usage_rows_default_to_turn_and_reject_unknown_kinds() {
    let (_d, path, store) = setup().await;
    let alpha = agent_spec("alpha");
    store
        .tenant(TEST_TENANT_ID)
        .record_usage(&UsageRecord {
            agent_key: alpha.key,
            conversation_id: None,
            run_id: RunId::new(),
            provider: "anthropic".into(),
            model: "claude-sonnet-5".into(),
            input_tokens: 10,
            output_tokens: 1,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            cost_micros: 5,
        })
        .await
        .unwrap();
    assert_eq!(
        count(
            &path,
            "SELECT COUNT(*) FROM model_usage WHERE call_kind = 'turn'"
        )
        .await,
        1
    );

    // Rows written without a call kind (as before the feature) read as turns.
    let pool = raw(&path).await;
    let dflt: Option<String> = sqlx::query_scalar(
        "SELECT dflt_value FROM pragma_table_info('model_usage') WHERE name = 'call_kind'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dflt.as_deref().map(|s| s.trim_matches('\'')), Some("turn"));
    let bad = sqlx::query("UPDATE model_usage SET call_kind = 'other'")
        .execute(&pool)
        .await;
    assert!(bad.is_err(), "only turn / compaction allowed");
    sqlx::query("UPDATE model_usage SET call_kind = 'compaction'")
        .execute(&pool)
        .await
        .expect("compaction is a valid kind");
    pool.close().await;
}
