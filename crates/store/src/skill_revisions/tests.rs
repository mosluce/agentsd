use agents_core::TenantRole;
use chrono::TimeZone;

use super::*;
use crate::skills::{MAX_SKILLS_PER_AGENT, Skill, SkillError};
use crate::{AgentStore, Store};

fn t(min: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap() + chrono::Duration::minutes(min)
}

fn d(name: &str, body: &str) -> SkillDraft {
    SkillDraft::new(name, format!("when {name}"), body)
}

fn console(id: &str) -> SkillChangeActor {
    SkillChangeActor::console(id, Some(format!("name-{id}")), TenantRole::Owner)
}

fn chat(id: &str) -> SkillChangeActor {
    SkillChangeActor::chat(
        id,
        Some(format!("name-{id}")),
        TenantRole::Admin,
        SkillChatSource {
            channel_kind: "discord".into(),
            guild_id: Some("g".into()),
            channel_id: Some("c".into()),
            thread_id: Some("th".into()),
            run_id: "run".into(),
            source_excerpt: Some("remember this".into()),
        },
    )
}

async fn second_agent(store: &Store, agent: &AgentStore, slug: &str) -> AgentKey {
    store
        .tenant(agent.tenant_id())
        .create_agent(crate::test_util::definition(slug))
        .await
        .unwrap()
        .key
}

async fn create(ts: &TenantStore, k: AgentKey, draft: &SkillDraft, by: &SkillChangeActor) -> Skill {
    ts.create_skill(k, draft, by, t(0))
        .await
        .unwrap()
        .unwrap()
        .skill
}

#[test]
fn ids_and_codes_round_trip() {
    assert_eq!(
        " 42 ".parse::<SkillRevisionId>().unwrap(),
        SkillRevisionId(42)
    );
    assert_eq!(SkillRevisionId(7).to_string(), "7");
    assert!("x".parse::<SkillRevisionId>().is_err());
    for a in [
        SkillRevisionAction::Create,
        SkillRevisionAction::Update,
        SkillRevisionAction::Delete,
        SkillRevisionAction::Restore,
        SkillRevisionAction::Baseline,
    ] {
        assert_eq!(SkillRevisionAction::parse(a.as_str()), Some(a));
    }
    for v in [
        SkillChangeVia::Chat,
        SkillChangeVia::Console,
        SkillChangeVia::Migration,
    ] {
        assert_eq!(SkillChangeVia::parse(v.as_str()), Some(v));
    }
    assert_eq!(console("1").via(), SkillChangeVia::Console);
    assert_eq!(chat("1").via(), SkillChangeVia::Chat);
}

