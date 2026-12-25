//! Blind acceptance tests (skill-direct-apply, storage layer), written from
//! the spec deltas only: every change writes a revision in the same
//! transaction, 200 revisions per skill are kept, restores (including of a
//! deleted skill) follow the limits, history survives deletion of a skill
//! and goes with the agent and the tenant, tenants never see each other's
//! revisions, and the upgrade keeps the setting and backfills history.

use std::path::Path;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, TenantId, TenantRole};
use agents_store::{
    AgentDefinition, MAX_SKILL_REVISIONS_PER_SKILL, MAX_SKILLS_PER_AGENT, SkillChangeActor,
    SkillChangeVia, SkillChatSource, SkillDraft, SkillError, SkillRevisionAction,
    SkillRevisionFilter, Store, TenantStore,
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};
use uuid::Uuid;

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

fn t(n: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap() + Duration::seconds(n)
}

fn console_owner() -> SkillChangeActor {
    SkillChangeActor::console("owner-a", None, TenantRole::Owner)
}

fn line_admin() -> SkillChangeActor {
    SkillChangeActor::chat(
        "admin-a",
        Some("阿明".into()),
        TenantRole::Admin,
        SkillChatSource {
            channel_kind: "line".into(),
            guild_id: None,
            channel_id: Some("Cgroup".into()),
            thread_id: Some("Cgroup".into()),
            run_id: "run-77".into(),
            source_excerpt: Some("@OA 口語對照表改一下".into()),
        },
    )
}

fn d(name: &str, body: &str) -> SkillDraft {
    SkillDraft::new(name, format!("When {name}"), body)
}

struct World {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    store: Store,
    a: TenantStore,
    a_id: TenantId,
    b: TenantStore,
    a1: AgentKey,
    a2: AgentKey,
    b1: AgentKey,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let store = Store::open(&path).await.unwrap();
    let op = store.operator();
    let ta = op.create_tenant("A", "owner-a").await.unwrap();
    let tb = op.create_tenant("B", "owner-b").await.unwrap();
    let a = store.tenant(ta.id);
    a.add_member("admin-a", TenantRole::Admin).await.unwrap();
    let b = store.tenant(tb.id);
    let a1 = a.create_agent(def("one")).await.unwrap().key;
    let a2 = a.create_agent(def("two")).await.unwrap().key;
    let b1 = b.create_agent(def("one")).await.unwrap().key;
    World {
        _dir: dir,
        path,
        store,
        a,
        a_id: ta.id,
        b,
        a1,
        a2,
        b1,
    }
}

