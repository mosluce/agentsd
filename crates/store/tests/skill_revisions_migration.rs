//! Migration 0019 (skill-direct-apply design D8) on a database at 0018 with
//! skills and skill proposals: approved proposals are backfilled as chat
//! revisions in decision order, every existing skill gets a baseline,
//! pending proposals expire, and `skill_proposals` and the agent setting
//! are kept as they were.

use std::path::Path;

use agents_core::{AgentKey, TenantId, TenantRole};
use agents_store::{
    SkillChangeActor, SkillChangeVia, SkillDraft, SkillId, SkillRevision, SkillRevisionAction,
    SkillRevisionFilter, Store,
};
use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};
use uuid::Uuid;

fn at(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, day, 9, 0, 0).unwrap()
}

/// A database with every migration before 0019 applied.
async fn db_at_0018(dir: &Path) -> (std::path::PathBuf, SqlitePool) {
    let old = dir.join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0019" {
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

struct Proposal<'a> {
    kind: &'a str,
    target: Option<Uuid>,
    payload: serde_json::Value,
    requested_by: &'a str,
    requested_by_name: Option<&'a str>,
    status: &'a str,
    decided_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

async fn insert_proposal(
    pool: &SqlitePool,
    tenant: TenantId,
    agent: AgentKey,
    p: Proposal<'_>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO skill_proposals (id, tenant_id, agent_key, kind, target_skill_id, payload,
            requested_by, requested_by_name, requested_via_run, origin_channel_kind,
            origin_guild_id, origin_channel_id, origin_thread_id, source_excerpt, status,
            decided_by, decided_at, edited_by_owner, created_at, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'line', NULL, 'group-x', 'group-x', ?, ?,
            CASE WHEN ? IS NULL THEN NULL ELSE '111' END, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(tenant.to_string())
    .bind(agent.to_string())
    .bind(p.kind)
    .bind(p.target)
    .bind(p.payload.to_string())
    .bind(p.requested_by)
    .bind(p.requested_by_name)
    .bind(format!("run-{}", p.created_at.timestamp()))
    .bind(format!("excerpt of {}", p.kind))
    .bind(p.status)
    .bind(p.decided_at)
    .bind(p.decided_at)
    .bind(p.payload.get("edited").is_some())
    .bind(p.created_at)
    .bind(p.created_at + chrono::Duration::days(7))
    .execute(pool)
    .await
    .unwrap();
    id
}

#[allow(clippy::too_many_arguments)]
async fn insert_skill(
    pool: &SqlitePool,
    tenant: TenantId,
    agent: AgentKey,
    id: Uuid,
    draft: &SkillDraft,
    updated_by: &str,
    updated_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
) {
    sqlx::query(
        "INSERT INTO agent_skills (id, tenant_id, agent_key, name, name_key, description, body,
            updated_by, updated_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(tenant.to_string())
    .bind(agent.to_string())
    .bind(&draft.name)
    .bind(draft.name.trim().to_lowercase())
    .bind(&draft.description)
    .bind(&draft.body)
    .bind(updated_by)
    .bind(updated_at)
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap();
}

fn dj(d: &SkillDraft) -> serde_json::Value {
    json!({"name": d.name, "description": d.description, "body": d.body})
}

fn snap(id: Uuid, d: &SkillDraft) -> serde_json::Value {
    json!({"id": id.to_string(), "name": d.name, "description": d.description, "body": d.body})
}

fn summary(r: &SkillRevision) -> (SkillRevisionAction, SkillChangeVia, &str) {
    (r.action, r.via, r.actor_id.as_str())
}

#[tokio::test]
async fn upgrade_backfills_history_and_expires_pending_proposals() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_at_0018(dir.path()).await;
    let tenant = TenantId::random();
    let agent = AgentKey::random();
    let quiet = AgentKey::random();
    sqlx::query(
        "INSERT INTO tenants (id, name, status, created_at, updated_at)
         VALUES (?, 't', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .bind(tenant.to_string())
    .execute(&pool)
    .await
    .unwrap();
    for (user, role) in [("111", "owner"), ("222", "admin")] {
        sqlx::query(
            "INSERT INTO tenant_members (tenant_id, user_id, role, created_at)
             VALUES (?, ?, ?, '2026-01-01T00:00:00Z')",
        )
        .bind(tenant.to_string())
        .bind(user)
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (key, slug, enabled) in [(agent, "a", 1), (quiet, "q", 0)] {
        sqlx::query(
            "INSERT INTO agents (agent_key, tenant_id, slug, name, model, effort, network,
                instructions, created_at, updated_at, skill_proposals_enabled)
             VALUES (?, ?, ?, 'A', 'm', 'low', 'none', 'i',
                '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', ?)",
        )
        .bind(key.to_string())
        .bind(tenant.to_string())
        .bind(slug)
        .bind(enabled)
        .execute(&pool)
        .await
        .unwrap();
    }

    // Skill 1: created by an approved proposal (non-member LINE user),
    // updated by an approved proposal the owner edited (admin requester),
    // then edited by the owner in the console.
    let s1 = Uuid::new_v4();
    let v1 = SkillDraft::new("口語對照表", "when slang", "老樣子 = A x10");
    let v2_draft = SkillDraft::new("口語對照表", "when slang", "老樣子 = A x12");
    let v2 = SkillDraft::new("口語對照表", "when slang", "老樣子 = A x12 (owner)");
    let v3 = SkillDraft::new("口語對照表", "when slang", "老樣子 = A x15");
    insert_skill(&pool, tenant, agent, s1, &v3, "111", at(3), at(1)).await;
    // Inserted out of order: the backfill orders by decision time.
    insert_proposal(
        &pool,
        tenant,
        agent,
        Proposal {
            kind: "update",
            target: Some(s1),
            payload: json!({"draft": dj(&v2_draft), "before": snap(s1, &v1), "edited": dj(&v2)}),
            requested_by: "222",
            requested_by_name: Some("Admin Amy"),
            status: "approved",
            decided_at: Some(at(2)),
            created_at: at(2),
        },
    )
    .await;
    insert_proposal(
        &pool,
        tenant,
        agent,
        Proposal {
            kind: "create",
            target: None,
            payload: json!({"draft": dj(&v1)}),
            requested_by: "line:U1",
            requested_by_name: Some("小明"),
            status: "approved",
            decided_at: Some(at(1)),
            created_at: at(1),
        },
    )
    .await;

    // Skill 2: created and later deleted through approved proposals.
    let s2 = Uuid::new_v4();
    let w1 = SkillDraft::new("出貨審核流程", "when shipping", "step 1");
    insert_proposal(
        &pool,
        tenant,
        agent,
        Proposal {
            kind: "create",
            target: None,
            payload: json!({"draft": dj(&w1)}),
            requested_by: "222",
            requested_by_name: None,
            status: "approved",
            decided_at: Some(at(4)),
            created_at: at(4),
        },
    )
    .await;
    insert_proposal(
        &pool,
        tenant,
        agent,
        Proposal {
            kind: "delete",
            target: Some(s2),
            payload: json!({"before": snap(s2, &w1)}),
            requested_by: "111",
            requested_by_name: None,
            status: "approved",
            decided_at: Some(at(5)),
            created_at: at(5),
        },
    )
    .await;

    // Skill 3: created directly in the console.
    let s3 = Uuid::new_v4();
    let c1 = SkillDraft::new("console", "when console", "made in console");
    insert_skill(&pool, tenant, agent, s3, &c1, "111", at(6), at(6)).await;

    // Undecided and rejected proposals are not history.
    let pending = insert_proposal(
        &pool,
        tenant,
        agent,
        Proposal {
            kind: "create",
            target: None,
            payload: json!({"draft": dj(&SkillDraft::new("p", "d", "b"))}),
            requested_by: "222",
            requested_by_name: None,
            status: "pending",
            decided_at: None,
            created_at: at(7),
        },
    )
    .await;
    let rejected = insert_proposal(
        &pool,
        tenant,
        agent,
        Proposal {
            kind: "update",
            target: Some(s3),
            payload: json!({"draft": dj(&SkillDraft::new("console", "d", "rejected")), "before": snap(s3, &c1)}),
            requested_by: "222",
            requested_by_name: None,
            status: "rejected",
            decided_at: Some(at(7)),
            created_at: at(7),
        },
    )
    .await;
    pool.close().await;

    // Upgrade.
    let store = Store::open(&path).await.unwrap();
    let ts = store.tenant(tenant);
    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();

    // "升級前的歷史": skill 1 has the backfilled create (original requester
    // and source), the backfilled owner-edited update, and a baseline of
    // its content at upgrade time.
    let h1 = ts.skill_revisions(agent, SkillId(s1)).await.unwrap();
    let got: Vec<_> = h1.iter().map(summary).collect();
    assert_eq!(
        got,
        [
            (
                SkillRevisionAction::Baseline,
                SkillChangeVia::Migration,
                "111"
            ),
            (SkillRevisionAction::Update, SkillChangeVia::Chat, "222"),
            (SkillRevisionAction::Create, SkillChangeVia::Chat, "line:U1"),
        ]
    );
    let (base, upd, cre) = (&h1[0], &h1[1], &h1[2]);
    assert_eq!(base.before, None);
    assert_eq!(base.after, Some(v3.clone()));
    assert_eq!(base.actor_role, Some(TenantRole::Owner));
    assert_eq!(base.chat, None);
    assert_eq!(base.created_at, at(3));
    assert_eq!(upd.before, Some(v1.clone()));
    assert_eq!(upd.after, Some(v2.clone()), "the owner's edit wins");
    assert_eq!(upd.actor_name.as_deref(), Some("Admin Amy"));
    assert_eq!(upd.actor_role, Some(TenantRole::Admin));
    assert_eq!(upd.created_at, at(2));
    assert_eq!(cre.before, None);
    assert_eq!(cre.after, Some(v1.clone()));
    assert_eq!(cre.actor_name.as_deref(), Some("小明"));
    assert_eq!(cre.actor_role, None, "not a member");
    assert_eq!(cre.created_at, at(1));
    let src = cre.chat.as_ref().unwrap();
    assert_eq!(src.channel_kind, "line");
    assert_eq!(src.channel_id.as_deref(), Some("group-x"));
    assert_eq!(src.thread_id.as_deref(), Some("group-x"));
    assert_eq!(src.run_id, format!("run-{}", at(1).timestamp()));
    assert_eq!(src.source_excerpt.as_deref(), Some("excerpt of create"));

    // Skill 2 is gone but its history is one timeline: the create is
    // linked to the skill the later delete named. No baseline.
    let h2 = ts.skill_revisions(agent, SkillId(s2)).await.unwrap();
    let got: Vec<_> = h2.iter().map(summary).collect();
    assert_eq!(
        got,
        [
            (SkillRevisionAction::Delete, SkillChangeVia::Chat, "111"),
            (SkillRevisionAction::Create, SkillChangeVia::Chat, "222"),
        ]
    );
    assert_eq!(h2[0].before, Some(w1.clone()));
    assert_eq!(h2[0].after, None);
    assert_eq!(h2[1].after, Some(w1.clone()));
    assert_eq!(
        ts.skill_id_in_history(agent, "出貨審核流程").await.unwrap(),
        Some(SkillId(s2))
    );

    // Skill 3 only has its baseline.
    let h3 = ts.skill_revisions(agent, SkillId(s3)).await.unwrap();
    assert_eq!(h3.len(), 1);
    assert_eq!(h3[0].action, SkillRevisionAction::Baseline);
    assert_eq!(h3[0].after, Some(c1.clone()));

    // Every existing skill has a baseline; nothing else was backfilled.
    let all = ts
        .agent_skill_revisions(agent, &SkillRevisionFilter::default())
        .await
        .unwrap();
    assert_eq!(all.revisions.len(), 6);
    let order: Vec<_> = all
        .revisions
        .iter()
        .rev()
        .map(|r| (r.skill_name().to_owned(), r.action))
        .collect();
    assert_eq!(
        order,
        [
            ("口語對照表".to_owned(), SkillRevisionAction::Create),
            ("口語對照表".to_owned(), SkillRevisionAction::Update),
            ("出貨審核流程".to_owned(), SkillRevisionAction::Create),
            ("出貨審核流程".to_owned(), SkillRevisionAction::Delete),
            ("console".to_owned(), SkillRevisionAction::Baseline),
            ("口語對照表".to_owned(), SkillRevisionAction::Baseline),
        ]
    );

    // Pending proposals expired; others unchanged; the table is kept.
    let status = |id: Uuid| {
        let raw = raw.clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT status, decided_at FROM skill_proposals WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&raw)
            .await
            .unwrap()
        }
    };
    let (st, decided) = status(pending).await;
    assert_eq!(st, "expired");
    assert!(decided.is_some());
    assert_eq!(status(rejected).await.0, "rejected");
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_proposals")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(n, 6);

    // "升級保留設定": the setting keeps its value.
    assert_eq!(
        ts.chat_skill_edits_enabled(agent).await.unwrap(),
        Some(true)
    );
    assert_eq!(
        ts.chat_skill_edits_enabled(quiet).await.unwrap(),
        Some(false)
    );

    // The backfilled history is usable: restore the deleted skill and roll
    // skill 1 back to the proposal's version.
    let owner = SkillChangeActor::console("111", None, TenantRole::Owner);
    let back = ts
        .restore_skill(agent, h2[1].id, &owner, at(8))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(back.skill.id, SkillId(s2));
    assert_eq!(back.skill.body, "step 1");
    let rolled = ts
        .restore_skill(agent, upd.id, &owner, at(8))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rolled.skill.body, v2.body);
    assert_eq!(rolled.revision.before, Some(v3));
}

#[tokio::test]
async fn upgrade_of_an_empty_database_is_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_at_0018(dir.path()).await;
    pool.close().await;
    let _store = Store::open(&path).await.unwrap();
    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_revisions")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(n, 0);
}
