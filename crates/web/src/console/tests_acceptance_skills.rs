//! Acceptance tests for the skills console, from the specs (agent-skills,
//! web-console, security-audit-log); updated for skill-direct-apply: members
//! change skills directly, every change has a revision, and there are no
//! skill proposals any more.

use agents_core::{AgentKey, TenantId};
use agents_store::{
    SecurityEvent, SecurityEventFilter, SecurityEventKind, SkillChangeActor, SkillChangeVia,
    SkillDraft, SkillId, SkillRevision, SkillRevisionAction,
};

use super::*;

async fn harness() -> Harness {
    Harness::build_with(
        None,
        true,
        false,
        agents_core::config::RateLimitsConfig::default(),
        true,
    )
    .await
}

async fn setup_with(h: Harness) -> (Harness, Browser, TenantId, AgentKey) {
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let mut b = h.signed_in(OWNER, "Mei").await;
    let resp = create_agent(&mut b, ws, "Writer", "writer").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let key = h.agent(ws, "writer").unwrap().key;
    (h, b, ws, key)
}

async fn setup() -> (Harness, Browser, TenantId, AgentKey) {
    setup_with(harness().await).await
}

fn tab(ws: TenantId) -> String {
    format!("/console/w/{ws}/agents/writer/skills")
}

fn draft() -> SkillDraft {
    SkillDraft::new(
        "Weekly report",
        "When writing the weekly report",
        "Use bullet points.\nKeep it short.\nEnd with next steps.",
    )
}

async fn add_skill(h: &Harness, ws: TenantId, key: AgentKey, d: &SkillDraft) -> SkillId {
    h.store
        .tenant(ws)
        .create_skill(
            key,
            d,
            &SkillChangeActor::console(OWNER, None, TenantRole::Owner),
            h.clock.now(),
        )
        .await
        .unwrap()
        .unwrap()
        .skill
        .id
}

async fn skills_of(h: &Harness, ws: TenantId, key: AgentKey) -> Vec<agents_store::Skill> {
    h.store.tenant(ws).skills(key).await.unwrap()
}

async fn revisions(h: &Harness, ws: TenantId, key: AgentKey, id: SkillId) -> Vec<SkillRevision> {
    h.store.tenant(ws).skill_revisions(key, id).await.unwrap()
}