async fn raw(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

async fn count(pool: &SqlitePool, sql: &str, bind: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(bind.to_owned())
        .fetch_one(pool)
        .await
        .unwrap()
}

// ---- 技能更新紀錄 ----

#[tokio::test]
async fn chat_change_records_full_snapshots_actor_role_and_source() {
    // 「聊天中的修改留下紀錄」
    let w = world().await;
    let s =
        w.a.create_skill(w.a1, &d("口語對照表", "老樣子 = A"), &console_owner(), t(1))
            .await
            .unwrap()
            .unwrap();
    let up =
        w.a.update_skill(
            w.a1,
            s.skill.id,
            &d("口語對照表", "老樣子 = A 款 10 箱"),
            &line_admin(),
            t(2),
        )
        .await
        .unwrap()
        .unwrap();
    let r = up.revision;
    assert_eq!(r.action, SkillRevisionAction::Update);
    let before = r.before.as_ref().unwrap();
    let after = r.after.as_ref().unwrap();
    assert_eq!(before.name, "口語對照表");
    assert_eq!(before.description, "When 口語對照表");
    assert_eq!(before.body, "老樣子 = A");
    assert_eq!(after.body, "老樣子 = A 款 10 箱");
    assert_eq!(r.actor_id, "admin-a");
    assert_eq!(r.actor_role, Some(TenantRole::Admin));
    assert_eq!(r.via, SkillChangeVia::Chat);
    let chat = r.chat.as_ref().unwrap();
    assert_eq!(chat.channel_kind, "line");
    assert_eq!(chat.channel_id.as_deref(), Some("Cgroup"));
    assert_eq!(chat.run_id, "run-77");
    assert_eq!(chat.source_excerpt.as_deref(), Some("@OA 口語對照表改一下"));
    assert_eq!(r.created_at, t(2));
    // The console one is marked as console.
    let revs = w.a.skill_revisions(w.a1, s.skill.id).await.unwrap();
    assert_eq!(revs.len(), 2);
    assert_eq!(revs[1].via, SkillChangeVia::Console);
    assert!(revs[1].chat.is_none());
    assert!(revs[1].before.is_none());
}

#[tokio::test]
async fn failed_revision_write_leaves_the_skill_unchanged() {
    // 「寫入失敗時不修改」
    let w = world().await;
    let s =
        w.a.create_skill(w.a1, &d("kept", "v1"), &console_owner(), t(1))
            .await
            .unwrap()
            .unwrap();
    let pool = raw(&w.path).await;
    sqlx::query(
        "CREATE TRIGGER no_revisions BEFORE INSERT ON skill_revisions
         BEGIN SELECT RAISE(ABORT, 'revision write failed'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let up =
        w.a.update_skill(w.a1, s.skill.id, &d("kept", "v2"), &console_owner(), t(2))
            .await;
    assert!(
        !matches!(up, Ok(Ok(_))),
        "update reported success without a revision"
    );
    let del =
        w.a.delete_skill(w.a1, s.skill.id, &console_owner(), t(3))
            .await;
    assert!(!matches!(del, Ok(Ok(_))));
    let new =
        w.a.create_skill(w.a1, &d("fresh", "x"), &console_owner(), t(4))
            .await;
    assert!(!matches!(new, Ok(Ok(_))));
    let rev = w.a.skill_revisions(w.a1, s.skill.id).await.unwrap()[0].id;
    let restore = w.a.restore_skill(w.a1, rev, &console_owner(), t(5)).await;
    assert!(!matches!(restore, Ok(Ok(_))));

    let skills = w.a.skills(w.a1).await.unwrap();
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].body, "v1");
    assert_eq!(
        w.a.skill_revisions(w.a1, s.skill.id).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn history_survives_deletion() {
    // 「刪除後仍可查到紀錄」
    let w = world().await;
    let s =
        w.a.create_skill(w.a1, &d("出貨審核流程", "v1"), &console_owner(), t(1))
            .await
            .unwrap()
            .unwrap();
    w.a.update_skill(
        w.a1,
        s.skill.id,
        &d("出貨審核流程", "v2"),
        &line_admin(),
        t(2),
    )
    .await
    .unwrap()
    .unwrap();
    let del =
        w.a.delete_skill(w.a1, s.skill.id, &line_admin(), t(3))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(del.revision.action, SkillRevisionAction::Delete);
    assert!(del.revision.after.is_none());
    assert_eq!(del.revision.before.as_ref().unwrap().body, "v2");
    assert!(
        w.a.skill_by_name(w.a1, "出貨審核流程")
            .await
            .unwrap()
            .is_none()
    );
    assert!(w.a.skill_index(w.a1).await.unwrap().is_empty());
    let revs = w.a.skill_revisions(w.a1, s.skill.id).await.unwrap();
    let actions: Vec<_> = revs.iter().map(|r| r.action).collect();
    assert_eq!(
        actions,
        vec![
            SkillRevisionAction::Delete,
            SkillRevisionAction::Update,
            SkillRevisionAction::Create
        ]
    );
    // The agent-wide list includes the deleted skill's revisions.
    let page =
        w.a.agent_skill_revisions(
            w.a1,
            &SkillRevisionFilter {
                limit: 50,
                ..SkillRevisionFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.revisions.len(), 3);
    assert_eq!(
        w.a.skill_id_in_history(w.a1, "出貨審核流程").await.unwrap(),
        Some(s.skill.id)
    );
}

#[tokio::test]
async fn keeps_the_newest_200_revisions_per_skill() {
    // 「超過保留上限」
    assert_eq!(MAX_SKILL_REVISIONS_PER_SKILL, 200);
    let w = world().await;
    let s =
        w.a.create_skill(w.a1, &d("busy", "v0"), &console_owner(), t(0))
            .await
            .unwrap()
            .unwrap();
    let other =
        w.a.create_skill(w.a1, &d("quiet", "q"), &console_owner(), t(0))
            .await
            .unwrap()
            .unwrap();
    let first = s.revision.id;
    for i in 1..200 {
        w.a.update_skill(
            w.a1,
            s.skill.id,
            &d("busy", &format!("v{i}")),
            &console_owner(),
            t(i),
        )
        .await
        .unwrap()
        .unwrap();
    }
    let revs = w.a.skill_revisions(w.a1, s.skill.id).await.unwrap();
    assert_eq!(revs.len(), 200);
    assert_eq!(revs.last().unwrap().id, first);
    // The 201st: written, the oldest goes.
    let last =
        w.a.update_skill(
            w.a1,
            s.skill.id,
            &d("busy", "v200"),
            &console_owner(),
            t(200),
        )
        .await
        .unwrap()
        .unwrap();
    let revs = w.a.skill_revisions(w.a1, s.skill.id).await.unwrap();
    assert_eq!(revs.len(), 200);
    assert_eq!(revs[0].id, last.revision.id);
    assert!(revs.iter().all(|r| r.id != first), "oldest kept");
    assert!(w.a.skill_revision(w.a1, first).await.unwrap().is_none());
    // Other skills' revisions untouched.
    assert_eq!(
        w.a.skill_revisions(w.a1, other.skill.id)
            .await
            .unwrap()
            .len(),
        1
    );
}

// ---- 復原技能版本 ----

#[tokio::test]
async fn restore_to_a_previous_version_adds_a_revision() {
    // 「復原到上一版」
    let w = world().await;
    let s =
        w.a.create_skill(w.a1, &d("口語對照表", "good"), &console_owner(), t(1))
            .await
            .unwrap()
            .unwrap();
    let bad =
        w.a.update_skill(
            w.a1,
            s.skill.id,
            &d("口語對照表", "broken"),
            &line_admin(),
            t(2),
        )
        .await
        .unwrap()
        .unwrap();
    let r =
        w.a.restore_skill(w.a1, s.revision.id, &console_owner(), t(3))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(r.skill.body, "good");
    assert_eq!(r.revision.action, SkillRevisionAction::Restore);
    assert_eq!(r.revision.restored_from, Some(s.revision.id));
    assert_eq!(r.revision.before.as_ref().unwrap().body, "broken");
    assert_eq!(r.revision.after.as_ref().unwrap().body, "good");
    let revs = w.a.skill_revisions(w.a1, s.skill.id).await.unwrap();
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].id, r.revision.id);
    let kept = revs.iter().find(|x| x.id == bad.revision.id).unwrap();
    assert_eq!(kept.after.as_ref().unwrap().body, "broken");
    assert_eq!(
        w.a.skill_by_name(w.a1, "口語對照表")
            .await
            .unwrap()
            .unwrap()
            .body,
        "good"
    );
}

#[tokio::test]
async fn restore_of_a_deleted_skill_and_its_refusals() {
    // 「還原已刪除的技能」「名稱衝突」, limit
    let w = world().await;
    let s =
        w.a.create_skill(
            w.a1,
            &d("出貨審核流程", "check twice"),
            &console_owner(),
            t(1),
        )
        .await
        .unwrap()
        .unwrap();
    let del =
        w.a.delete_skill(w.a1, s.skill.id, &console_owner(), t(2))
            .await
            .unwrap()
            .unwrap();
    // A delete revision has no content.
    assert!(
        w.a.restore_skill(w.a1, del.revision.id, &console_owner(), t(3))
            .await
            .unwrap()
            .is_err()
    );
    // Name conflict (ignoring case).
    let taken =
        w.a.create_skill(w.a1, &d("出貨審核流程", "other"), &console_owner(), t(4))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        w.a.restore_skill(w.a1, s.revision.id, &console_owner(), t(5))
            .await
            .unwrap()
            .err(),
        Some(SkillError::DuplicateName)
    );
    let lat =
        w.a.create_skill(w.a1, &d("Latin", "l"), &console_owner(), t(5))
            .await
            .unwrap()
            .unwrap();
    w.a.delete_skill(w.a1, lat.skill.id, &console_owner(), t(5))
        .await
        .unwrap()
        .unwrap();
    w.a.create_skill(w.a1, &d("LATIN", "L"), &console_owner(), t(5))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        w.a.restore_skill(w.a1, lat.revision.id, &console_owner(), t(5))
            .await
            .unwrap()
            .err(),
        Some(SkillError::DuplicateName)
    );
    assert_eq!(
        w.a.skill_by_name(w.a1, "出貨審核流程")
            .await
            .unwrap()
            .unwrap()
            .body,
        "other"
    );
    assert_eq!(
        w.a.skill_revisions(w.a1, s.skill.id).await.unwrap().len(),
        2
    );

    // Free the name, fill the agent to the limit: refused for the limit.
    w.a.delete_skill(w.a1, taken.skill.id, &console_owner(), t(6))
        .await
        .unwrap()
        .unwrap();
    let have = w.a.skills(w.a1).await.unwrap().len() as u32;
    for i in have..MAX_SKILLS_PER_AGENT {
        w.a.create_skill(
            w.a1,
            &d(&format!("filler-{i}"), "f"),
            &console_owner(),
            t(7),
        )
        .await
        .unwrap()
        .unwrap();
    }
    assert_eq!(
        w.a.restore_skill(w.a1, s.revision.id, &console_owner(), t(8))
            .await
            .unwrap()
            .err(),
        Some(SkillError::TooManySkills)
    );
    // Room again: comes back under the same id, on the same timeline.
    let filler = w.a.skill_by_name(w.a1, "filler-19").await.unwrap().unwrap();
    w.a.delete_skill(w.a1, filler.id, &console_owner(), t(9))
        .await
        .unwrap()
        .unwrap();
    let back =
        w.a.restore_skill(w.a1, s.revision.id, &line_admin(), t(10))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(back.skill.id, s.skill.id);
    assert_eq!(back.skill.body, "check twice");
    let revs = w.a.skill_revisions(w.a1, s.skill.id).await.unwrap();
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].action, SkillRevisionAction::Restore);
    assert_eq!(revs[0].via, SkillChangeVia::Chat);
    assert!(
        w.a.skill_index(w.a1)
            .await
            .unwrap()
            .iter()
            .any(|e| e.name == "出貨審核流程")
    );
}

