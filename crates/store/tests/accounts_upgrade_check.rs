//! console-line-login task 7.2: an operator check, not a test. Point
//! `AGENTS_UPGRADE_CHECK_DB` at a COPY of a pre-0027 database; it records
//! what the old tables imply (memberships, LINE 1:1 routing, DM workspace),
//! migrates the copy and checks the same facts through the new tables.
//! Prints counts only (no ids, names or content).
//!
//! ```text
//! AGENTS_UPGRADE_CHECK_DB=/path/to/copy.db \
//!   cargo test -p agents-store --test accounts_upgrade_check -- --ignored --nocapture
//! ```

use std::collections::{BTreeMap, BTreeSet};

use agents_store::{IdentityKind, PersonId, Store};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

async fn rows(pool: &SqlitePool, sql: &'static str) -> Vec<(String, String, String)> {
    sqlx::query_as(sql).fetch_all(pool).await.unwrap()
}

#[tokio::test]
#[ignore = "operator check on a database copy (task 7.2)"]
async fn upgrade_keeps_members_line_routing_and_dm_workspaces() {
    let Ok(path) = std::env::var("AGENTS_UPGRADE_CHECK_DB") else {
        eprintln!("AGENTS_UPGRADE_CHECK_DB not set; nothing to do");
        return;
    };
    let pool = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let already: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'persons')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !already,
        "the copy is already migrated; use a pre-0027 copy"
    );

    // ----- before ------------------------------------------------------------
    let members: BTreeSet<(String, String, String)> =
        rows(&pool, "SELECT tenant_id, user_id, role FROM tenant_members")
            .await
            .into_iter()
            .collect();
    // Old LINE 1:1 routing: the linked tenant, if active and the linker is
    // still its owner.
    let old_routes: BTreeMap<String, String> = rows(
        &pool,
        "SELECT l.line_user_id, l.tenant_id, l.discord_user_id FROM line_identities l
         JOIN tenants t ON t.id = l.tenant_id AND t.status = 'active'
         JOIN tenant_members m ON m.tenant_id = l.tenant_id
              AND m.user_id = l.discord_user_id AND m.role = 'owner'",
    )
    .await
    .into_iter()
    .map(|(line, tenant, _)| (line, tenant))
    .collect();
    let old_dm: BTreeMap<String, String> = rows(
        &pool,
        "SELECT discord_user_id, tenant_id, '' FROM user_dm_workspace",
    )
    .await
    .into_iter()
    .map(|(u, t, _)| (u, t))
    .collect();
    let line_links: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM line_identities")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;

    // ----- migrate -------------------------------------------------------------
    let store = Store::open(&path).await.unwrap();
    let acc = store.accounts();

    // Every member is a person with the same id, bound to that Discord id.
    let mut members_ok = 0;
    for (_, user, _) in &members {
        let p = acc
            .person_by_identity(IdentityKind::Discord, user)
            .await
            .unwrap();
        assert_eq!(
            p.as_ref().map(PersonId::as_str),
            Some(user.as_str()),
            "a member lost its person"
        );
        members_ok += 1;
    }
    // Memberships unchanged.
    let pool = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let after: BTreeSet<(String, String, String)> =
        rows(&pool, "SELECT tenant_id, user_id, role FROM tenant_members")
            .await
            .into_iter()
            .collect();
    assert_eq!(after, members, "memberships changed");

    // Every route the old tables gave still goes to the same tenant: the
    // LINE user maps to the person, whose candidates and DM workspace pick
    // the tenant.
    let mut routes_same = 0;
    let mut routes_changed = 0;
    for (line_user, tenant) in &old_routes {
        let person = acc
            .person_by_identity(IdentityKind::Line, line_user)
            .await
            .unwrap()
            .expect("a routed LINE user lost its identity");
        let candidates = acc.owner_tenants(&person).await.unwrap();
        let chosen = match candidates.as_slice() {
            [only] => Some(*only),
            _ => acc
                .dm_workspace(&person)
                .await
                .unwrap()
                .filter(|t| candidates.contains(t)),
        };
        if chosen.map(|t| t.to_string()).as_deref() == Some(tenant.as_str()) {
            routes_same += 1;
        } else {
            routes_changed += 1;
        }
    }
    // Shared-bot DM choices are kept.
    let mut dm_kept = 0;
    for (user, tenant) in &old_dm {
        let got = acc
            .dm_workspace(&PersonId::from_stored(user.as_str()))
            .await
            .unwrap()
            .map(|t| t.to_string());
        assert_eq!(
            got.as_deref(),
            Some(tenant.as_str()),
            "a DM workspace choice changed"
        );
        dm_kept += 1;
    }
    let persons: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM persons")
        .fetch_one(&pool)
        .await
        .unwrap();
    let line_ids: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM identities WHERE kind = 'line'")
        .fetch_one(&pool)
        .await
        .unwrap();
    println!(
        "members {} (all mapped: {members_ok}); persons {persons}; LINE links {line_links} -> LINE identities {line_ids}; \
         LINE 1:1 routes {} same {routes_same} changed {routes_changed}; DM choices kept {dm_kept}/{}",
        members.len(),
        old_routes.len(),
        old_dm.len()
    );
    assert_eq!(routes_changed, 0, "some LINE 1:1 routes changed");
}
