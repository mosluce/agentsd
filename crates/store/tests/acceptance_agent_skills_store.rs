//! Blind acceptance tests (agent-skills, storage layer), written from the
//! spec only: skills belong to one agent, limits and the audit log.
//! Adapted for skill-direct-apply: the proposal scenarios were removed with
//! the proposal flow, and every write carries a `SkillChangeActor`.

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, TenantRole};
use agents_store::{
    AgentDefinition, MAX_SKILL_BODY_CHARS, MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_NAME_CHARS,
    MAX_SKILLS_PER_AGENT, NewSecurityEvent, SecurityEventKind, SkillChangeActor, SkillDraft,
    SkillError, Store, TenantStore,
};
use chrono::{DateTime, TimeZone, Utc};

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

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap()
}

fn owner() -> SkillChangeActor {
    SkillChangeActor::console("owner", None, TenantRole::Owner)
}

struct World {
    store: Store,
    a: TenantStore,
    b: TenantStore,
    a1: AgentKey,
    a2: AgentKey,
    b1: AgentKey,
}

async fn world() -> World {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let ta = op.create_tenant("A", "owner-a").await.unwrap();
    let tb = op.create_tenant("B", "owner-b").await.unwrap();
    let a = store.tenant(ta.id);
    let b = store.tenant(tb.id);
    let a1 = a.create_agent(def("one")).await.unwrap().key;
    let a2 = a.create_agent(def("two")).await.unwrap().key;
    let b1 = b.create_agent(def("one")).await.unwrap().key;
    World {
        store,
        a,
        b,
        a1,
        a2,
        b1,
    }
}

fn d(name: &str, desc: &str, body: &str) -> SkillDraft {
    SkillDraft::new(name, desc, body)
}

async fn add(ts: &TenantStore, agent: AgentKey, name: &str) -> agents_store::Skill {
    ts.create_skill(agent, &d(name, "desc", "body"), &owner(), t0())
        .await
        .unwrap()
        .unwrap()
        .skill
}

#[tokio::test]
async fn skill_visible_only_to_its_agent() {
    let w = world().await;
    let s = add(&w.a, w.a1, "口語對照表").await;
    assert_eq!(w.a.skill_index(w.a1).await.unwrap().len(), 1);
    assert!(
        w.a.skill_by_name(w.a1, "口語對照表")
            .await
            .unwrap()
            .is_some()
    );
    // another agent, same tenant
    assert!(w.a.skill_index(w.a2).await.unwrap().is_empty());
    assert!(w.a.skills(w.a2).await.unwrap().is_empty());
    assert!(
        w.a.skill_by_name(w.a2, "口語對照表")
            .await
            .unwrap()
            .is_none()
    );
    assert!(w.a.skill(w.a2, s.id).await.unwrap().is_none());
    // another tenant, even given agent key and id
    assert!(w.b.skills(w.a1).await.unwrap().is_empty());
    assert!(w.b.skill_index(w.a1).await.unwrap().is_empty());
    assert!(
        w.b.skill_by_name(w.a1, "口語對照表")
            .await
            .unwrap()
            .is_none()
    );
    assert!(w.b.skill(w.a1, s.id).await.unwrap().is_none());
    assert!(w.b.skill(w.b1, s.id).await.unwrap().is_none());
    // other tenant cannot delete it
    assert_eq!(
        w.b.delete_skill(w.a1, s.id, &owner(), t0())
            .await
            .unwrap()
            .unwrap_err(),
        SkillError::NotFound
    );
    assert!(w.a.skill(w.a1, s.id).await.unwrap().is_some());
}

#[tokio::test]
async fn same_name_allowed_on_different_agents() {
    let w = world().await;
    add(&w.a, w.a1, "x").await;
    add(&w.a, w.a2, "x").await;
    add(&w.b, w.b1, "x").await;
}

