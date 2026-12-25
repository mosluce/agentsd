use agents_core::TenantRole;
use chrono::{Duration, TimeZone};

use super::*;
use crate::security_events::{NewSecurityEvent, SecurityEventKind, SecurityLog};
use crate::skill_revisions::{SkillChangeVia, SkillChatSource};
use crate::{AgentStore, Store};

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap()
}

fn d(name: &str) -> SkillDraft {
    SkillDraft::new(name, format!("when {name}"), format!("body of {name}"))
}

fn by(id: &str) -> SkillChangeActor {
    SkillChangeActor::console(id, None, TenantRole::Owner)
}

async fn second_agent(store: &Store, agent: &AgentStore, slug: &str) -> AgentKey {
    store
        .tenant(agent.tenant_id())
        .create_agent(crate::test_util::definition(slug))
        .await
        .unwrap()
        .key
}

async fn create(ts: &TenantStore, k: AgentKey, draft: &SkillDraft, who: &str) -> Skill {
    ts.create_skill(k, draft, &by(who), t0())
        .await
        .unwrap()
        .unwrap()
        .skill
}

#[test]
fn validation_enforces_every_limit() {
    use SkillError as E;
    let ok = |n: &str, de: &str, b: &str| validate_skill_draft(&SkillDraft::new(n, de, b));
    assert_eq!(ok("", "d", "b"), Err(E::NameEmpty));
    assert_eq!(ok("   ", "d", "b"), Err(E::NameEmpty));
    assert_eq!(ok("a\nb", "d", "b"), Err(E::NameHasNewline));
    assert_eq!(ok("a\rb", "d", "b"), Err(E::NameHasNewline));
    assert_eq!(
        ok(&"字".repeat(MAX_SKILL_NAME_CHARS + 1), "d", "b"),
        Err(E::NameTooLong)
    );
    assert!(ok(&"字".repeat(MAX_SKILL_NAME_CHARS), "d", "b").is_ok());
    assert_eq!(ok("n", "", "b"), Err(E::DescriptionEmpty));
    assert_eq!(ok("n", " \t ", "b"), Err(E::DescriptionEmpty));
    assert_eq!(ok("n", "a\nb", "b"), Err(E::DescriptionHasNewline));
    assert_eq!(
        ok("n", &"x".repeat(MAX_SKILL_DESCRIPTION_CHARS + 1), "b"),
        Err(E::DescriptionTooLong)
    );
    assert!(ok("n", &"說".repeat(MAX_SKILL_DESCRIPTION_CHARS), "b").is_ok());
    assert_eq!(ok("n", "d", ""), Err(E::BodyEmpty));
    assert_eq!(ok("n", "d", " \n "), Err(E::BodyEmpty));
    assert_eq!(
        ok("n", "d", &"內".repeat(MAX_SKILL_BODY_CHARS + 1)),
        Err(E::BodyTooLong)
    );
    assert!(ok("n", "d", &"內".repeat(MAX_SKILL_BODY_CHARS)).is_ok());
    // Multi-line bodies are fine; name and description are trimmed, the
    // body is kept as given.
    assert_eq!(
        ok("  Name ", " desc ", "line 1\nline 2\n"),
        Ok(SkillDraft::new("Name", "desc", "line 1\nline 2\n"))
    );
}

#[test]
fn limits_and_codes_are_stable() {
    assert_eq!(MAX_SKILLS_PER_AGENT, 20);
    assert_eq!(MAX_SKILL_NAME_CHARS, 40);
    assert_eq!(MAX_SKILL_DESCRIPTION_CHARS, 200);
    assert_eq!(MAX_SKILL_BODY_CHARS, 8000);
    assert_eq!(MAX_SKILL_REVISIONS_PER_SKILL, 200);
    assert_eq!(SkillError::BodyTooLong.as_str(), "body_too_long");
    assert_eq!(SkillError::RevisionNotFound.as_str(), "revision_not_found");
    assert_eq!(SkillError::RestoreOfDelete.as_str(), "restore_of_delete");
    assert!(SkillError::BodyTooLong.to_string().contains("8000"));
    assert_eq!(skill_name_key("  口語 Table "), "口語 table");
}

