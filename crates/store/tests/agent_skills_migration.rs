//! Migration 0017 (agent-skills design D1): existing agents get skill
//! proposals (since skill-direct-apply: skill edits in chat) turned on, and
//! skills, skill revisions and skill proposals are deleted with their agent
//! and with their tenant.

use std::path::Path;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, TenantId, TenantRole};
use agents_store::{AgentDefinition, SkillChangeActor, SkillDraft, Store, TenantStore};
use chrono::{TimeZone, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.to_owned(),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

async fn raw_pool(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

async fn count(pool: &SqlitePool, table: &str, agent: AgentKey) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM {table} WHERE agent_key = ?"
    )))
    .bind(agent.to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Gives `agent` a skill (with its revision) and an old pending skill
/// proposal row (the proposal API is gone; the table is kept).
async fn populate(ts: &TenantStore, raw: &SqlitePool, agent: AgentKey) {
    let at = Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
    let actor = SkillChangeActor::console("owner", None, TenantRole::Owner);
    ts.create_skill(agent, &SkillDraft::new("s", "d", "b"), &actor, at)
        .await
        .unwrap()
        .unwrap();
    sqlx::query(
        "INSERT INTO skill_proposals (id, tenant_id, agent_key, kind, payload, requested_by,
            requested_via_run, origin_channel_kind, created_at, expires_at)
         VALUES (?, ?, ?, 'create', '{}', 'u', 'r', 'discord', ?, ?)",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(ts.tenant_id().to_string())
    .bind(agent.to_string())
    .bind(at)
    .bind(at)
    .execute(raw)
    .await
    .unwrap();
}

#[tokio::test]
async fn existing_agents_default_on_and_rows_cascade() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0017" {
            std::fs::copy(e.path(), old.join(&name)).unwrap();
        }
    }
    let path = dir.path().join("agents.db");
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
        "INSERT INTO agents (agent_key, tenant_id, slug, name, model, effort, network,
            instructions, created_at, updated_at)
         VALUES (?, ?, 'old', 'Old', 'm', 'low', 'none', 'i',
            '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .bind(agent.to_string())
    .bind(tenant.to_string())
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    // Upgrade: the pre-existing agent accepts skill proposals.
    let store = Store::open(&path).await.unwrap();
    let raw = raw_pool(&path).await;
    let ts = store.tenant(tenant);
    assert_eq!(
        ts.chat_skill_edits_enabled(agent).await.unwrap(),
        Some(true)
    );
    // New agents too.
    let fresh = ts.create_agent(def("new")).await.unwrap().key;
    assert_eq!(
        ts.chat_skill_edits_enabled(fresh).await.unwrap(),
        Some(true)
    );
    // The column only takes 0 and 1.
    assert!(
        sqlx::query("UPDATE agents SET skill_proposals_enabled = 2 WHERE agent_key = ?")
            .bind(agent.to_string())
            .execute(&raw)
            .await
            .is_err()
    );

    // Deleting an agent deletes its skills, revisions and proposals, not
    // others'.
    populate(&ts, &raw, agent).await;
    populate(&ts, &raw, fresh).await;
    for table in ["agent_skills", "skill_revisions", "skill_proposals"] {
        assert_eq!(count(&raw, table, agent).await, 1, "{table}");
    }
    assert!(ts.delete_agent(agent).await.unwrap());
    for table in ["agent_skills", "skill_revisions", "skill_proposals"] {
        assert_eq!(count(&raw, table, agent).await, 0, "{table}");
        assert_eq!(count(&raw, table, fresh).await, 1, "{table}");
    }

    // Deleting the tenant deletes the rest.
    let other = store.operator().create_tenant("o", "x").await.unwrap();
    let ots = store.tenant(other.id);
    let kept = ots.create_agent(def("kept")).await.unwrap().key;
    populate(&ots, &raw, kept).await;
    store.tenant(tenant).delete_tenant().await.unwrap();
    for table in ["agent_skills", "skill_revisions", "skill_proposals"] {
        assert_eq!(count(&raw, table, fresh).await, 0, "{table}");
        assert_eq!(count(&raw, table, kept).await, 1, "{table}");
    }
}
