//! idle-warm-compaction, migration 0029: `conversation_compactions.trigger`
//! (existing rows are `threshold`) and `prefix_read_at` (NULL for them).

use std::path::Path;

use agents_store::Store;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

#[tokio::test]
async fn existing_compactions_become_threshold_rows() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let n = e.file_name().to_string_lossy().into_owned();
        if n.ends_with(".sql") && n.as_str() < "0029" {
            std::fs::copy(e.path(), old.join(&n)).unwrap();
        }
    }
    let path = dir.path().join("a.db");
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
    for kind in ["provider", "platform"] {
        sqlx::query(
            "INSERT INTO conversation_compactions
                (conversation_id, through_seq, kind, block_json, model, prompt_tokens_before,
                 created_at)
             VALUES ('c', 3, ?, '{\"type\":\"text\",\"text\":\"s\"}', 'claude-sonnet-5', 1,
                     '2026-11-01T00:00:00Z')",
        )
        .bind(kind)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;

    // Opening the store applies 0029.
    let store = Store::open(&path).await.unwrap();
    drop(store);
    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT trigger, prefix_read_at FROM conversation_compactions ORDER BY id")
            .fetch_all(&raw)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            ("threshold".to_owned(), None),
            ("threshold".to_owned(), None)
        ]
    );

    // The CHECK constraint only accepts the two triggers.
    let ok = sqlx::query("UPDATE conversation_compactions SET trigger = 'idle' WHERE id = 1")
        .execute(&raw)
        .await;
    assert!(ok.is_ok());
    let bad = sqlx::query("UPDATE conversation_compactions SET trigger = 'other' WHERE id = 1")
        .execute(&raw)
        .await;
    assert!(bad.is_err());
}