#[tokio::test]
async fn deleting_agent_removes_skills_and_revisions() {
    let w = world().await;
    let s = add(&w.a, w.a1, "s").await;
    let keep = add(&w.a, w.a2, "keep").await;
    assert!(w.a.delete_agent(w.a1).await.unwrap());
    assert!(w.a.skills(w.a1).await.unwrap().is_empty());
    assert!(w.a.skill_revisions(w.a1, s.id).await.unwrap().is_empty());
    assert!(w.a.skill(w.a2, keep.id).await.unwrap().is_some());
    assert_eq!(w.a.skill_revisions(w.a2, keep.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn length_limits() {
    let w = world().await;
    let name_ok = "n".repeat(MAX_SKILL_NAME_CHARS);
    let desc_ok = "d".repeat(MAX_SKILL_DESCRIPTION_CHARS);
    let body_ok = "b".repeat(MAX_SKILL_BODY_CHARS);
    assert_eq!(MAX_SKILL_NAME_CHARS, 40);
    assert_eq!(MAX_SKILL_DESCRIPTION_CHARS, 200);
    assert_eq!(MAX_SKILL_BODY_CHARS, 8000);
    w.a.create_skill(w.a1, &d(&name_ok, &desc_ok, &body_ok), &owner(), t0())
        .await
        .unwrap()
        .unwrap();
    let cases = [
        (d(&"n".repeat(41), "d", "b"), SkillError::NameTooLong),
        (
            d("n", &"d".repeat(201), "b"),
            SkillError::DescriptionTooLong,
        ),
        (d("n", "d", &"b".repeat(8001)), SkillError::BodyTooLong),
        (d("a\nb", "d", "b"), SkillError::NameHasNewline),
        (d("n", "a\nb", "b"), SkillError::DescriptionHasNewline),
    ];
    for (draft, err) in cases {
        assert_eq!(
            w.a.create_skill(w.a2, &draft, &owner(), t0())
                .await
                .unwrap()
                .unwrap_err(),
            err
        );
    }
    assert!(w.a.skills(w.a2).await.unwrap().is_empty());
    let s = add(&w.a, w.a2, "ok").await;
    assert_eq!(
        w.a.update_skill(w.a2, s.id, &d("ok", "d", &"b".repeat(8001)), &owner(), t0())
            .await
            .unwrap()
            .unwrap_err(),
        SkillError::BodyTooLong
    );
    // Refused writes leave no revision behind.
    assert_eq!(w.a.skill_revisions(w.a2, s.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn max_20_skills() {
    let w = world().await;
    assert_eq!(MAX_SKILLS_PER_AGENT, 20);
    for i in 0..20 {
        add(&w.a, w.a1, &format!("s{i}")).await;
    }
    assert_eq!(
        w.a.create_skill(w.a1, &d("extra", "d", "b"), &owner(), t0())
            .await
            .unwrap()
            .unwrap_err(),
        SkillError::TooManySkills
    );
    add(&w.a, w.a2, "fine").await;
}

#[tokio::test]
async fn name_unique_case_insensitive() {
    let w = world().await;
    add(&w.a, w.a1, "Usual Order").await;
    for name in ["usual order", "USUAL ORDER"] {
        assert_eq!(
            w.a.create_skill(w.a1, &d(name, "d", "b"), &owner(), t0())
                .await
                .unwrap()
                .unwrap_err(),
            SkillError::DuplicateName
        );
    }
    assert!(
        w.a.skill_by_name(w.a1, "USUAL order")
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn deleted_skill_is_gone_from_index_and_read() {
    let w = world().await;
    let s = add(&w.a, w.a1, "出貨審核流程").await;
    w.a.delete_skill(w.a1, s.id, &owner(), t0())
        .await
        .unwrap()
        .unwrap();
    assert!(w.a.skill(w.a1, s.id).await.unwrap().is_none());
    assert!(
        w.a.skill_by_name(w.a1, "出貨審核流程")
            .await
            .unwrap()
            .is_none()
    );
    assert!(w.a.skill_index(w.a1).await.unwrap().is_empty());
}

#[tokio::test]
async fn update_or_delete_missing_skill_fails() {
    let w = world().await;
    let s = add(&w.a, w.a1, "real").await;
    let ghost = agents_store::SkillId(uuid_like());
    assert_eq!(
        w.a.update_skill(w.a1, ghost, &d("ghost", "d", "b"), &owner(), t0())
            .await
            .unwrap()
            .unwrap_err(),
        SkillError::NotFound
    );
    assert_eq!(
        w.a.delete_skill(w.a1, ghost, &owner(), t0())
            .await
            .unwrap()
            .unwrap_err(),
        SkillError::NotFound
    );
    assert_eq!(w.a.skill_revisions(w.a1, s.id).await.unwrap().len(), 1);
    assert!(w.a.skill_revisions(w.a1, ghost).await.unwrap().is_empty());
}

fn uuid_like() -> uuid::Uuid {
    uuid::Uuid::from_u128(0x1234_5678_9abc_4def_8123_4567_89ab_cdef)
}

#[tokio::test]
async fn old_skill_proposal_events_still_read_without_content() {
    let w = world().await;
    let desc = "SECRET-DESCRIPTION-TEXT";
    let body = "SECRET-BODY-TEXT";
    w.a.create_skill(w.a1, &d("name1", desc, body), &owner(), t0())
        .await
        .unwrap()
        .unwrap();
    let tenant = w.a.tenant_id();
    let log = w.store.security_events();
    log.record(
        &NewSecurityEvent::skill(SecurityEventKind::SkillProposalApproved, "one", "name1")
            .tenant(tenant)
            .actor("owner-a")
            .ip(Some("203.0.113.9".parse().unwrap())),
        t0(),
    )
    .await
    .unwrap();
    let evs = log.list_for_tenant(tenant, 10).await.unwrap();
    assert_eq!(evs.len(), 1);
    let e = &evs[0];
    assert_eq!(e.kind, SecurityEventKind::SkillProposalApproved);
    assert_eq!(e.actor_user_id.as_deref(), Some("owner-a"));
    assert_eq!(e.tenant, Some(tenant));
    assert_eq!(e.detail.agent.as_deref(), Some("one"));
    assert_eq!(e.subject.as_deref(), Some("name1"));
    assert!(e.client_ip.is_some());
    let dump = format!("{e:?}");
    assert!(!dump.contains(desc) && !dump.contains(body));
    assert!(
        log.list_for_tenant(w.b.tenant_id(), 10)
            .await
            .unwrap()
            .is_empty()
    );
}
