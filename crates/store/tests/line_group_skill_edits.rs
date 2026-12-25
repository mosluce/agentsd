//! line-group-skill-edit-mode, store side: migration 0020, the per-group
//! mode, non-member (guest) skill changes and the security events.

use std::path::Path;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, TenantId, TenantRole};
use agents_store::{
    AgentDefinition, EventDetail, GroupRedeem, LineCodeKind, NewSecurityEvent, SecurityEventKind,
    SkillChangeActor, SkillChangeVia, SkillChatSource, SkillDraft, SkillEditMode, Store,
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

fn t(n: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap() + Duration::seconds(n)
}

async fn claim(s: &Store, tenant: TenantId, owner: &str, group: &str, now: DateTime<Utc>) {
    let code = s
        .tenant(tenant)
        .create_line_code(LineCodeKind::Group, owner, now)
        .await
        .unwrap()
        .code;
    let r = s
        .operator()
        .redeem_group_code(&code, group, "Group", 100, 10, now)
        .await
        .unwrap();
    assert!(matches!(r, GroupRedeem::Claimed { .. }), "{r:?}");
}

#[tokio::test]
async fn migration_0020_defaults_existing_groups_to_owner_only_and_checks_values() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0020" {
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
    // A tenant with a claimed group at 0019.
    let tid = TenantId::random();
    sqlx::query("INSERT INTO tenants (id, name, status, created_at, updated_at) VALUES (?, 'A', 'active', ?, ?)")
        .bind(tid.to_string())
        .bind(t(0))
        .bind(t(0))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO line_group_claims (group_id, tenant_id, group_name, claimed_by, claimed_at)
         VALUES ('Cold', ?, 'Old group', 'owner-a', ?)",
    )
    .bind(tid.to_string())
    .bind(t(0))
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let claims = store.tenant(tid).line_group_claims().await.unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].skill_edits, SkillEditMode::OwnerOnly);

    let pool = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let bad = sqlx::query("UPDATE line_group_claims SET skill_edits = 'everyone'")
        .execute(&pool)
        .await;
    assert!(bad.is_err(), "CHECK must reject unknown modes");
}

#[tokio::test]
async fn new_claim_defaults_to_owner_only_and_mode_roundtrips() {
    let s = Store::open_in_memory().await.unwrap();
    let a = s.operator().create_tenant("A", "ua").await.unwrap().id;
    claim(&s, a, "ua", "g1", t(0)).await;
    let ts = s.tenant(a);
    assert_eq!(
        ts.line_group_skill_edits("g1").await.unwrap(),
        Some(SkillEditMode::OwnerOnly)
    );
    assert!(
        ts.set_line_group_skill_edits("g1", SkillEditMode::Auto)
            .await
            .unwrap()
    );
    assert_eq!(
        ts.line_group_skill_edits("g1").await.unwrap(),
        Some(SkillEditMode::Auto)
    );
    let list = ts.line_group_claims().await.unwrap();
    assert_eq!(list[0].skill_edits, SkillEditMode::Auto);
    assert_eq!(
        ts.line_group_claim("g1")
            .await
            .unwrap()
            .unwrap()
            .skill_edits,
        SkillEditMode::Auto
    );
    let (_, owner_view) = s.operator().line_group_owner("g1").await.unwrap().unwrap();
    assert_eq!(owner_view.skill_edits, SkillEditMode::Auto);
    assert!(
        ts.set_line_group_skill_edits("g1", SkillEditMode::OwnerOnly)
            .await
            .unwrap()
    );
    assert_eq!(
        ts.line_group_skill_edits("g1").await.unwrap(),
        Some(SkillEditMode::OwnerOnly)
    );
}

#[tokio::test]
async fn release_then_reclaim_resets_mode() {
    let s = Store::open_in_memory().await.unwrap();
    let a = s.operator().create_tenant("A", "ua").await.unwrap().id;
    claim(&s, a, "ua", "g1", t(0)).await;
    let ts = s.tenant(a);
    ts.set_line_group_skill_edits("g1", SkillEditMode::Auto)
        .await
        .unwrap();
    assert!(ts.release_line_group("g1").await.unwrap());
    assert_eq!(ts.line_group_skill_edits("g1").await.unwrap(), None);
    claim(&s, a, "ua", "g1", t(10)).await;
    assert_eq!(
        ts.line_group_skill_edits("g1").await.unwrap(),
        Some(SkillEditMode::OwnerOnly)
    );
}

#[tokio::test]
async fn other_tenants_group_reads_none_and_writes_false() {
    let s = Store::open_in_memory().await.unwrap();
    let a = s.operator().create_tenant("A", "ua").await.unwrap().id;
    let b = s.operator().create_tenant("B", "ub").await.unwrap().id;
    claim(&s, a, "ua", "g1", t(0)).await;
    let tb = s.tenant(b);
    assert_eq!(tb.line_group_skill_edits("g1").await.unwrap(), None);
    assert!(
        !tb.set_line_group_skill_edits("g1", SkillEditMode::Auto)
            .await
            .unwrap()
    );
    assert_eq!(tb.line_group_skill_edits("nope").await.unwrap(), None);
    assert_eq!(
        s.tenant(a).line_group_skill_edits("g1").await.unwrap(),
        Some(SkillEditMode::OwnerOnly)
    );
}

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

