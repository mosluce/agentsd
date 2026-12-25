//! skill-direct-apply tasks 3.1–3.6: the agent page's skills tab (member
//! actions with console revisions), a skill's timeline and comparison,
//! restores, the agent's change feed, the removed proposal pages, the
//! "allow skill changes in chat" switch and the skills entry in search.

use std::time::Duration as StdDuration;

use agents_core::{AgentKey, TenantId};
use agents_store::{
    SecurityEvent, SecurityEventFilter, SecurityEventKind, SkillChangeActor, SkillChangeVia,
    SkillChatSource, SkillDraft, SkillId, SkillRevision, SkillRevisionAction,
};

use super::*;

const GROUP: &str = "C0123456789abcdef";
const EXCERPT: &str = "Remember: weekly reports use bullet points";

/// Drive on (six tabs) and a security log.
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

/// "Acme" owned by Mei (OWNER) with Ken (ADMIN) as admin and the agent
/// `writer`; Mei's browser.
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

/// `setup` plus a claimed LINE group "Sales team" (GROUP).
async fn setup_with_group() -> (Harness, Browser, TenantId, AgentKey) {
    let (h, b, ws, key) = setup().await;
    let code = h
        .store
        .tenant(ws)
        .create_line_code(agents_store::LineCodeKind::Group, OWNER, h.clock.now())
        .await
        .unwrap();
    h.store
        .operator()
        .redeem_group_code(&code.code, GROUP, "Sales team", 100, 10, h.clock.now())
        .await
        .unwrap();
    (h, b, ws, key)
}

fn tab(ws: TenantId) -> String {
    format!("/console/w/{ws}/agents/writer/skills")
}

fn history(ws: TenantId, id: SkillId) -> String {
    format!("/console/w/{ws}/agents/writer/skills/{id}/history")
}

fn restore_url(ws: TenantId, r: &SkillRevision) -> String {
    format!(
        "/console/w/{ws}/agents/writer/skills/{}/revisions/{}/restore",
        r.skill_id, r.id
    )
}

fn owner_console() -> SkillChangeActor {
    SkillChangeActor::console(OWNER, Some("Mei".into()), TenantRole::Owner)
}

/// Ken (admin) in the LINE group, as the daemon would record him.
fn admin_in_group() -> SkillChangeActor {
    SkillChangeActor::chat(
        ADMIN,
        Some("Ken".into()),
        TenantRole::Admin,
        SkillChatSource {
            channel_kind: "line".into(),
            channel_id: Some(GROUP.into()),
            run_id: "run-1".into(),
            source_excerpt: Some(EXCERPT.into()),
            ..SkillChatSource::default()
        },
    )
}

fn report_draft() -> SkillDraft {
    SkillDraft::new(
        "Weekly report",
        "When writing the weekly report",
        "Use bullet points.\nKeep it short.\nEnd with next steps.",
    )
}

async fn add_skill(h: &Harness, ws: TenantId, key: AgentKey, d: &SkillDraft) -> SkillId {
    h.store
        .tenant(ws)
        .create_skill(key, d, &owner_console(), h.clock.now())
        .await
        .unwrap()
        .unwrap()
        .skill
        .id
}

async fn change(
    h: &Harness,
    ws: TenantId,
    key: AgentKey,
    id: SkillId,
    d: &SkillDraft,
    actor: &SkillChangeActor,
) -> SkillRevision {
    h.store
        .tenant(ws)
        .update_skill(key, id, d, actor, h.clock.now())
        .await
        .unwrap()
        .unwrap()
        .revision
}

async fn remove(h: &Harness, ws: TenantId, key: AgentKey, id: SkillId, actor: &SkillChangeActor) {
    h.store
        .tenant(ws)
        .delete_skill(key, id, actor, h.clock.now())
        .await
        .unwrap()
        .unwrap();
}

async fn skills_of(h: &Harness, ws: TenantId, key: AgentKey) -> Vec<agents_store::Skill> {
    h.store.tenant(ws).skills(key).await.unwrap()
}

/// The skill's revisions, newest first.
async fn revisions(h: &Harness, ws: TenantId, key: AgentKey, id: SkillId) -> Vec<SkillRevision> {
    h.store.tenant(ws).skill_revisions(key, id).await.unwrap()
}

