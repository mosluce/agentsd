//! console-totp-2fa, migration 0032: purely additive. An existing database
//! with persons and sessions upgrades; everyone starts with 2FA off and
//! their sessions keep working.

use std::path::{Path, PathBuf};

use agents_store::{MfaStatus, PersonId, Store};
use chrono::{TimeZone, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

async fn db_before_0032(dir: &Path) -> (PathBuf, SqlitePool) {
    let old = dir.join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0032" {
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

#[tokio::test]
async fn existing_persons_and_sessions_survive_with_mfa_off() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_before_0032(dir.path()).await;
    sqlx::query(
        "INSERT INTO persons (id, display_name, created_at) VALUES ('p_old', 'Old', '2026-11-01T00:00:00+00:00')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO web_sessions (id_hash, user_id, csrf_token, created_at, last_seen_at, expires_at)
         VALUES (x'01', 'p_old', 'csrf', '2026-11-21T00:00:00+00:00', '2026-11-21T00:00:00+00:00', '2026-11-28T00:00:00+00:00')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let at = Utc.with_ymd_and_hms(2026, 11, 21, 1, 0, 0).unwrap();
    let person = PersonId::from_stored("p_old");
    assert_eq!(
        store.mfa().status(&person, at).await.unwrap(),
        MfaStatus::Off
    );
    assert!(!store.mfa().is_enabled(&person).await.unwrap());
    let session = store.console().session(&[1]).await.unwrap().unwrap();
    assert_eq!(session.user_id, "p_old");
    assert!(store.mfa().challenge(&[1]).await.unwrap().is_none());
}