fn guest() -> SkillChangeActor {
    SkillChangeActor::chat_guest(
        "line:Uguest",
        Some("小明".into()),
        SkillChatSource {
            channel_kind: "line".into(),
            guild_id: None,
            channel_id: Some("Cgroup".into()),
            thread_id: Some("Cgroup".into()),
            run_id: "run-1".into(),
            source_excerpt: Some("把手冊寫成技能".into()),
        },
    )
}

#[tokio::test]
async fn guest_change_is_recorded_without_role_and_with_chat_source() {
    let s = Store::open_in_memory().await.unwrap();
    let a = s.operator().create_tenant("A", "ua").await.unwrap().id;
    let ts = s.tenant(a);
    let key = ts.create_agent(def("one")).await.unwrap().key;
    let actor = guest();
    assert_eq!(actor.role, None);
    assert_eq!(actor.via(), SkillChangeVia::Chat);
    let skill = ts
        .create_skill(
            key,
            &SkillDraft::new("手冊", "When x", "step 1"),
            &actor,
            t(1),
        )
        .await
        .unwrap()
        .unwrap()
        .skill;
    let revs = ts.skill_revisions(key, skill.id).await.unwrap();
    assert_eq!(revs.len(), 1);
    let r = &revs[0];
    assert_eq!(r.actor_id, "line:Uguest");
    assert_eq!(r.actor_name.as_deref(), Some("小明"));
    assert_eq!(r.actor_role, None);
    assert_eq!(r.via, SkillChangeVia::Chat);
    let c = r.chat.as_ref().unwrap();
    assert_eq!(c.channel_kind, "line");
    assert_eq!(c.channel_id.as_deref(), Some("Cgroup"));
    assert_eq!(c.run_id, "run-1");
    assert_eq!(c.source_excerpt.as_deref(), Some("把手冊寫成技能"));

    // A member's change keeps its role.
    let member = SkillChangeActor::console("ua", None, TenantRole::Owner);
    ts.update_skill(
        key,
        skill.id,
        &SkillDraft::new("手冊", "When x", "step 2"),
        &member,
        t(2),
    )
    .await
    .unwrap()
    .unwrap();
    let revs = ts.skill_revisions(key, skill.id).await.unwrap();
    assert_eq!(revs[0].actor_role, Some(TenantRole::Owner));
}

#[tokio::test]
async fn security_events_for_mode_change_and_guest_skill_change() {
    let s = Store::open_in_memory().await.unwrap();
    let a = s.operator().create_tenant("A", "ua").await.unwrap().id;
    let log = s.security_events();

    let ev = NewSecurityEvent::line_group_skill_edits_changed("客戶群", SkillEditMode::Auto)
        .tenant(a)
        .actor("ua")
        .ip(Some("203.0.113.7".parse().unwrap()));
    log.record(&ev, t(1)).await.unwrap();

    let ev =
        NewSecurityEvent::skill_change(SecurityEventKind::SkillUpdated, "one", "手冊", &guest())
            .tenant(a);
    log.record(&ev, t(2)).await.unwrap();

    let rows = log.list_for_tenant(a, 10).await.unwrap();
    assert_eq!(rows.len(), 2);
    let guest_ev = &rows[0];
    assert_eq!(guest_ev.kind, SecurityEventKind::SkillUpdated);
    assert_eq!(guest_ev.actor_user_id.as_deref(), Some("line:Uguest"));
    assert_eq!(guest_ev.subject.as_deref(), Some("手冊"));
    // The event never carries the group, the message or the content.
    assert_eq!(
        guest_ev.detail,
        EventDetail {
            agent: Some("one".into()),
            skill_via: Some(SkillChangeVia::Chat),
            channel_kind: Some("line".into()),
            ..EventDetail::default()
        }
    );

    let mode_ev = &rows[1];
    assert_eq!(mode_ev.kind, SecurityEventKind::LineGroupSkillEditsChanged);
    assert_eq!(mode_ev.kind.as_str(), "line_group_skill_edits_changed");
    assert_eq!(
        SecurityEventKind::parse("line_group_skill_edits_changed"),
        Some(SecurityEventKind::LineGroupSkillEditsChanged)
    );
    assert_eq!(mode_ev.subject.as_deref(), Some("客戶群"));
    assert_eq!(mode_ev.detail.skill_edits, Some(SkillEditMode::Auto));
    assert_eq!(mode_ev.actor_user_id.as_deref(), Some("ua"));
    assert_eq!(mode_ev.client_ip, Some("203.0.113.7".parse().unwrap()));
}
