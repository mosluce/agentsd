//! store-write-locks D3: why every store transaction starts with
//! BEGIN IMMEDIATE. Two connections to one WAL database with the store's
//! busy_timeout: a DEFERRED transaction that reads, sees another
//! connection commit, then writes fails at once with "database is locked";
//! an IMMEDIATE one makes the other writer wait instead, and both succeed.

use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Connection, Executor, SqliteConnection};

async fn connect(path: &std::path::Path) -> SqliteConnection {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5));
    SqliteConnection::connect_with(&options).await.unwrap()
}

async fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new()
        .connect_with(options)
        .await
        .unwrap();
    pool.execute("CREATE TABLE t (x INTEGER)").await.unwrap();
    pool.close().await;
    (dir, path)
}

#[tokio::test]
async fn deferred_read_then_write_fails_after_another_commit() {
    let (_dir, path) = setup().await;
    let mut a = connect(&path).await;
    let mut b = connect(&path).await;

    a.execute("BEGIN DEFERRED").await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM t")
        .fetch_one(&mut a)
        .await
        .unwrap();
    assert_eq!(n, 0);
    // Another connection writes and commits while A holds its read snapshot.
    b.execute("INSERT INTO t VALUES (1)").await.unwrap();

    let started = std::time::Instant::now();
    let err = a
        .execute("INSERT INTO t VALUES (2)")
        .await
        .expect_err("a stale read snapshot cannot be upgraded to a write");
    assert!(
        err.to_string().contains("database is locked"),
        "unexpected error: {err}"
    );
    // The failure is immediate: busy_timeout (5 s) does not help.
    assert!(started.elapsed() < Duration::from_secs(2));
    a.execute("ROLLBACK").await.unwrap();
}

#[tokio::test]
async fn immediate_makes_the_other_writer_wait_and_both_succeed() {
    let (_dir, path) = setup().await;
    let mut a = connect(&path).await;
    let mut b = connect(&path).await;

    // What crate::begin_write() does.
    a.execute("BEGIN IMMEDIATE").await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM t")
        .fetch_one(&mut a)
        .await
        .unwrap();
    assert_eq!(n, 0);

    // B's write waits on busy_timeout until A commits.
    let writer =
        tokio::spawn(async move { b.execute("INSERT INTO t VALUES (1)").await.map(|_| ()) });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!writer.is_finished(), "B must wait for A's write lock");

    a.execute("INSERT INTO t VALUES (2)").await.unwrap();
    a.execute("COMMIT").await.unwrap();
    writer.await.unwrap().expect("B succeeds once A committed");

    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM t")
        .fetch_one(&mut a)
        .await
        .unwrap();
    assert_eq!(n, 2);
}
