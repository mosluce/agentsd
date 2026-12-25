//! Acceptance tests for task 3.1: the database uses WAL and state survives
//! reopening the file. (Schema coverage of the tenant tables lives in
//! `tenancy.rs` and the crate's unit tests.)

mod common;
use common::{Legacy, key_of};

use std::path::Path;

use agents_core::AgentId;
use agents_store::{DriveFileSource, NewSchedule};
use chrono::{TimeZone, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

/// Opens an independent raw connection to the database file, bypassing the
/// store API, to inspect what is actually persisted.
async fn raw(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

#[tokio::test]
async fn open_uses_wal_journal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wal.db");
    let _store = Legacy::open(&path).await.unwrap();
    // journal_mode=WAL is persistent in the file header, so a fresh
    // connection observes it too.
    let pool = raw(&path).await;
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(mode.to_lowercase(), "wal");
}

#[tokio::test]
async fn state_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("persist.db");
    let a = id("agent-a");
    let next = Utc.with_ymd_and_hms(2030, 5, 6, 7, 8, 9).unwrap();

    let schedule_id = {
        let store = Legacy::open(&path).await.unwrap();
        store
            .bind_channel("discord", "chan-1", &a, "admin-1")
            .await
            .unwrap();
        store
            .add_drive_file(&a, "f1", "Doc", "text/plain", DriveFileSource::Picked)
            .await
            .unwrap();
        let s = store
            .create_schedule(
                &a,
                NewSchedule {
                    cron: "0 9 * * *".into(),
                    timezone: "Asia/Taipei".into(),
                    prompt: "daily".into(),
                    channel_kind: "discord".into(),
                    channel_key: "chan-1".into(),
                    next_run_at: next,
                    created_by: "admin-1".into(),
                },
            )
            .await
            .unwrap();
        s.id
    };

    let store = Legacy::open(&path).await.unwrap();
    assert_eq!(
        store
            .channel_binding("discord", "chan-1")
            .await
            .unwrap()
            .unwrap()
            .agent_slug,
        a
    );
    assert!(store.contains_drive_file(&a, "f1").await.unwrap());
    let s = store.schedule(&a, schedule_id).await.unwrap().unwrap();
    assert_eq!(s.next_run_at, next);
    assert_eq!(s.timezone, "Asia/Taipei");
    assert_eq!(s.agent_key, key_of(&a));
    assert!(!s.paused);
}