#[tokio::test]
async fn crud_round_trip_and_index_order() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let b = create(&ts, k, &d("beta"), "owner").await;
    create(&ts, k, &d("Alpha"), "owner").await;
    create(&ts, k, &d("gamma"), "owner").await;
    assert_eq!(b.updated_by, "owner");
    assert_eq!(b.created_at, t0());

    let names: Vec<_> = ts
        .skill_index(k)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["Alpha", "beta", "gamma"]);
    let index = ts.skill_index(k).await.unwrap();
    assert_eq!(index[0].description, "when Alpha");
    let full = ts.skills(k).await.unwrap();
    assert_eq!(full.len(), 3);
    assert_eq!(full[1], b);

    // Lookup ignores case and surrounding whitespace.
    assert_eq!(
        ts.skill_by_name(k, " BETA ").await.unwrap(),
        Some(b.clone())
    );
    assert_eq!(ts.skill(k, b.id).await.unwrap(), Some(b.clone()));
    assert_eq!(ts.skill_by_name(k, "delta").await.unwrap(), None);

    let later = t0() + Duration::hours(1);
    let u = ts
        .update_skill(
            k,
            b.id,
            &SkillDraft::new("Beta", "new d", "new b"),
            &by("o2"),
            later,
        )
        .await
        .unwrap()
        .unwrap()
        .skill;
    assert_eq!(
        (u.name.as_str(), u.description.as_str(), u.body.as_str()),
        ("Beta", "new d", "new b")
    );
    assert_eq!((u.updated_by.as_str(), u.updated_at), ("o2", later));
    assert_eq!(u.created_at, t0());

    let gone = ts
        .delete_skill(k, b.id, &by("o2"), later)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gone.skill, u);
    assert_eq!(
        ts.delete_skill(k, b.id, &by("o2"), later).await.unwrap(),
        Err(SkillError::NotFound)
    );
    assert_eq!(ts.skills(k).await.unwrap().len(), 2);
}

#[tokio::test]
async fn every_write_records_a_revision_with_snapshots() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let chat = SkillChangeActor::chat(
        "222",
        Some("Admin Amy".into()),
        TenantRole::Admin,
        SkillChatSource {
            channel_kind: "line".into(),
            guild_id: None,
            channel_id: Some("group-x".into()),
            thread_id: Some("group-x".into()),
            run_id: "run-1".into(),
            source_excerpt: Some(format!("記住：{}", "長".repeat(300))),
        },
    );
    let c = ts
        .create_skill(k, &d("口語對照表"), &chat, t0())
        .await
        .unwrap()
        .unwrap();
    let r = &c.revision;
    assert_eq!(r.action, SkillRevisionAction::Create);
    assert_eq!(r.skill_id, c.skill.id);
    assert_eq!(r.before, None);
    assert_eq!(r.after, Some(d("口語對照表")));
    assert_eq!(r.actor_id, "222");
    assert_eq!(r.actor_name.as_deref(), Some("Admin Amy"));
    assert_eq!(r.actor_role, Some(TenantRole::Admin));
    assert_eq!(r.via, SkillChangeVia::Chat);
    let src = r.chat.as_ref().unwrap();
    assert_eq!(src.channel_kind, "line");
    assert_eq!(src.channel_id.as_deref(), Some("group-x"));
    assert_eq!(src.run_id, "run-1");
    // The excerpt is cut to the limit.
    assert_eq!(
        src.source_excerpt.as_ref().unwrap().chars().count(),
        MAX_SKILL_SOURCE_EXCERPT_CHARS
    );
    assert_eq!(r.created_at, t0());
    assert_eq!(r.tenant_id, agent.tenant_id());
    assert_eq!(r.agent_key, k);

    let new = SkillDraft::new("口語對照表", "new d", "new b");
    let u = ts
        .update_skill(k, c.skill.id, &new, &by("111"), t0())
        .await
        .unwrap()
        .unwrap();
    let r = &u.revision;
    assert_eq!(r.action, SkillRevisionAction::Update);
    assert_eq!(r.before, Some(d("口語對照表")));
    assert_eq!(r.after, Some(new.clone()));
    assert_eq!(r.via, SkillChangeVia::Console);
    assert_eq!(r.chat, None);
    assert!(r.id > c.revision.id);

    let x = ts
        .delete_skill(k, c.skill.id, &by("111"), t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(x.revision.action, SkillRevisionAction::Delete);
    assert_eq!(x.revision.before, Some(new));
    assert_eq!(x.revision.after, None);
    assert_eq!(x.revision.skill_name(), "口語對照表");

    // The history outlives the skill, newest first.
    let actions: Vec<_> = ts
        .skill_revisions(k, c.skill.id)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.action)
        .collect();
    assert_eq!(
        actions,
        [
            SkillRevisionAction::Delete,
            SkillRevisionAction::Update,
            SkillRevisionAction::Create
        ]
    );
}

