//! Migration 0027 (console-line-login design D1/D2) on a database at 0026:
//! every known Discord user becomes a person whose id is the Discord id,
//! LINE links become LINE identities (the latest per owner), the DM
//! workspace is kept or filled from the kept LINE link, retired `link`
//! codes and `user:` attempts are removed, and the old tables are left as
//! they were.

use std::path::Path;

use agents_core::TenantId;
use agents_store::{IdentityKind, PersonId, Store};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

/// A database with every migration before 0027 applied.
async fn db_at_0026(dir: &Path) -> (std::path::PathBuf, SqlitePool) {
    let old = dir.join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0027" {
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

async fn exec(pool: &SqlitePool, sql: &'static str, binds: &[&str]) {
    let mut q = sqlx::query(sql);
    for b in binds {
        q = q.bind(b.to_string());
    }
    q.execute(pool).await.unwrap();
}

/// A second connection to the migrated database, for raw counts.
async fn open(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn tenant(pool: &SqlitePool, created: &str) -> TenantId {
    let id = TenantId::random();
    exec(
        pool,
        "INSERT INTO tenants (id, name, status, created_at, updated_at) VALUES (?, 't', 'active', ?, ?)",
        &[&id.to_string(), created, created],
    )
    .await;
    id
}

#[tokio::test]
async fn existing_users_become_persons_without_rewriting_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_at_0026(dir.path()).await;
    let a = tenant(&pool, "2026-01-01T00:00:00+00:00").await;
    let b = tenant(&pool, "2026-01-02T00:00:00+00:00").await;
    let (sa, sb) = (a.to_string(), b.to_string());

    // Mei signed in and owns A and B; Ken was added to A but never signed in;
    // Joy owns B and chose B for shared-bot DMs.
    exec(&pool, "INSERT INTO console_users (user_id, display_name, username, last_login_at) VALUES ('111', 'Mei', 'mei', '2026-11-01T00:00:00+00:00')", &[]).await;
    exec(&pool, "INSERT INTO console_users (user_id, display_name, username, last_login_at) VALUES ('333', 'Joy', 'joy', '2026-11-02T00:00:00+00:00')", &[]).await;
    for (t, u, r) in [
        (&sa, "111", "owner"),
        (&sb, "111", "owner"),
        (&sa, "222", "admin"),
        (&sb, "333", "owner"),
    ] {
        exec(&pool, "INSERT INTO tenant_members (tenant_id, user_id, role, created_at) VALUES (?, ?, ?, '2026-01-01T00:00:00+00:00')", &[t, u, r]).await;
    }
    exec(&pool, "INSERT INTO user_dm_workspace (discord_user_id, tenant_id, updated_at) VALUES ('333', ?, '2026-11-03T00:00:00+00:00')", &[&sb]).await;

    // Mei linked LINE accounts in A (older) and B (newer); Joy linked one in B.
    exec(&pool, "INSERT INTO line_identities (line_user_id, tenant_id, discord_user_id, display_name, linked_at) VALUES ('Uold', ?, '111', 'Mei old', '2026-11-01T00:00:00+00:00')", &[&sa]).await;
    exec(&pool, "INSERT INTO line_identities (line_user_id, tenant_id, discord_user_id, display_name, linked_at) VALUES ('Unew', ?, '111', 'Mei new', '2026-11-05T00:00:00+00:00')", &[&sb]).await;
    exec(&pool, "INSERT INTO line_identities (line_user_id, tenant_id, discord_user_id, display_name, linked_at) VALUES ('Ujoy', ?, '333', 'Joy L', '2026-11-04T00:00:00+00:00')", &[&sa]).await;

    // Codes and attempts: link codes and user subjects are retired.
    exec(&pool, "INSERT INTO line_codes (code_hash, kind, tenant_id, created_by, created_at, expires_at) VALUES (X'01', 'link', ?, '111', '2026-11-01T00:00:00+00:00', '2099-01-01T00:00:00+00:00')", &[&sa]).await;
    exec(&pool, "INSERT INTO line_codes (code_hash, kind, tenant_id, created_by, created_at, expires_at) VALUES (X'02', 'group', ?, '111', '2026-11-01T00:00:00+00:00', '2099-01-01T00:00:00+00:00')", &[&sa]).await;
    exec(
        &pool,
        "INSERT INTO line_code_attempts (subject, failures) VALUES ('user:Uold', 2)",
        &[],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO line_code_attempts (subject, failures) VALUES ('group:G1', 1)",
        &[],
    )
    .await;
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let acc = store.accounts();

    // Person id = Discord id, bound to its Discord identity.
    for id in ["111", "222", "333"] {
        let p = acc
            .person_by_identity(IdentityKind::Discord, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p.as_str(), id);
    }
    let mei = PersonId::from_stored("111");
    let person = acc.person(&mei).await.unwrap().unwrap();
    assert_eq!(person.display_name, "Mei");
    assert_eq!(person.last_login_kind, Some(IdentityKind::Discord));
    // Ken never signed in: named after the id, no last sign-in.
    let ken = acc
        .person(&PersonId::from_stored("222"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ken.display_name, "222");
    assert_eq!(ken.last_login_at, None);

    // Mei keeps only her latest LINE link; Joy keeps hers.
    let mei_line = acc
        .identity_of(&mei, IdentityKind::Line)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mei_line.ext_id, "Unew");
    assert_eq!(mei_line.display_name, "Mei new");
    assert_eq!(
        acc.person_by_identity(IdentityKind::Line, "Uold")
            .await
            .unwrap(),
        None
    );
    let joy = PersonId::from_stored("333");
    assert_eq!(
        acc.person_by_identity(IdentityKind::Line, "Ujoy")
            .await
            .unwrap(),
        Some(joy.clone())
    );

    // DM workspace: Joy keeps her shared-bot choice (B, not her LINE link's
    // A); Mei had none and gets her kept link's tenant (B).
    assert_eq!(acc.dm_workspace(&joy).await.unwrap(), Some(b));
    assert_eq!(acc.dm_workspace(&mei).await.unwrap(), Some(b));
    assert_eq!(
        acc.dm_workspace(&PersonId::from_stored("222"))
            .await
            .unwrap(),
        None
    );

    // Memberships unchanged and readable by person id.
    assert_eq!(acc.owner_tenants(&mei).await.unwrap(), vec![a, b]);
    let p = &open(&path).await;
    assert_eq!(count(p, "SELECT COUNT(*) FROM tenant_members").await, 4);

    // Retired codes and attempts are gone; group ones stay.
    assert_eq!(
        count(p, "SELECT COUNT(*) FROM line_codes WHERE kind = 'link'").await,
        0
    );
    assert_eq!(
        count(p, "SELECT COUNT(*) FROM line_codes WHERE kind = 'group'").await,
        1
    );
    assert_eq!(
        count(
            p,
            "SELECT COUNT(*) FROM line_code_attempts WHERE subject LIKE 'user:%'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            p,
            "SELECT COUNT(*) FROM line_code_attempts WHERE subject = 'group:G1'"
        )
        .await,
        1
    );

    // The old tables are frozen, not emptied.
    assert_eq!(count(p, "SELECT COUNT(*) FROM console_users").await, 2);
    assert_eq!(count(p, "SELECT COUNT(*) FROM line_identities").await, 3);
    assert_eq!(count(p, "SELECT COUNT(*) FROM user_dm_workspace").await, 1);
}

#[tokio::test]
async fn empty_database_migrates() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_at_0026(dir.path()).await;
    pool.close().await;
    let _store = Store::open(&path).await.unwrap();
    assert_eq!(
        count(&open(&path).await, "SELECT COUNT(*) FROM persons").await,
        0
    );
}