#[tokio::test]
async fn restore_checks_the_limits() {
    // 「技能的數量與長度上限」: a restore over the limits is refused. An old
    // revision cannot exceed today's limits, so only the count matters;
    // here we check the other agent's revisions are not reachable either.
    let w = world().await;
    let s =
        w.a.create_skill(w.a1, &d("x", "1"), &console_owner(), t(1))
            .await
            .unwrap()
            .unwrap();
    // Same tenant, other agent: not found.
    assert_eq!(
        w.a.restore_skill(w.a2, s.revision.id, &console_owner(), t(2))
            .await
            .unwrap()
            .err(),
        Some(SkillError::RevisionNotFound)
    );
    assert!(
        w.a.skill_revision(w.a2, s.revision.id)
            .await
            .unwrap()
            .is_none()
    );
}

// ---- isolation and deletion ----

#[tokio::test]
async fn other_tenants_cannot_see_or_restore_revisions() {
    // 「其他租戶的紀錄」 (storage)
    let w = world().await;
    let s =
        w.a.create_skill(w.a1, &d("secret", "body"), &console_owner(), t(1))
            .await
            .unwrap()
            .unwrap();
    // Same agent key, other tenant; and B's own agent.
    for agent in [w.a1, w.b1] {
        assert!(
            w.b.skill_revision(agent, s.revision.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            w.b.skill_revisions(agent, s.skill.id)
                .await
                .unwrap()
                .is_empty()
        );
        let page =
            w.b.agent_skill_revisions(
                agent,
                &SkillRevisionFilter {
                    limit: 50,
                    ..SkillRevisionFilter::default()
                },
            )
            .await
            .unwrap();
        assert!(page.revisions.is_empty());
        assert_eq!(
            w.b.restore_skill(
                agent,
                s.revision.id,
                &SkillChangeActor::console("owner-b", None, TenantRole::Owner),
                t(2)
            )
            .await
            .unwrap()
            .err(),
            Some(SkillError::RevisionNotFound)
        );
    }
    assert!(w.b.skills(w.b1).await.unwrap().is_empty());
    assert_eq!(
        w.a.skill_revisions(w.a1, s.skill.id).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn agent_filter_by_actor_and_via() {
    // 「篩選變動總覽」 (storage)
    let w = world().await;
    let s =
        w.a.create_skill(w.a1, &d("one", "1"), &console_owner(), t(1))
            .await
            .unwrap()
            .unwrap();
    w.a.update_skill(w.a1, s.skill.id, &d("one", "2"), &line_admin(), t(2))
        .await
        .unwrap()
        .unwrap();
    let g =
        w.a.create_skill(w.a1, &d("gone", "g"), &line_admin(), t(3))
            .await
            .unwrap()
            .unwrap();
    w.a.delete_skill(w.a1, g.skill.id, &console_owner(), t(4))
        .await
        .unwrap()
        .unwrap();
    let q = |actor: Option<&str>, via: Option<SkillChangeVia>| SkillRevisionFilter {
        actor: actor.map(str::to_owned),
        via,
        limit: 50,
        ..SkillRevisionFilter::default()
    };
    let chat =
        w.a.agent_skill_revisions(w.a1, &q(None, Some(SkillChangeVia::Chat)))
            .await
            .unwrap()
            .revisions;
    assert_eq!(chat.len(), 2);
    assert!(chat.iter().all(|r| r.via == SkillChangeVia::Chat));
    assert!(
        chat.iter().any(|r| r.skill_id == g.skill.id),
        "deleted skill listed"
    );
    // Newest first.
    assert!(chat[0].id.0 > chat[1].id.0);
    let by_owner =
        w.a.agent_skill_revisions(w.a1, &q(Some("owner-a"), None))
            .await
            .unwrap()
            .revisions;
    assert_eq!(by_owner.len(), 2);
    assert!(by_owner.iter().all(|r| r.actor_id == "owner-a"));
}

#[tokio::test]
async fn deleting_the_agent_or_tenant_removes_skills_and_revisions() {
    // 「刪除 Agent」
    let w = world().await;
    for agent in [w.a1, w.a2] {
        let s =
            w.a.create_skill(agent, &d("s", "b"), &console_owner(), t(1))
                .await
                .unwrap()
                .unwrap();
        w.a.delete_skill(agent, s.skill.id, &console_owner(), t(2))
            .await
            .unwrap()
            .unwrap();
        w.a.create_skill(agent, &d("s2", "b"), &console_owner(), t(3))
            .await
            .unwrap()
            .unwrap();
    }
    w.b.create_skill(
        w.b1,
        &d("b", "b"),
        &SkillChangeActor::console("owner-b", None, TenantRole::Owner),
        t(1),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(w.a.delete_agent(w.a1).await.unwrap());
    let pool = raw(&w.path).await;
    let a1 = w.a1.to_string();
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM skill_revisions WHERE agent_key = ?",
            &a1
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM agent_skills WHERE agent_key = ?",
            &a1
        )
        .await,
        0
    );
    let a2 = w.a2.to_string();
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM skill_revisions WHERE agent_key = ?",
            &a2
        )
        .await,
        3
    );
    // The tenant.
    let tid = w.a_id.to_string();
    w.store.tenant(w.a_id).delete_tenant().await.unwrap();
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM skill_revisions WHERE tenant_id = ?",
            &tid
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM agent_skills WHERE tenant_id = ?",
            &tid
        )
        .await,
        0
    );
    // B untouched.
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM skill_revisions WHERE agent_key = ?",
            &w.b1.to_string()
        )
        .await,
        1
    );
}