#[tokio::test]
async fn refused_writes_record_nothing() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let s = create(&ts, k, &d("n"), "o").await;
    create(&ts, k, &d("m"), "o").await;
    let long = SkillDraft::new("x", "d", "x".repeat(MAX_SKILL_BODY_CHARS + 1));
    assert_eq!(
        ts.create_skill(k, &long, &by("o"), t0()).await.unwrap(),
        Err(SkillError::BodyTooLong)
    );
    assert_eq!(
        ts.create_skill(k, &d("N"), &by("o"), t0()).await.unwrap(),
        Err(SkillError::DuplicateName)
    );
    assert_eq!(
        ts.update_skill(k, s.id, &d("M"), &by("o"), t0())
            .await
            .unwrap(),
        Err(SkillError::DuplicateName)
    );
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_revisions")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(n, 2);
}

/// "寫入失敗時不修改": if the revision cannot be written, the skill change
/// is rolled back with it.
#[tokio::test]
async fn failing_revision_write_leaves_skills_unchanged() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let s = create(&ts, k, &d("keep"), "o").await;
    sqlx::query(
        "CREATE TRIGGER fail_revisions BEFORE INSERT ON skill_revisions
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(store.pool())
    .await
    .unwrap();
    assert!(ts.create_skill(k, &d("new"), &by("o"), t0()).await.is_err());
    assert!(
        ts.update_skill(k, s.id, &SkillDraft::new("keep", "x", "y"), &by("o"), t0())
            .await
            .is_err()
    );
    assert!(ts.delete_skill(k, s.id, &by("o"), t0()).await.is_err());
    assert_eq!(ts.skills(k).await.unwrap(), vec![s.clone()]);
    let rev = ts.skill_revisions(k, s.id).await.unwrap()[0].id;
    assert!(ts.restore_skill(k, rev, &by("o"), t0()).await.is_err());
    assert_eq!(ts.skills(k).await.unwrap(), vec![s]);
}