#[tokio::test]
async fn agent_wide_list_orders_filters_and_pages() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let b = second_agent(&store, &agent, "b").await;
    let one = create(&ts, k, &d("one", "1"), &console("111")).await;
    let two = create(&ts, k, &d("two", "2"), &chat("222")).await;
    ts.update_skill(k, one.id, &d("one", "1b"), &chat("222"), t(1))
        .await
        .unwrap()
        .unwrap();
    // A deleted skill's revisions stay in the list.
    ts.delete_skill(k, two.id, &console("111"), t(2))
        .await
        .unwrap()
        .unwrap();
    // Another agent's revisions never show up.
    create(&ts, b, &d("other", "x"), &console("111")).await;

    let all = ts
        .agent_skill_revisions(k, &SkillRevisionFilter::default())
        .await
        .unwrap();
    assert!(!all.has_more);
    let summary: Vec<_> = all
        .revisions
        .iter()
        .map(|r| (r.skill_name(), r.action))
        .collect();
    assert_eq!(
        summary,
        [
            ("two", SkillRevisionAction::Delete),
            ("one", SkillRevisionAction::Update),
            ("two", SkillRevisionAction::Create),
            ("one", SkillRevisionAction::Create),
        ]
    );

    let via_chat = ts
        .agent_skill_revisions(
            k,
            &SkillRevisionFilter {
                via: Some(SkillChangeVia::Chat),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(via_chat.revisions.len(), 2);
    assert!(
        via_chat
            .revisions
            .iter()
            .all(|r| r.via == SkillChangeVia::Chat)
    );

    let by_111 = ts
        .agent_skill_revisions(
            k,
            &SkillRevisionFilter {
                actor: Some("111".into()),
                via: Some(SkillChangeVia::Console),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let actions: Vec<_> = by_111.revisions.iter().map(|r| r.action).collect();
    assert_eq!(
        actions,
        [SkillRevisionAction::Delete, SkillRevisionAction::Create]
    );

    // Pages of 3: 3 + 1.
    let p1 = ts
        .agent_skill_revisions(
            k,
            &SkillRevisionFilter {
                limit: 3,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(p1.revisions.len(), 3);
    assert!(p1.has_more);
    let p2 = ts
        .agent_skill_revisions(
            k,
            &SkillRevisionFilter {
                limit: 3,
                offset: 3,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(p2.revisions.len(), 1);
    assert!(!p2.has_more);
    assert_eq!(p2.revisions[0].id, all.revisions[3].id);
    assert_eq!(
        SkillRevisionFilter::default().limit,
        SKILL_REVISIONS_PAGE_SIZE
    );

    // The actor filter's choices, most recent first, with names.
    let actors = ts.skill_revision_actors(k).await.unwrap();
    assert_eq!(
        actors,
        [
            SkillRevisionActor {
                id: "111".into(),
                name: Some("name-111".into())
            },
            SkillRevisionActor {
                id: "222".into(),
                name: Some("name-222".into())
            },
        ]
    );
}

#[tokio::test]
async fn lookups_are_scoped_to_tenant_and_agent() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let b = second_agent(&store, &agent, "b").await;
    let w = ts
        .create_skill(k, &d("s", "x"), &console("1"), t(0))
        .await
        .unwrap()
        .unwrap();
    let rev = w.revision.id;
    assert_eq!(ts.skill_revision(k, rev).await.unwrap(), Some(w.revision));
    assert_eq!(ts.skill_revision(b, rev).await.unwrap(), None);
    assert!(ts.skill_revisions(b, w.skill.id).await.unwrap().is_empty());
    assert!(
        ts.agent_skill_revisions(b, &SkillRevisionFilter::default())
            .await
            .unwrap()
            .revisions
            .is_empty()
    );

    let other = store.operator().create_tenant("o", "x").await.unwrap();
    let ots = store.tenant(other.id);
    assert_eq!(ots.skill_revision(k, rev).await.unwrap(), None);
    assert!(ots.skill_revisions(k, w.skill.id).await.unwrap().is_empty());
    assert!(
        ots.agent_skill_revisions(k, &SkillRevisionFilter::default())
            .await
            .unwrap()
            .revisions
            .is_empty()
    );
    assert!(ots.skill_revision_actors(k).await.unwrap().is_empty());
    assert_eq!(ots.skill_id_in_history(k, "s").await.unwrap(), None);
    // Restoring another agent's or tenant's revision is "not found".
    assert_eq!(
        ts.restore_skill(b, rev, &console("1"), t(1)).await.unwrap(),
        Err(SkillError::RevisionNotFound)
    );
    assert_eq!(
        ots.restore_skill(k, rev, &console("1"), t(1))
            .await
            .unwrap(),
        Err(SkillError::RevisionNotFound)
    );
}

#[tokio::test]
async fn skill_id_in_history_finds_current_and_deleted_skills() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let live = create(&ts, k, &d("Live", "x"), &console("1")).await;
    let gone = create(&ts, k, &d("出貨審核流程", "x"), &console("1")).await;
    ts.delete_skill(k, gone.id, &console("1"), t(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ts.skill_id_in_history(k, " live ").await.unwrap(),
        Some(live.id)
    );
    assert_eq!(
        ts.skill_id_in_history(k, "出貨審核流程").await.unwrap(),
        Some(gone.id)
    );
    assert_eq!(ts.skill_id_in_history(k, "never").await.unwrap(), None);
    // A current skill wins over a deleted one with the same name.
    let again = create(&ts, k, &d("出貨審核流程", "y"), &console("1")).await;
    assert_eq!(
        ts.skill_id_in_history(k, "出貨審核流程").await.unwrap(),
        Some(again.id)
    );
}

/// "復原到上一版": restoring an existing skill replaces its content and adds
/// a restore revision; the restored-over change stays in the history.
#[tokio::test]
async fn restore_to_previous_version() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let c = ts
        .create_skill(k, &d("口語對照表", "good"), &console("owner"), t(0))
        .await
        .unwrap()
        .unwrap();
    let bad = ts
        .update_skill(
            k,
            c.skill.id,
            &d("口語對照表", "broken"),
            &chat("admin"),
            t(1),
        )
        .await
        .unwrap()
        .unwrap();
    let r = ts
        .restore_skill(k, c.revision.id, &console("owner"), t(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.skill.id, c.skill.id);
    assert_eq!(r.skill.body, "good");
    assert_eq!(r.skill.updated_by, "owner");
    assert_eq!(r.skill.created_at, t(0));
    assert_eq!(r.revision.action, SkillRevisionAction::Restore);
    assert_eq!(r.revision.restored_from, Some(c.revision.id));
    assert_eq!(r.revision.before.as_ref().unwrap().body, "broken");
    assert_eq!(r.revision.after.as_ref().unwrap().body, "good");
    assert_eq!(
        ts.skill(k, c.skill.id).await.unwrap(),
        Some(r.skill.clone())
    );
    let ids: Vec<_> = ts
        .skill_revisions(k, c.skill.id)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ids, [r.revision.id, bad.revision.id, c.revision.id]);
    // Restoring a restore revision works too.
    ts.restore_skill(k, bad.revision.id, &console("owner"), t(3))
        .await
        .unwrap()
        .unwrap();
    let again = ts
        .restore_skill(k, r.revision.id, &console("owner"), t(4))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.skill.body, "good");
}

/// "還原已刪除的技能": the skill comes back under its original id and its
/// history continues.
#[tokio::test]
async fn restore_a_deleted_skill() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let c = ts
        .create_skill(k, &d("出貨審核流程", "step 1"), &console("o"), t(0))
        .await
        .unwrap()
        .unwrap();
    let del = ts
        .delete_skill(k, c.skill.id, &console("o"), t(1))
        .await
        .unwrap()
        .unwrap();
    // A delete revision has nothing to restore.
    assert_eq!(
        ts.restore_skill(k, del.revision.id, &console("o"), t(2))
            .await
            .unwrap(),
        Err(SkillError::RestoreOfDelete)
    );
    let r = ts
        .restore_skill(k, c.revision.id, &chat("admin"), t(3))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.skill.id, c.skill.id);
    assert_eq!(r.skill.created_at, t(3));
    assert_eq!(r.revision.before, None);
    assert_eq!(r.revision.via, SkillChangeVia::Chat);
    assert_eq!(
        ts.skill_by_name(k, "出貨審核流程").await.unwrap(),
        Some(r.skill.clone())
    );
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
            SkillRevisionAction::Restore,
            SkillRevisionAction::Delete,
            SkillRevisionAction::Create
        ]
    );
}