#[tokio::test]
async fn new_agents_allow_chat_skill_edits_by_default() {
    // 「允許在聊天中修改技能的設定」: default on.
    let w = world().await;
    assert_eq!(
        w.a.chat_skill_edits_enabled(w.a1).await.unwrap(),
        Some(true)
    );
    assert!(w.a.set_chat_skill_edits_enabled(w.a1, false).await.unwrap());
    assert_eq!(
        w.a.chat_skill_edits_enabled(w.a1).await.unwrap(),
        Some(false)
    );
    assert_eq!(
        w.a.chat_skill_edits_enabled(w.a2).await.unwrap(),
        Some(true)
    );
    // Other tenant's agent: not found / unchanged.
    assert_eq!(w.b.chat_skill_edits_enabled(w.a2).await.unwrap(), None);
    assert!(!w.b.set_chat_skill_edits_enabled(w.a2, false).await.unwrap());
    assert_eq!(
        w.a.chat_skill_edits_enabled(w.a2).await.unwrap(),
        Some(true)
    );
}

// ---- upgrade ----

/// A database with every migration before 0019.
async fn db_before_0019(dir: &Path) -> (std::path::PathBuf, SqlitePool) {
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

#[tokio::test]
async fn upgrade_keeps_the_setting_and_backfills_history() {
    // 「升級保留設定」「升級前的歷史」
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_before_0019(dir.path()).await;
    let tenant = TenantId::random();
    let on = AgentKey::random();
    let off = AgentKey::random();
    sqlx::query(
        "INSERT INTO tenants (id, name, status, created_at, updated_at)
         VALUES (?, 't', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .bind(tenant.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tenant_members (tenant_id, user_id, role, created_at)
         VALUES (?, '111', 'owner', '2026-01-01T00:00:00Z')",
    )
    .bind(tenant.to_string())
    .execute(&pool)
    .await
    .unwrap();
    for (key, slug, enabled) in [(on, "on", 1), (off, "off", 0)] {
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
    // A skill created by an approved proposal, later edited in the console.
    let sid = Uuid::new_v4();
    let created = d("口語對照表", "老樣子 = A");
    let now = d("口語對照表", "老樣子 = A 款 10 箱 (console)");
    let day = |n: u32| Utc.with_ymd_and_hms(2026, 11, n, 9, 0, 0).unwrap();
    sqlx::query(
        "INSERT INTO agent_skills (id, tenant_id, agent_key, name, name_key, description, body,
            updated_by, updated_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, '111', ?, ?)",
    )
    .bind(sid)
    .bind(tenant.to_string())
    .bind(on.to_string())
    .bind(&now.name)
    .bind(now.name.to_lowercase())
    .bind(&now.description)
    .bind(&now.body)
    .bind(day(3))
    .bind(day(1))
    .execute(&pool)
    .await
    .unwrap();
    let payload = json!({"draft": {"name": created.name, "description": created.description, "body": created.body}});
    for (status, decided) in [("approved", Some(day(1))), ("pending", None)] {
        sqlx::query(
            "INSERT INTO skill_proposals (id, tenant_id, agent_key, kind, target_skill_id, payload,
                requested_by, requested_by_name, requested_via_run, origin_channel_kind,
                origin_guild_id, origin_channel_id, origin_thread_id, source_excerpt, status,
                decided_by, decided_at, edited_by_owner, created_at, expires_at)
             VALUES (?, ?, ?, 'create', NULL, ?, 'line:Uabc', '小明', 'run-1', 'line',
                NULL, 'Cgroup', 'Cgroup', 'remember this', ?, ?, ?, 0, ?, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(tenant.to_string())
        .bind(on.to_string())
        .bind(if status == "pending" {
            json!({"draft": {"name": "pending-one", "description": "d", "body": "b"}}).to_string()
        } else {
            payload.to_string()
        })
        .bind(status)
        .bind(decided.map(|_| "111"))
        .bind(decided)
        .bind(day(1))
        .bind(day(1) + Duration::days(7))
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let ts = store.tenant(tenant);
    assert_eq!(ts.chat_skill_edits_enabled(on).await.unwrap(), Some(true));
    assert_eq!(ts.chat_skill_edits_enabled(off).await.unwrap(), Some(false));
    let revs = ts.skill_revisions(on, SkillId(sid)).await.unwrap();
    assert!(revs.len() >= 2, "{revs:?}");
    // Newest: a baseline with today's content.
    assert_eq!(revs[0].action, SkillRevisionAction::Baseline);
    assert_eq!(revs[0].after.as_ref().unwrap().body, now.body);
    // The backfilled creation, with its proposer and chat source.
    let c = revs
        .iter()
        .find(|r| r.action == SkillRevisionAction::Create)
        .expect("backfilled create");
    assert_eq!(c.after.as_ref().unwrap().body, created.body);
    assert_eq!(c.actor_id, "line:Uabc");
    assert_eq!(c.via, SkillChangeVia::Chat);
    let chat = c.chat.as_ref().unwrap();
    assert_eq!(chat.channel_kind, "line");
    assert_eq!(chat.channel_id.as_deref(), Some("Cgroup"));
    // The pending proposal did nothing.
    assert!(ts.skill_by_name(on, "pending-one").await.unwrap().is_none());
    let pool = raw(&path).await;
    let pending: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM skill_proposals WHERE status = 'pending'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending, 0, "pending proposals are dropped at the upgrade");
}

use agents_store::SkillId;