#[tokio::test]
async fn history_keeps_the_newest_200_per_skill() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let s = create(&ts, k, &d("busy"), "o").await;
    let other = create(&ts, k, &d("other"), "o").await;
    for i in 1..MAX_SKILL_REVISIONS_PER_SKILL {
        ts.update_skill(
            k,
            s.id,
            &SkillDraft::new("busy", "d", format!("v{i}")),
            &by("o"),
            t0(),
        )
        .await
        .unwrap()
        .unwrap();
    }
    let full = ts.skill_revisions(k, s.id).await.unwrap();
    assert_eq!(full.len(), 200);
    let oldest = full.last().unwrap().clone();
    assert_eq!(oldest.action, SkillRevisionAction::Create);

    ts.update_skill(
        k,
        s.id,
        &SkillDraft::new("busy", "d", "v200"),
        &by("o"),
        t0(),
    )
    .await
    .unwrap()
    .unwrap();
    let now = ts.skill_revisions(k, s.id).await.unwrap();
    assert_eq!(now.len(), 200);
    assert_eq!(now[0].after.as_ref().unwrap().body, "v200");
    assert!(now.iter().all(|r| r.id != oldest.id));
    assert_eq!(ts.skill_revision(k, oldest.id).await.unwrap(), None);
    // Other skills' histories are untouched.
    assert_eq!(ts.skill_revisions(k, other.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn other_agents_and_tenants_cannot_see_or_change_skills() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let b = second_agent(&store, &agent, "b").await;
    let s = create(&ts, agent.key(), &d("口語對照表"), "owner").await;

    // Same tenant, other agent.
    assert!(ts.skills(b).await.unwrap().is_empty());
    assert!(ts.skill_index(b).await.unwrap().is_empty());
    assert_eq!(ts.skill_by_name(b, "口語對照表").await.unwrap(), None);
    assert_eq!(ts.skill(b, s.id).await.unwrap(), None);
    assert_eq!(
        ts.update_skill(b, s.id, &d("x"), &by("o"), t0())
            .await
            .unwrap(),
        Err(SkillError::NotFound)
    );
    assert_eq!(
        ts.delete_skill(b, s.id, &by("o"), t0()).await.unwrap(),
        Err(SkillError::NotFound)
    );
    // The same name is free for the other agent.
    create(&ts, b, &d("口語對照表"), "owner").await;

    // Other tenant, even with the right agent key.
    let other = store.operator().create_tenant("o", "x").await.unwrap();
    let ots = store.tenant(other.id);
    assert!(ots.skills(agent.key()).await.unwrap().is_empty());
    assert_eq!(
        ots.skill_by_name(agent.key(), "口語對照表").await.unwrap(),
        None
    );
    assert_eq!(
        ots.update_skill(agent.key(), s.id, &d("x"), &by("o"), t0())
            .await
            .unwrap(),
        Err(SkillError::NotFound)
    );
    assert_eq!(
        ots.delete_skill(agent.key(), s.id, &by("o"), t0())
            .await
            .unwrap(),
        Err(SkillError::NotFound)
    );
    assert!(matches!(
        ots.create_skill(agent.key(), &d("y"), &by("o"), t0()).await,
        Err(StoreError::NotFound(_))
    ));
    assert_eq!(ts.skill(agent.key(), s.id).await.unwrap(), Some(s));
}

#[tokio::test]
async fn names_are_unique_ignoring_case() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let one = create(&ts, k, &d("Shipping Review"), "o").await;
    assert_eq!(
        ts.create_skill(k, &d("  shipping review "), &by("o"), t0())
            .await
            .unwrap(),
        Err(SkillError::DuplicateName)
    );
    let two = create(&ts, k, &d("Other"), "o").await;
    // Renaming onto another skill is refused; changing the case of its own
    // name is fine.
    assert_eq!(
        ts.update_skill(k, two.id, &d("SHIPPING REVIEW"), &by("o"), t0())
            .await
            .unwrap(),
        Err(SkillError::DuplicateName)
    );
    let renamed = ts
        .update_skill(k, one.id, &d("shipping REVIEW"), &by("o"), t0())
        .await
        .unwrap()
        .unwrap()
        .skill;
    assert_eq!(renamed.name, "shipping REVIEW");
}