/// "名稱衝突": restoring onto a name another skill has now fails and
/// changes neither skill.
#[tokio::test]
async fn restore_refuses_a_name_conflict() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    // Deleted skill, then another skill with the same name (other case).
    let c = ts
        .create_skill(k, &d("出貨審核流程 A", "old"), &console("o"), t(0))
        .await
        .unwrap()
        .unwrap();
    ts.delete_skill(k, c.skill.id, &console("o"), t(1))
        .await
        .unwrap()
        .unwrap();
    let taken = create(&ts, k, &d("出貨審核流程 a", "new"), &console("o")).await;
    assert_eq!(
        ts.restore_skill(k, c.revision.id, &console("o"), t(2))
            .await
            .unwrap(),
        Err(SkillError::DuplicateName)
    );
    // Existing skill whose old name is now another skill's.
    let x = ts
        .create_skill(k, &d("X", "x"), &console("o"), t(3))
        .await
        .unwrap()
        .unwrap();
    ts.update_skill(k, x.skill.id, &d("Y", "y"), &console("o"), t(4))
        .await
        .unwrap()
        .unwrap();
    let new_x = create(&ts, k, &d("x", "other"), &console("o")).await;
    assert_eq!(
        ts.restore_skill(k, x.revision.id, &console("o"), t(5))
            .await
            .unwrap(),
        Err(SkillError::DuplicateName)
    );
    assert_eq!(ts.skill(k, taken.id).await.unwrap(), Some(taken));
    assert_eq!(ts.skill(k, new_x.id).await.unwrap(), Some(new_x));
    assert_eq!(ts.skill(k, c.skill.id).await.unwrap(), None);
    assert_eq!(ts.skill(k, x.skill.id).await.unwrap().unwrap().name, "Y");
    // Nothing was recorded for the refused restores.
    assert_eq!(ts.skill_revisions(k, c.skill.id).await.unwrap().len(), 2);
    assert_eq!(ts.skill_revisions(k, x.skill.id).await.unwrap().len(), 2);
}

#[tokio::test]
async fn restore_of_a_deleted_skill_respects_the_skill_limit() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let k = agent.key();
    let c = ts
        .create_skill(k, &d("gone", "x"), &console("o"), t(0))
        .await
        .unwrap()
        .unwrap();
    ts.delete_skill(k, c.skill.id, &console("o"), t(1))
        .await
        .unwrap()
        .unwrap();
    for i in 0..MAX_SKILLS_PER_AGENT {
        create(&ts, k, &d(&format!("s{i}"), "x"), &console("o")).await;
    }
    assert_eq!(
        ts.restore_skill(k, c.revision.id, &console("o"), t(2))
            .await
            .unwrap(),
        Err(SkillError::TooManySkills)
    );
    assert_eq!(ts.skill(k, c.skill.id).await.unwrap(), None);
    assert_eq!(
        ts.restore_skill(k, SkillRevisionId(999_999), &console("o"), t(2))
            .await
            .unwrap(),
        Err(SkillError::RevisionNotFound)
    );
}