async fn events(h: &Harness, n: usize) -> Vec<SecurityEvent> {
    let query = || async {
        h.store
            .security_events()
            .query(&SecurityEventFilter {
                limit: Some(1_000),
                ..SecurityEventFilter::default()
            })
            .await
            .unwrap()
    };
    for _ in 0..200 {
        if query().await.iter().filter(|e| is_skill(e.kind)).count() >= n {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    tokio::time::sleep(StdDuration::from_millis(50)).await;
    query()
        .await
        .into_iter()
        .filter(|e| is_skill(e.kind))
        .collect()
}

fn is_skill(k: SecurityEventKind) -> bool {
    matches!(
        k,
        SecurityEventKind::SkillProposalApproved
            | SecurityEventKind::SkillProposalRejected
            | SecurityEventKind::SkillCreated
            | SecurityEventKind::SkillUpdated
            | SecurityEventKind::SkillDeleted
            | SecurityEventKind::SkillRestored
    )
}

fn tab_count(body: &str) -> usize {
    let start = body.find("class=\"tabs\"").expect("tab bar");
    let end = start + body[start..].find("</nav>").unwrap();
    body[start..end].matches("<a ").count()
}

/// The change feed's table on the skills tab.
fn feed(body: &str) -> &str {
    let start = body.find("id=\"skill-changes\"").expect("change feed");
    &body[start..]
}

/// Rows of the change feed.
fn feed_rows(body: &str) -> usize {
    feed(body).matches("<tr id=\"revision-").count()
}

async fn admin(h: &Harness) -> Browser {
    h.signed_in(ADMIN, "Ken").await
}

// ----- 3.1 members change skills directly ----------------------------------------

#[tokio::test]
async fn skills_tab_lists_skills_history_links_and_the_change_feed() {
    let (h, mut b, ws, key) = setup_with_group().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    let mut d = report_draft();
    d.body = "Use bullet points.\nEnd with next steps.".into();
    change(&h, ws, key, id, &d, &admin_in_group()).await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&tab(ws)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = &page.body;
    assert!(body.contains("Weekly report"));
    assert!(body.contains("When writing the weekly report"));
    assert!(body.contains(&format!("href=\"{}\"", history(ws, id))));
    // No proposal section any more.
    assert!(!body.contains("id=\"proposals\""));
    assert!(!body.contains("/skill-proposals/"));
    // The feed: the chat change (newest) and the console creation.
    assert_eq!(feed_rows(body), 2);
    let f = feed(body);
    assert!(has(f, &tr.t("skills-via-chat")));
    assert!(has(f, &tr.t("skills-via-console")));
    assert!(has(
        f,
        &tr.t2(
            "skills-actor",
            "name",
            "Ken",
            "role",
            tr.t("members-role-admin")
        )
    ));
    assert!(has(
        f,
        &tr.t1("skills-origin-line-group", "name", "Sales team")
    ));
    assert!(has(f, EXCERPT));
    assert!(
        f.find(&tr.t("skills-action-update")).unwrap()
            < f.find(&tr.t("skills-action-create")).unwrap()
    );
    // The tab is current, with no pending count.
    assert!(body.contains(&format!(
        "href=\"/console/w/{ws}/agents/writer/skills\" aria-current=\"page\">{}</a>",
        tr.t("agents-tab-skills")
    )));
}

#[tokio::test]
async fn six_tabs_with_google_and_five_without() {
    let (_h, mut b, ws, _) = setup().await;
    let page = b.get(&tab(ws)).await;
    assert_eq!(tab_count(&page.body), 6);
    let page = b.get(&format!("/console/w/{ws}/agents/writer")).await;
    assert_eq!(tab_count(&page.body), 6);

    let (_h, mut b, ws, _) = setup_with(Harness::with_google(false, false).await).await;
    let page = b.get(&tab(ws)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(tab_count(&page.body), 5);
    assert!(page.body.contains("/agents/writer/skills\""));
}

/// agent-skills「admin 直接新增」: an admin adds a skill; it is in effect
/// and has a console `create` revision by the admin.
#[tokio::test]
async fn admin_adds_a_skill_directly_with_a_console_revision() {
    let (h, _b, ws, key) = setup().await;
    let mut a = admin(&h).await;
    let page = a.get(&tab(ws)).await;
    assert_eq!(page.status, StatusCode::OK);
    // Admins get the forms.
    assert!(page.body.contains("id=\"skill-new\""));
    let resp = a
        .post(
            &tab(ws),
            &page.csrf(),
            &[
                ("name", "Weekly report"),
                ("description", "When writing the weekly report"),
                ("body", "Use bullet points."),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), tab(ws));
    let skills = skills_of(&h, ws, key).await;
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].updated_by, ADMIN);
    let revs = revisions(&h, ws, key, skills[0].id).await;
    assert_eq!(revs.len(), 1);
    let r = &revs[0];
    assert_eq!(r.action, SkillRevisionAction::Create);
    assert_eq!(r.via, SkillChangeVia::Console);
    assert_eq!(r.actor_id, ADMIN);
    assert_eq!(r.actor_name.as_deref(), Some("Ken"));
    assert_eq!(r.actor_role, Some(TenantRole::Admin));
    assert!(r.chat.is_none());
    assert!(r.before.is_none());
    assert_eq!(r.after.as_ref().unwrap().body, "Use bullet points.");
    let ev = events(&h, 1).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].kind, SecurityEventKind::SkillCreated);
    assert_eq!(ev[0].actor_user_id.as_deref(), Some(ADMIN));
    assert_eq!(ev[0].detail.skill_via, Some(SkillChangeVia::Console));
    assert_eq!(ev[0].detail.channel_kind, None);
}