#[tokio::test]
async fn invalid_drafts_are_rejected_without_writing() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let long = SkillDraft::new("n", "d", "x".repeat(MAX_SKILL_BODY_CHARS + 1));
    assert_eq!(
        ts.create_skill(k, &long, &by("o"), t0()).await.unwrap(),
        Err(SkillError::BodyTooLong)
    );
    let s = create(&ts, k, &d("n"), "o").await;
    assert_eq!(
        ts.update_skill(k, s.id, &SkillDraft::new("n", "a\nb", "b"), &by("o"), t0())
            .await
            .unwrap(),
        Err(SkillError::DescriptionHasNewline)
    );
    assert_eq!(ts.skills(k).await.unwrap(), vec![s]);
}

#[tokio::test]
async fn at_most_twenty_skills_per_agent() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let b = second_agent(&store, &agent, "b").await;
    for i in 0..MAX_SKILLS_PER_AGENT {
        create(&ts, agent.key(), &d(&format!("s{i}")), "o").await;
    }
    assert_eq!(
        ts.create_skill(agent.key(), &d("one more"), &by("o"), t0())
            .await
            .unwrap(),
        Err(SkillError::TooManySkills)
    );
    // The limit is per agent.
    create(&ts, b, &d("one more"), "o").await;
}

#[tokio::test]
async fn chat_skill_edits_flag_defaults_on_and_is_tenant_scoped() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    assert_eq!(ts.chat_skill_edits_enabled(k).await.unwrap(), Some(true));
    assert!(ts.set_chat_skill_edits_enabled(k, false).await.unwrap());
    assert_eq!(ts.chat_skill_edits_enabled(k).await.unwrap(), Some(false));
    // Only that column changes; it keeps its old name (design D8).
    assert_eq!(ts.schedule_tools_enabled(k).await.unwrap(), Some(true));
    let raw: bool = sqlx::query_scalar("SELECT skill_proposals_enabled FROM agents")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert!(!raw);

    let other = store.operator().create_tenant("o", "x").await.unwrap();
    let ots = store.tenant(other.id);
    assert_eq!(ots.chat_skill_edits_enabled(k).await.unwrap(), None);
    assert!(!ots.set_chat_skill_edits_enabled(k, true).await.unwrap());
    assert_eq!(ts.chat_skill_edits_enabled(k).await.unwrap(), Some(false));
}

#[tokio::test]
async fn deleting_the_agent_deletes_its_skills_and_revisions() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let s = create(&ts, agent.key(), &d("n"), "o").await;
    ts.delete_skill(agent.key(), s.id, &by("o"), t0())
        .await
        .unwrap()
        .unwrap();
    create(&ts, agent.key(), &d("m"), "o").await;
    assert!(ts.delete_agent(agent.key()).await.unwrap());
    for table in ["agent_skills", "skill_revisions"] {
        let n: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(n, 0, "{table}");
    }
}