async fn skill_events(h: &Harness) -> Vec<SecurityEvent> {
    // Audit writes are asynchronous; give them a moment.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    h.store
        .security_events()
        .query(&SecurityEventFilter {
            limit: Some(1_000),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap()
        .into_iter()
        .filter(|e| {
            matches!(
                e.kind,
                SecurityEventKind::SkillCreated
                    | SecurityEventKind::SkillUpdated
                    | SecurityEventKind::SkillDeleted
                    | SecurityEventKind::SkillRestored
            )
        })
        .collect()
}

fn tab_count(body: &str) -> usize {
    let start = body.find("class=\"tabs\"").expect("tab bar");
    let end = start + body[start..].find("</nav>").unwrap();
    body[start..end].matches("<a ").count()
}

#[tokio::test]
async fn admin_creates_updates_and_deletes_with_console_revisions() {
    let (h, _b, ws, key) = setup().await;
    let mut a = h.signed_in(ADMIN, "Ken").await;
    let page = a.get(&tab(ws)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("<textarea"));
    let csrf = page.csrf();
    let resp = a
        .post(
            &tab(ws),
            &csrf,
            &[
                ("name", "Weekly report"),
                ("description", "When writing the weekly report"),
                ("body", "Use bullet points."),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let skill = skills_of(&h, ws, key).await.remove(0);
    let resp = a
        .post(
            &format!("{}/{}", tab(ws), skill.id),
            &csrf,
            &[
                ("name", "Weekly report"),
                ("description", "When writing the weekly report"),
                ("body", "Use numbered lists."),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(skills_of(&h, ws, key).await[0].body, "Use numbered lists.");
    let resp = a
        .post(&format!("{}/{}/delete", tab(ws), skill.id), &csrf, &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert!(skills_of(&h, ws, key).await.is_empty());
    let revs = revisions(&h, ws, key, skill.id).await;
    assert_eq!(revs.len(), 3);
    for r in &revs {
        assert_eq!(r.via, SkillChangeVia::Console);
        assert_eq!(r.actor_id, ADMIN);
        assert_eq!(r.actor_role, Some(TenantRole::Admin));
    }
    assert_eq!(revs[1].before.as_ref().unwrap().body, "Use bullet points.");
    assert_eq!(revs[1].after.as_ref().unwrap().body, "Use numbered lists.");
    assert!(revs[0].after.is_none());
}

#[tokio::test]
async fn too_long_body_is_422_and_changes_nothing() {
    let (h, mut b, ws, key) = setup().await;
    add_skill(&h, ws, key, &draft()).await;
    let skill = skills_of(&h, ws, key).await.remove(0);
    let csrf = b.get(&tab(ws)).await.csrf();
    let long = "x".repeat(8001);
    let resp = b
        .post(
            &tab(ws),
            &csrf,
            &[("name", "Big"), ("description", "d"), ("body", &long)],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    let resp = b
        .post(
            &format!("{}/{}", tab(ws), skill.id),
            &csrf,
            &[
                ("name", "Weekly report"),
                ("description", "d"),
                ("body", &long),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(skills_of(&h, ws, key).await, vec![skill.clone()]);
    assert_eq!(revisions(&h, ws, key, skill.id).await.len(), 1);
}

#[tokio::test]
async fn history_and_restore_round_trip() {
    let (h, mut b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &draft()).await;
    let csrf = b.get(&tab(ws)).await.csrf();
    b.post(
        &format!("{}/{id}", tab(ws)),
        &csrf,
        &[
            ("name", "Weekly report"),
            ("description", "When writing the weekly report"),
            ("body", "Use bullet points.\nAdd a summary."),
        ],
    )
    .await;
    let page = b.get(&format!("{}/{id}/history", tab(ws))).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("<del"), "removed line marked");
    assert!(page.body.contains("<ins"), "added line marked");
    assert!(page.body.contains("Keep it short."));
    assert!(page.body.contains("Add a summary."));
    let first = revisions(&h, ws, key, id).await.remove(1);
    let resp = b
        .post(
            &format!("{}/{id}/revisions/{}/restore", tab(ws), first.id),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), tab(ws));
    assert_eq!(skills_of(&h, ws, key).await[0].body, draft().body);
    let revs = revisions(&h, ws, key, id).await;
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].action, SkillRevisionAction::Restore);
    assert_eq!(revs[0].restored_from, Some(first.id));
}

#[tokio::test]
async fn other_tenant_ids_are_404_and_unchanged() {
    let (h, _b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &draft()).await;
    let rev = revisions(&h, ws, key, id).await.remove(0);
    let theirs = h.workspace("Other", OTHER).await;
    let mut o = h.signed_in(OTHER, "Ola").await;
    create_agent(&mut o, theirs, "Writer", "writer").await;
    let csrf = o.get(&tab(theirs)).await.csrf();
    assert_eq!(o.get(&tab(ws)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        o.get(&format!("{}/{id}/history", tab(theirs))).await.status,
        StatusCode::NOT_FOUND
    );
    for path in [
        format!("{}/{id}/delete", tab(theirs)),
        format!("{}/{id}/revisions/{}/restore", tab(theirs), rev.id),
        format!("{}/{id}/revisions/{}/restore", tab(ws), rev.id),
    ] {
        assert_eq!(
            o.post(&path, &csrf, &[]).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert_eq!(skills_of(&h, ws, key).await.len(), 1);
    assert_eq!(revisions(&h, ws, key, id).await.len(), 1);
}

#[tokio::test]
async fn tab_count_with_and_without_google() {
    let (_h, mut b, ws, _) = setup().await;
    let page = b.get(&tab(ws)).await;
    assert_eq!(tab_count(&page.body), 6);
    let (_h, mut b, ws, _) = setup_with(Harness::with_google(false, false).await).await;
    let page = b.get(&tab(ws)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(tab_count(&page.body), 5);
    let page = b
        .get(&format!("/console/w/{ws}/agents/writer/google"))
        .await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn skill_proposal_urls_and_overview_items_are_gone() {
    let (h, mut b, ws, key) = setup().await;
    add_skill(&h, ws, key, &draft()).await;
    let ov = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(ov.status, StatusCode::OK);
    assert!(!ov.body.contains("skill-proposals"));
    assert!(!ov.body.contains("id=\"pending-proposals\""));
    for action in ["approve", "reject"] {
        let url = format!("/console/w/{ws}/agents/writer/skill-proposals/7/{action}");
        assert_eq!(
            b.post(&url, &ov.csrf(), &[("return", "overview")])
                .await
                .status,
            StatusCode::NOT_FOUND,
            "{url}"
        );
    }
    assert_eq!(skills_of(&h, ws, key).await.len(), 1);
}

#[tokio::test]
async fn switch_changes_only_itself() {
    let (h, mut b, ws, key) = setup().await;
    let ts = h.store.tenant(ws);
    assert_eq!(ts.chat_skill_edits_enabled(key).await.unwrap(), Some(true));
    let before = ts.agent_record(key).await.unwrap().unwrap();
    let page = b.get(&format!("/console/w/{ws}/agents/writer/tools")).await;
    assert_eq!(page.status, StatusCode::OK);
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents/writer"),
            &page.csrf(),
            &[
                ("section", "tools"),
                ("network", "none"),
                ("schedule_tools", "0"),
                ("schedule_tools", "1"),
                ("chat_skill_edits", "0"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(ts.chat_skill_edits_enabled(key).await.unwrap(), Some(false));
    let after = ts.agent_record(key).await.unwrap().unwrap();
    assert_eq!(after.definition.name, before.definition.name);
    assert_eq!(after.definition.model, before.definition.model);
    assert_eq!(
        after.definition.instructions,
        before.definition.instructions
    );
}

#[tokio::test]
async fn search_finds_skills_tab() {
    let (_h, mut b, ws, _) = setup().await;
    let want = format!("href=\"/console/w/{ws}/agents/writer/skills\"");
    for q in ["Writer+Skills", "Skills"] {
        let page = b.get(&format!("/console/w/{ws}/search?q={q}")).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains(&want), "q={q}");
    }
    b.accept_language = Some("zh-TW".into());
    let q: String = url::form_urlencoded::byte_serialize("Writer 技能".as_bytes()).collect();
    let page = b.get(&format!("/console/w/{ws}/search?q={q}")).await;
    assert!(page.body.contains(&want));
}

#[tokio::test]
async fn console_change_security_event_has_no_description_or_body() {
    let (h, mut b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &draft()).await;
    let csrf = b.get(&tab(ws)).await.csrf();
    b.post(
        &format!("{}/{id}", tab(ws)),
        &csrf,
        &[
            ("name", "Weekly report"),
            ("description", "When writing the weekly report"),
            ("body", "Use bullet points."),
        ],
    )
    .await;
    let evs = skill_events(&h).await;
    let e = evs
        .iter()
        .find(|e| e.kind == SecurityEventKind::SkillUpdated)
        .expect("update event recorded");
    assert_eq!(e.tenant, Some(ws));
    assert_eq!(e.actor_user_id.as_deref(), Some(OWNER));
    assert_eq!(e.detail.skill_via, Some(SkillChangeVia::Console));
    let dump = format!("{e:?}");
    assert!(dump.contains("Weekly report"));
    assert!(dump.contains("writer"));
    assert!(!dump.contains("When writing"), "{dump}");
    assert!(!dump.contains("bullet"), "{dump}");
}