#[tokio::test]
async fn admin_changes_and_deletes_like_an_owner() {
    let (h, _b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    let mut a = admin(&h).await;
    let page = a.get(&tab(ws)).await;
    assert!(page.body.contains(&format!("id=\"skill-{id}-form\"")));
    let csrf = page.csrf();
    let resp = a
        .post(
            &format!("{}/{id}", tab(ws)),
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
    assert_eq!(
        a.get(&format!("{}/{id}/delete", tab(ws))).await.status,
        StatusCode::OK
    );
    let resp = a
        .post(&format!("{}/{id}/delete", tab(ws)), &csrf, &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(skills_of(&h, ws, key).await.is_empty());
    let revs = revisions(&h, ws, key, id).await;
    let actions: Vec<_> = revs.iter().map(|r| r.action).collect();
    assert_eq!(
        actions,
        vec![
            SkillRevisionAction::Delete,
            SkillRevisionAction::Update,
            SkillRevisionAction::Create
        ]
    );
    assert!(revs[..2].iter().all(|r| r.actor_id == ADMIN
        && r.via == SkillChangeVia::Console
        && r.actor_role == Some(TenantRole::Admin)));
}

#[tokio::test]
async fn owner_creates_updates_and_deletes_directly() {
    let (h, mut b, ws, key) = setup().await;
    let tr = Tr::new(Lang::En);
    let csrf = b.get(&tab(ws)).await.csrf();
    let resp = b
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
    assert_eq!(skill.body, "Use bullet points.");
    let page = b.get(&tab(ws)).await;
    assert!(has(
        &page.body,
        &tr.t1("skills-flash-created", "name", "Weekly report")
    ));

    let resp = b
        .post(
            &format!("{}/{}", tab(ws), skill.id),
            &csrf,
            &[
                ("name", "Weekly report"),
                ("description", "When writing the weekly report"),
                // Browser line breaks.
                ("body", "Use numbered lists.\r\nBe brief."),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(
        skills_of(&h, ws, key).await[0].body,
        "Use numbered lists.\nBe brief."
    );

    // Delete: a confirmation page first.
    let confirm = b.get(&format!("{}/{}/delete", tab(ws), skill.id)).await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(has(&confirm.body, &tr.t("skills-delete-hint")));
    assert_eq!(skills_of(&h, ws, key).await.len(), 1);
    let resp = b
        .post(&format!("{}/{}/delete", tab(ws), skill.id), &csrf, &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(skills_of(&h, ws, key).await.is_empty());
    assert_eq!(revisions(&h, ws, key, skill.id).await.len(), 3);

    let ev = events(&h, 3).await;
    let kinds: Vec<_> = ev.iter().map(|e| e.kind).collect();
    assert_eq!(kinds.len(), 3, "{kinds:?}");
    for k in [
        SecurityEventKind::SkillCreated,
        SecurityEventKind::SkillUpdated,
        SecurityEventKind::SkillDeleted,
    ] {
        assert!(kinds.contains(&k), "{k:?}");
    }
    for e in &ev {
        assert_eq!(e.actor_user_id.as_deref(), Some(OWNER));
        assert_eq!(e.subject.as_deref(), Some("Weekly report"));
        assert_eq!(e.detail.agent.as_deref(), Some("writer"));
        assert_eq!(e.detail.skill_via, Some(SkillChangeVia::Console));
        let all = format!("{e:?}");
        assert!(!all.contains("numbered"), "{all}");
        assert!(!all.contains("When writing"), "{all}");
    }
}

#[tokio::test]
async fn validation_errors_are_422_on_the_tab() {
    let (h, mut b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    let skill = skills_of(&h, ws, key).await.remove(0);
    let tr = Tr::new(Lang::En);
    let csrf = b.get(&tab(ws)).await.csrf();
    let long = "x".repeat(agents_store::MAX_SKILL_NAME_CHARS + 1);
    let resp = b
        .post(
            &tab(ws),
            &csrf,
            &[("name", long.as_str()), ("description", "d"), ("body", "b")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(resp.body.contains("href=\"#skill-new-name\""));
    assert!(has(
        &resp.body,
        &tr.n(
            "skills-error-name-too-long",
            "max",
            agents_store::MAX_SKILL_NAME_CHARS
        )
    ));
    // The typed values are kept.
    assert!(resp.body.contains(&long));
    // A duplicate name (ignoring case).
    let resp = b
        .post(
            &tab(ws),
            &csrf,
            &[
                ("name", "weekly REPORT"),
                ("description", "d"),
                ("body", "b"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &tr.t("skills-error-duplicate-name")));
    // Edit with an empty body.
    let resp = b
        .post(
            &format!("{}/{id}", tab(ws)),
            &csrf,
            &[
                ("name", "Weekly report"),
                ("description", "d"),
                ("body", ""),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(resp.body.contains(&format!("href=\"#skill-{id}-body\"")));
    assert_eq!(skills_of(&h, ws, key).await, vec![skill]);
    // Nothing but the creation was recorded.
    assert_eq!(revisions(&h, ws, key, id).await.len(), 1);
    assert!(events(&h, 0).await.is_empty());
}

// ----- 3.2 the timeline ------------------------------------------------------------

/// agent-skills「查看一次修改」: a change from a LINE group shows who, the
/// group, the excerpt and the line diff.
#[tokio::test]
async fn history_shows_one_change_with_origin_excerpt_and_diff() {
    let (h, mut b, ws, key) = setup_with_group().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    let rev = change(
        &h,
        ws,
        key,
        id,
        &SkillDraft::new(
            "Weekly report",
            "When writing the weekly report",
            "Use bullet points.\nEnd with next steps.\nAdd a summary.",
        ),
        &admin_in_group(),
    )
    .await;
    let tr = Tr::new(Lang::En);
    for url in [
        history(ws, id),
        format!("{}?to={}", history(ws, id), rev.id),
    ] {
        let page = b.get(&url).await;
        assert_eq!(page.status, StatusCode::OK, "{url}: {}", page.body);
        let body = &page.body;
        let cmp = &body[body.find("id=\"skill-comparison\"").unwrap()..];
        assert!(has(
            cmp,
            &tr.t2(
                "skills-actor",
                "name",
                "Ken",
                "role",
                tr.t("members-role-admin")
            )
        ));
        assert!(has(
            cmp,
            &tr.t1("skills-origin-line-group", "name", "Sales team")
        ));
        assert!(has(cmp, EXCERPT));
        assert!(cmp.contains("class=\"skill-diff\""));
        assert!(cmp.contains("- </span>Keep it short.</del>"));
        assert!(cmp.contains("+ </span>Add a summary.</ins>"));
        assert!(cmp.contains("</span>Use bullet points.</span>"));
    }
}

/// agent-skills「比較任兩版」: versions 2 and 5 of a skill.
#[tokio::test]
async fn compare_any_two_versions() {
    let (h, mut b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &SkillDraft::new("Tone", "Replying", "v1")).await;
    let mut revs = Vec::new();
    for (n, desc) in [
        (2, "Replying"),
        (3, "Replying"),
        (4, "Replying"),
        (5, "When replying"),
    ] {
        let d = SkillDraft::new(
            if n == 5 { "Customer tone" } else { "Tone" },
            desc,
            format!("v{n}\nshared"),
        );
        revs.push(change(&h, ws, key, id, &d, &owner_console()).await);
    }
    let (second, fifth) = (&revs[0], &revs[3]);
    let page = b
        .get(&format!(
            "{}?from={}&to={}",
            history(ws, id),
            second.id,
            fifth.id
        ))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = &page.body;
    let cmp = &body[body.find("id=\"skill-comparison\"").unwrap()..];
    // Name and description changes, old values struck through.
    assert!(cmp.contains("Tone</del>"));
    assert!(cmp.contains("Customer tone"));
    assert!(cmp.contains("Replying</del>"));
    assert!(cmp.contains("When replying"));
    assert!(cmp.contains("- </span>v2</del>"));
    assert!(cmp.contains("+ </span>v5</ins>"));
    assert!(cmp.contains("</span>shared</span>"));
    // The selects keep the choice (GET form, no JavaScript).
    assert!(body.contains("<form method=\"get\""));
    assert!(body.contains(&format!("<option value=\"{}\" selected>", second.id)));
    assert!(body.contains(&format!("<option value=\"{}\" selected>", fifth.id)));
    // Comparing a version with itself: same content.
    let page = b
        .get(&format!(
            "{}?from={}&to={}",
            history(ws, id),
            fifth.id,
            fifth.id
        ))
        .await;
    assert!(page.body.contains("id=\"skill-compare-same\""));
}

#[tokio::test]
async fn deleted_skill_history_still_opens() {
    let (h, mut b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    remove(&h, ws, key, id, &owner_console()).await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&history(ws, id)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = &page.body;
    assert!(body.contains("id=\"skill-deleted\""));
    assert!(has(
        body,
        &tr.t1("skills-history-title", "name", "Weekly report")
    ));
    assert_eq!(body.matches("<li class=\"card\" id=\"revision-").count(), 2);
    // The deletion has no restore button; the creation has one.
    let revs = revisions(&h, ws, key, id).await;
    assert!(!body.contains(&restore_url(ws, &revs[0])));
    assert!(body.contains(&restore_url(ws, &revs[1])));
    // The feed still lists both.
    let page = b.get(&tab(ws)).await;
    assert_eq!(feed_rows(&page.body), 2);
    assert!(feed(&page.body).contains(&format!("href=\"{}?to=", history(ws, id))));
}

#[tokio::test]
async fn other_workspace_skills_history_and_restore_are_not_found() {
    let (h, _b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    let rev = revisions(&h, ws, key, id).await.remove(0);
    // OTHER owns another workspace with an agent of the same id.
    let theirs = h.workspace("Other", OTHER).await;
    let mut o = h.signed_in(OTHER, "Ola").await;
    create_agent(&mut o, theirs, "Writer", "writer").await;
    let their_key = h.agent(theirs, "writer").unwrap().key;
    let csrf = o.get(&tab(theirs)).await.csrf();
    // Our workspace id: not a member.
    assert_eq!(o.get(&tab(ws)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(o.get(&history(ws, id)).await.status, StatusCode::NOT_FOUND);
    // Their own workspace, but our skill and revision ids.
    assert_eq!(
        o.get(&history(theirs, id)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        o.post(&restore_url(theirs, &rev), &csrf, &[]).await.status,
        StatusCode::NOT_FOUND
    );
    for (path, fields) in [
        (
            format!("{}/{id}", tab(theirs)),
            vec![("name", "X"), ("description", "Y"), ("body", "Z")],
        ),
        (format!("{}/{id}/delete", tab(theirs)), vec![]),
    ] {
        assert_eq!(
            o.post(&path, &csrf, &fields).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    // Their own skill compared with our revision id.
    let theirs_id = add_skill(&h, theirs, their_key, &report_draft()).await;
    assert_eq!(
        o.get(&format!("{}?from={}", history(theirs, theirs_id), rev.id))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(skills_of(&h, ws, key).await.len(), 1);
    assert_eq!(revisions(&h, ws, key, id).await.len(), 1);
}

// ----- 3.3 restore ---------------------------------------------------------------

/// web-console「復原技能後回到技能分頁」and agent-skills「復原到上一版」.
#[tokio::test]
async fn restore_returns_to_the_skills_tab_with_a_confirmation() {
    let (h, mut b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    let good = revisions(&h, ws, key, id).await.remove(0);
    let bad = change(
        &h,
        ws,
        key,
        id,
        &SkillDraft::new("Weekly report", "d", "garbage"),
        &admin_in_group(),
    )
    .await;
    let page = b.get(&history(ws, id)).await;
    assert!(
        page.body
            .contains(&format!("action=\"{}\"", restore_url(ws, &good)))
    );
    let resp = b.post(&restore_url(ws, &good), &page.csrf(), &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), tab(ws));
    let skill = skills_of(&h, ws, key).await.remove(0);
    assert_eq!(skill.draft(), report_draft());
    let revs = revisions(&h, ws, key, id).await;
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].action, SkillRevisionAction::Restore);
    assert_eq!(revs[0].restored_from, Some(good.id));
    assert_eq!(revs[0].via, SkillChangeVia::Console);
    assert_eq!(revs[0].actor_id, OWNER);
    // The restored-over change stays in the history.
    assert_eq!(revs[1].id, bad.id);
    let tr = Tr::new(Lang::En);
    let page = b.get(&tab(ws)).await;
    assert!(has(
        &page.body,
        &Tr::new(Lang::En).msg(
            &Message::new("skills-flash-restored")
                .text("name", "Weekly report")
                .text("revision", good.id)
        )
    ));
    assert!(has(
        feed(&page.body),
        &tr.t1("skills-restored-from", "revision", good.id)
    ));
    // Security log: names only, from the console.
    let ev = events(&h, 1).await;
    let e = ev
        .iter()
        .find(|e| e.kind == SecurityEventKind::SkillRestored)
        .expect("restore recorded");
    assert_eq!(e.tenant, Some(ws));
    assert_eq!(e.actor_user_id.as_deref(), Some(OWNER));
    assert_eq!(e.subject.as_deref(), Some("Weekly report"));
    assert_eq!(e.detail.agent.as_deref(), Some("writer"));
    assert_eq!(e.detail.skill_via, Some(SkillChangeVia::Console));
    let all = format!("{e:?}");
    assert!(!all.contains("bullet"), "{all}");
    assert!(!all.contains("When writing"), "{all}");
    // The owner's security page names the event.
    let page = b.get(&format!("/console/w/{ws}/security")).await;
    assert!(has(&page.body, &tr.t("security-kind-skill-restored")));
}

/// agent-skills「還原已刪除的技能」: the skill comes back under its id and
/// the timeline continues.
#[tokio::test]
async fn admin_restores_a_deleted_skill_found_in_the_feed() {
    let (h, _b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    remove(&h, ws, key, id, &admin_in_group()).await;
    let mut a = admin(&h).await;
    let page = a.get(&format!("{}?via=chat", tab(ws))).await;
    assert_eq!(feed_rows(&page.body), 1);
    let create = revisions(&h, ws, key, id).await.remove(1);
    let resp = a.post(&restore_url(ws, &create), &page.csrf(), &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let skills = skills_of(&h, ws, key).await;
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].id, id);
    assert_eq!(skills[0].updated_by, ADMIN);
    let revs = revisions(&h, ws, key, id).await;
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].action, SkillRevisionAction::Restore);
    assert_eq!(revs[0].actor_role, Some(TenantRole::Admin));
    let page = a.get(&history(ws, id)).await;
    assert!(!page.body.contains("id=\"skill-deleted\""));
}

/// agent-skills「名稱衝突」: a 422 with the reason, both skills unchanged.
#[tokio::test]
async fn restoring_over_a_taken_name_is_a_422_with_the_reason() {
    let (h, mut b, ws, key) = setup().await;
    let old = add_skill(&h, ws, key, &report_draft()).await;
    remove(&h, ws, key, old, &owner_console()).await;
    let new = add_skill(
        &h,
        ws,
        key,
        &SkillDraft::new("weekly REPORT", "New", "New body"),
    )
    .await;
    let create = revisions(&h, ws, key, old).await.remove(1);
    let csrf = b.get(&tab(ws)).await.csrf();
    let resp = b.post(&restore_url(ws, &create), &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &Tr::new(Lang::En).t("skills-restore-error-duplicate-name")
    ));
    assert!(
        resp.body
            .contains(&format!("href=\"#revision-{}\"", create.id))
    );
    let skills = skills_of(&h, ws, key).await;
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].id, new);
    assert_eq!(skills[0].body, "New body");
    assert_eq!(revisions(&h, ws, key, old).await.len(), 2);
    assert!(
        events(&h, 0)
            .await
            .iter()
            .all(|e| e.kind != SecurityEventKind::SkillRestored)
    );
}

#[tokio::test]
async fn a_deletion_cannot_be_restored() {
    let (h, mut b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    remove(&h, ws, key, id, &owner_console()).await;
    let deletion = revisions(&h, ws, key, id).await.remove(0);
    let csrf = b.get(&tab(ws)).await.csrf();
    let resp = b.post(&restore_url(ws, &deletion), &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &Tr::new(Lang::En).t("skills-restore-error-delete")
    ));
    assert!(skills_of(&h, ws, key).await.is_empty());
}

#[tokio::test]
async fn a_revision_of_another_skill_is_not_found() {
    let (h, mut b, ws, key) = setup().await;
    let a = add_skill(&h, ws, key, &report_draft()).await;
    let other = add_skill(&h, ws, key, &SkillDraft::new("Tone", "d", "b")).await;
    let rev = revisions(&h, ws, key, other).await.remove(0);
    let csrf = b.get(&tab(ws)).await.csrf();
    let resp = b
        .post(
            &format!(
                "/console/w/{ws}/agents/writer/skills/{a}/revisions/{}/restore",
                rev.id
            ),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(
        b.get(&format!("{}?to={}", history(ws, a), rev.id))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // Restoring needs the CSRF token like every other change.
    let wrong = "x".repeat(43);
    let resp = b.post(&restore_url(ws, &rev), &wrong, &[]).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(revisions(&h, ws, key, other).await.len(), 1);
}

// ----- 3.4 the change feed ---------------------------------------------------------

/// agent-skills「篩選變動總覽」: only chat changes, deleted skills included,
/// by GET parameters.
#[tokio::test]
async fn the_feed_filters_by_source_and_actor() {
    let (h, mut b, ws, key) = setup_with_group().await;
    let kept = add_skill(&h, ws, key, &report_draft()).await;
    let gone = add_skill(&h, ws, key, &SkillDraft::new("Shipping check", "d", "b")).await;
    change(
        &h,
        ws,
        key,
        kept,
        &SkillDraft::new("Weekly report", "d", "chat body"),
        &admin_in_group(),
    )
    .await;
    remove(&h, ws, key, gone, &admin_in_group()).await;
    let tr = Tr::new(Lang::En);

    let page = b.get(&tab(ws)).await;
    assert_eq!(feed_rows(&page.body), 4);
    // The filter is a plain GET form.
    let f = feed(&page.body);
    assert!(f.contains("<form method=\"get\""));
    assert!(f.contains("name=\"via\""));
    assert!(f.contains("name=\"actor\""));
    assert!(f.contains(&format!("<option value=\"{ADMIN}\">Ken</option>")));

    let page = b.get(&format!("{}?via=chat", tab(ws))).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(feed_rows(&page.body), 2);
    let f = feed(&page.body);
    assert!(f.contains("Shipping check"), "deleted skill listed");
    assert!(!f.contains(&format!(
        "badge--success\">{}",
        tr.t("skills-action-create")
    )));
    assert!(f.contains("<option value=\"chat\" selected>"));
    assert!(f.contains(&tr.t("skills-filter-clear")));

    let page = b.get(&format!("{}?actor={OWNER}", tab(ws))).await;
    assert_eq!(feed_rows(&page.body), 2);
    assert!(!feed(&page.body).contains(EXCERPT));

    let page = b.get(&format!("{}?actor={OWNER}&via=chat", tab(ws))).await;
    assert_eq!(feed_rows(&page.body), 0);
    assert!(page.body.contains("id=\"skill-changes-none\""));
    // Unknown values are ignored.
    let page = b.get(&format!("{}?via=nope&page=x", tab(ws))).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(feed_rows(&page.body), 4);
}

#[tokio::test]
async fn the_feed_pages_by_fifty() {
    let (h, mut b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    for n in 0..55 {
        let mut d = report_draft();
        d.body = format!("version {n}");
        change(&h, ws, key, id, &d, &admin_in_group()).await;
    }
    let page = b.get(&format!("{}?via=chat", tab(ws))).await;
    assert_eq!(feed_rows(&page.body), 50);
    let older = format!("{}?via=chat&#38;page=2#skill-changes", tab(ws));
    assert!(
        page.body.contains(&format!("href=\"{older}\"")),
        "older link"
    );
    assert!(!page.body.contains("rel=\"prev\""));
    let page = b.get(&format!("{}?via=chat&page=2", tab(ws))).await;
    assert_eq!(feed_rows(&page.body), 5);
    assert!(page.body.contains(&format!(
        "rel=\"prev\" href=\"{}?via=chat#skill-changes\"",
        tab(ws)
    )));
    assert!(!page.body.contains("rel=\"next\""));
    // Without a filter: 56 changes, the last one on page 2.
    let page = b.get(&format!("{}?page=2", tab(ws))).await;
    assert_eq!(feed_rows(&page.body), 6);
}

// ----- 3.5 no proposals any more ---------------------------------------------------

/// web-console「核准技能提案後回到技能分頁」: the old URLs are gone.
#[tokio::test]
async fn old_skill_proposal_urls_are_not_found() {
    let (h, mut b, ws, key) = setup().await;
    add_skill(&h, ws, key, &report_draft()).await;
    let csrf = b.get(&tab(ws)).await.csrf();
    for action in ["approve", "reject"] {
        let url = format!("/console/w/{ws}/agents/writer/skill-proposals/1/{action}");
        let resp = b.post(&url, &csrf, &[]).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{url}");
        assert_eq!(b.get(&url).await.status, StatusCode::NOT_FOUND, "{url}");
    }
    assert_eq!(skills_of(&h, ws, key).await.len(), 1);
}

/// web-console「總覽中的技能提案」: a chat change does not show up as
/// waiting for approval.
#[tokio::test]
async fn overview_has_no_skill_items() {
    let (h, _b, ws, key) = setup().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    change(
        &h,
        ws,
        key,
        id,
        &SkillDraft::new("Weekly report", "d", "b"),
        &admin_in_group(),
    )
    .await;
    let mut a = admin(&h).await;
    let overview = a.get(&format!("/console/w/{ws}")).await;
    assert_eq!(overview.status, StatusCode::OK);
    assert!(!overview.body.contains("id=\"pending-proposals\""));
    assert!(!overview.body.contains("skill-proposal"));
    assert!(!overview.body.contains("/skills#proposals"));
}

// ----- the switch -------------------------------------------------------------------

#[tokio::test]
async fn chat_skill_edits_switch_saves_only_its_tab() {
    let (h, mut b, ws, key) = setup().await;
    let ts = h.store.tenant(ws);
    assert_eq!(ts.chat_skill_edits_enabled(key).await.unwrap(), Some(true));
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}/agents/writer/tools")).await;
    assert!(
        page.body
            .contains("name=\"chat_skill_edits\" value=\"1\" checked")
    );
    assert!(has(&page.body, &tr.t("agents-chat-skill-edits")));
    let before = ts.agent_record(key).await.unwrap().unwrap();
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
                // Fields of other tabs are ignored.
                ("name", "Changed"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(ts.chat_skill_edits_enabled(key).await.unwrap(), Some(false));
    assert_eq!(ts.schedule_tools_enabled(key).await.unwrap(), Some(true));
    let after = ts.agent_record(key).await.unwrap().unwrap();
    assert_eq!(after.definition.name, before.definition.name);
    assert_eq!(after.definition.model, before.definition.model);
    assert_eq!(
        after.definition.instructions,
        before.definition.instructions
    );
    // Saving another tab keeps the switch.
    let csrf = b
        .get(&format!("/console/w/{ws}/agents/writer"))
        .await
        .csrf();
    b.post(
        &format!("/console/w/{ws}/agents/writer"),
        &csrf,
        &[
            ("section", "settings"),
            ("name", "Writer"),
            ("slug", "writer"),
            ("model", "claude-sonnet-5-5"),
            ("effort", "high"),
            ("instructions", "Be brief."),
        ],
    )
    .await;
    assert_eq!(ts.chat_skill_edits_enabled(key).await.unwrap(), Some(false));
    let page = b.get(&format!("/console/w/{ws}/agents/writer/tools")).await;
    assert!(page.body.contains("name=\"chat_skill_edits\" value=\"1\">"));
}

#[tokio::test]
async fn admin_may_change_the_switch() {
    let (h, _b, ws, key) = setup().await;
    let mut a = admin(&h).await;
    let csrf = a
        .get(&format!("/console/w/{ws}/agents/writer/tools"))
        .await
        .csrf();
    let resp = a
        .post(
            &format!("/console/w/{ws}/agents/writer"),
            &csrf,
            &[
                ("section", "tools"),
                ("network", "none"),
                ("schedule_tools", "0"),
                ("schedule_tools", "1"),
                ("chat_skill_edits", "0"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.store
            .tenant(ws)
            .chat_skill_edits_enabled(key)
            .await
            .unwrap(),
        Some(false)
    );
}

// ----- search and languages -----------------------------------------------------------

#[tokio::test]
async fn search_finds_the_skills_tab() {
    let (_h, mut b, ws, _) = setup().await;
    let want = format!("href=\"/console/w/{ws}/agents/writer/skills\"");
    for q in ["Writer+skills", "Writer+history", "restore"] {
        let page = b.get(&format!("/console/w/{ws}/search?q={q}")).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains(&want), "q={q}");
    }
    let mut b = b;
    b.accept_language = Some("zh-TW".into());
    for q in ["Writer 技能", "Writer 復原"] {
        let q: String = url::form_urlencoded::byte_serialize(q.as_bytes()).collect();
        let page = b.get(&format!("/console/w/{ws}/search?q={q}")).await;
        assert!(page.body.contains(&want), "q={q}");
    }
}

#[tokio::test]
async fn skills_tab_and_history_render_in_every_language() {
    let (h, mut b, ws, key) = setup_with_group().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    change(
        &h,
        ws,
        key,
        id,
        &SkillDraft::new("Weekly report", "d", "b"),
        &admin_in_group(),
    )
    .await;
    for lang in Lang::ALL {
        b.accept_language = Some(lang.code().into());
        let tr = Tr::new(lang);
        let page = b.get(&tab(ws)).await;
        assert_eq!(page.status, StatusCode::OK, "{lang:?}");
        assert!(has(&page.body, &tr.t("skills-changes-title")), "{lang:?}");
        assert!(has(&page.body, &tr.t("skills-new-title")), "{lang:?}");
        let page = b.get(&history(ws, id)).await;
        assert_eq!(page.status, StatusCode::OK, "{lang:?}");
        assert!(has(&page.body, &tr.t("skills-timeline-title")), "{lang:?}");
        assert!(
            has(&page.body, &tr.t("skills-revision-restore")),
            "{lang:?}"
        );
    }
}

// ----- line-group-skill-edit-mode 4.2: guest actors ---------------------------

/// A LINE group member who is not a workspace member (`auto` group).
fn guest_in_group() -> SkillChangeActor {
    SkillChangeActor::chat_guest(
        "line:U1234",
        Some("Guest Gus".into()),
        SkillChatSource {
            channel_kind: "line".into(),
            channel_id: Some(GROUP.into()),
            run_id: "run-2".into(),
            source_excerpt: Some(EXCERPT.into()),
            ..SkillChatSource::default()
        },
    )
}

#[tokio::test]
async fn guest_actors_show_their_name_and_the_non_member_label() {
    let (h, mut b, ws, key) = setup_with_group().await;
    let id = add_skill(&h, ws, key, &report_draft()).await;
    let mut d = report_draft();
    d.body = "Use bullet points.".into();
    change(&h, ws, key, id, &d, &guest_in_group()).await;
    let tr = Tr::new(Lang::En);
    let label = tr.t1("skills-actor-guest", "name", "Guest Gus");
    assert!(label.contains("group member (not a workspace member)"));
    // The change feed and the skill's timeline.
    let page = b.get(&tab(ws)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(has(feed(&page.body), &label), "{}", feed(&page.body));
    let timeline = b.get(&history(ws, id)).await;
    assert_eq!(timeline.status, StatusCode::OK, "{}", timeline.body);
    assert!(has(&timeline.body, &label));
    // The console's own change has the role, not the label.
    assert!(!has(
        &page.body,
        &tr.t1("skills-actor-guest", "name", "Mei")
    ));
}