#[tokio::test]
async fn skill_security_events_hold_identifiers_only() {
    let (store, agent) = crate::test_util::agent("writer").await;
    let ts = store.tenant(agent.tenant_id());
    let draft = SkillDraft::new(
        "口語對照表",
        "SECRET-DESCRIPTION when customers use slang",
        "SECRET-BODY 老樣子 = A 款 10 箱",
    );
    let chat = SkillChangeActor::chat(
        "111",
        Some("Owner".into()),
        TenantRole::Owner,
        SkillChatSource {
            channel_kind: "line".into(),
            guild_id: Some("SECRET-GUILD".into()),
            channel_id: Some("SECRET-GROUP".into()),
            thread_id: Some("SECRET-GROUP".into()),
            run_id: "SECRET-RUN".into(),
            source_excerpt: Some("SECRET-EXCERPT 老樣子".into()),
        },
    );
    let skill = ts
        .create_skill(agent.key(), &draft, &chat, t0())
        .await
        .unwrap()
        .unwrap()
        .skill;
    let log = SecurityLog::new(&store);
    let console = by("111");
    // Chat events: no client IP, the channel kind instead.
    for kind in [
        SecurityEventKind::SkillCreated,
        SecurityEventKind::SkillUpdated,
        SecurityEventKind::SkillDeleted,
        SecurityEventKind::SkillRestored,
    ] {
        log.record_now(
            NewSecurityEvent::skill_change(kind, agent.slug().as_str(), &skill.name, &chat)
                .tenant(agent.tenant_id()),
        )
        .await;
    }
    // Console events: client IP, no channel kind.
    log.record_now(
        NewSecurityEvent::skill_change(
            SecurityEventKind::SkillRestored,
            agent.slug().as_str(),
            &skill.name,
            &console,
        )
        .tenant(agent.tenant_id())
        .ip(Some("203.0.113.9".parse().unwrap())),
    )
    .await;
    type Row = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT kind, tenant_id, actor_user_id, subject, client_ip, detail FROM security_events
             ORDER BY id",
    )
    .fetch_all(store.pool())
    .await
    .unwrap();
    let kinds: Vec<_> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "skill_created",
            "skill_updated",
            "skill_deleted",
            "skill_restored",
            "skill_restored"
        ]
    );
    for (i, (_, tenant, actor, subject, ip, detail)) in rows.iter().enumerate() {
        assert_eq!(
            tenant.as_deref(),
            Some(agent.tenant_id().to_string().as_str())
        );
        assert_eq!(actor.as_deref(), Some("111"));
        assert_eq!(subject.as_deref(), Some("口語對照表"));
        if i < 4 {
            assert_eq!(ip, &None);
            assert_eq!(
                detail.as_deref(),
                Some(r#"{"agent":"writer","channel":"line","via":"chat"}"#)
            );
        } else {
            assert_eq!(ip.as_deref(), Some("203.0.113.9"));
            assert_eq!(
                detail.as_deref(),
                Some(r#"{"agent":"writer","via":"console"}"#)
            );
        }
    }
    // Read back through the typed API.
    let events = store
        .security_events()
        .list_for_tenant(agent.tenant_id(), 10)
        .await
        .unwrap();
    let chat_event = events
        .iter()
        .find(|e| e.kind == SecurityEventKind::SkillCreated)
        .unwrap();
    assert_eq!(chat_event.detail.skill_via, Some(SkillChangeVia::Chat));
    assert_eq!(chat_event.detail.channel_kind.as_deref(), Some("line"));
    // No column of any row carries the description, body or chat source.
    let dump: Vec<String> = sqlx::query_scalar(
        "SELECT COALESCE(kind, '') || COALESCE(tenant_id, '') || COALESCE(actor_user_id, '')
            || COALESCE(subject, '') || COALESCE(client_ip, '') || COALESCE(detail, '')
         FROM security_events",
    )
    .fetch_all(store.pool())
    .await
    .unwrap();
    for row in dump {
        assert!(!row.contains("SECRET"), "{row}");
        assert!(!row.contains("老樣子"), "{row}");
    }
}

#[tokio::test]
async fn old_skill_proposal_events_still_read() {
    let (store, agent) = crate::test_util::agent("writer").await;
    let log = SecurityLog::new(&store);
    for kind in [
        SecurityEventKind::SkillProposalApproved,
        SecurityEventKind::SkillProposalRejected,
    ] {
        log.record_now(
            NewSecurityEvent::skill(kind, agent.slug().as_str(), "口語對照表")
                .tenant(agent.tenant_id())
                .actor("111")
                .ip(Some("203.0.113.9".parse().unwrap())),
        )
        .await;
    }
    let events = store
        .security_events()
        .list_for_tenant(agent.tenant_id(), 10)
        .await
        .unwrap();
    let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            SecurityEventKind::SkillProposalRejected,
            SecurityEventKind::SkillProposalApproved
        ]
    );
    for e in events {
        assert_eq!(e.subject.as_deref(), Some("口語對照表"));
        assert_eq!(e.detail.agent.as_deref(), Some("writer"));
        assert_eq!(e.detail.skill_via, None);
    }
}
