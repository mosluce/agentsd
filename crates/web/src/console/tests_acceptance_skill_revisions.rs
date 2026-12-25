//! Blind acceptance tests for skill-direct-apply in the console (agent-skills
//! 「在 console 管理技能與更新紀錄」「復原技能版本」, web-console, security-audit-log),
//! written from the spec deltas only.

use std::net::IpAddr;

use agents_core::{AgentKey, TenantId};
use agents_store::{
    SecurityEvent, SecurityEventFilter, SecurityEventKind, SkillChangeActor, SkillChangeVia,
    SkillChatSource, SkillDraft, SkillId, SkillRevision, SkillRevisionAction,
};

use super::*;
use crate::edge::ClientIp;

const IP: &str = "198.51.100.23";
const GROUP: &str = "Cabcabcabcabcabcabcabcabcabcabca";
const EXCERPT: &str = "EXCERPT-MARK 老樣子改成 12 箱";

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

/// `signed` with every request coming from [`IP`].
fn from_ip(h: &Harness, signed: &Browser) -> Browser {
    let ip: IpAddr = IP.parse().unwrap();
    let router = h.router.clone().layer(axum::middleware::from_fn(
        move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.extensions_mut().insert(ClientIp(ip));
            next.run(req).await
        },
    ));
    Browser {
        router,
        cookies: signed.cookies.clone(),
        accept_language: signed.accept_language.clone(),
    }
}

struct W {
    h: Harness,
    owner: Browser,
    admin: Browser,
    ws: TenantId,
    key: AgentKey,
}

async fn setup() -> W {
    let h = harness().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let resp = create_agent(&mut owner, ws, "Writer", "writer").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let key = h.agent(ws, "writer").unwrap().key;
    let admin = h.signed_in(ADMIN, "Ken").await;
    W {
        h,
        owner,
        admin,
        ws,
        key,
    }
}

fn tab(ws: TenantId) -> String {
    format!("/console/w/{ws}/agents/writer/skills")
}

fn hist(ws: TenantId, id: SkillId) -> String {
    format!("{}/{id}/history", tab(ws))
}

fn restore_url(ws: TenantId, id: SkillId, rev: &SkillRevision) -> String {
    format!("{}/{id}/revisions/{}/restore", tab(ws), rev.id)
}

fn console_owner() -> SkillChangeActor {
    SkillChangeActor::console(OWNER, Some("Mei".into()), TenantRole::Owner)
}

fn line_admin() -> SkillChangeActor {
    SkillChangeActor::chat(
        ADMIN,
        Some("阿明".into()),
        TenantRole::Admin,
        SkillChatSource {
            channel_kind: "line".into(),
            guild_id: None,
            channel_id: Some(GROUP.into()),
            thread_id: Some(GROUP.into()),
            run_id: "run-xyz".into(),
            source_excerpt: Some(EXCERPT.into()),
        },
    )
}

impl W {
    async fn create(&self, actor: &SkillChangeActor, name: &str, body: &str) -> SkillId {
        self.h
            .store
            .tenant(self.ws)
            .create_skill(
                self.key,
                &SkillDraft::new(name, format!("When {name}"), body),
                actor,
                self.h.clock.now(),
            )
            .await
            .unwrap()
            .unwrap()
            .skill
            .id
    }

    async fn update(&self, actor: &SkillChangeActor, id: SkillId, name: &str, body: &str) {
        self.h
            .store
            .tenant(self.ws)
            .update_skill(
                self.key,
                id,
                &SkillDraft::new(name, format!("When {name}"), body),
                actor,
                self.h.clock.now(),
            )
            .await
            .unwrap()
            .unwrap();
    }

    async fn delete(&self, actor: &SkillChangeActor, id: SkillId) {
        self.h
            .store
            .tenant(self.ws)
            .delete_skill(self.key, id, actor, self.h.clock.now())
            .await
            .unwrap()
            .unwrap();
    }

    async fn revs(&self, id: SkillId) -> Vec<SkillRevision> {
        self.h
            .store
            .tenant(self.ws)
            .skill_revisions(self.key, id)
            .await
            .unwrap()
    }

    async fn body(&self, name: &str) -> Option<String> {
        self.h
            .store
            .tenant(self.ws)
            .skill_by_name(self.key, name)
            .await
            .unwrap()
            .map(|s| s.body)
    }
}

async fn skill_events(h: &Harness) -> Vec<SecurityEvent> {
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

// ---- 查看一次修改 ----

#[tokio::test]
async fn timeline_shows_a_line_group_change_with_excerpt_and_diff() {
    let mut w = setup().await;
    let id = w
        .create(&console_owner(), "口語對照表", "老樣子 = 10 箱\n共同行")
        .await;
    w.update(&line_admin(), id, "口語對照表", "老樣子 = 12 箱\n共同行")
        .await;
    let page = w.owner.get(&hist(w.ws, id)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let b = &page.body;
    assert!(b.contains("阿明"), "actor shown");
    assert!(b.contains("EXCERPT-MARK"), "excerpt shown in console");
    assert!(b.contains("<del") && b.contains("<ins"), "diff marked");
    assert!(b.contains("10 箱") && b.contains("12 箱"));
    // The admin sees the same page (same rights).
    let page = w.admin.get(&hist(w.ws, id)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("EXCERPT-MARK"));
}

// ---- 比較任兩版 ----

#[tokio::test]
async fn compare_any_two_revisions() {
    let mut w = setup().await;
    let id = w.create(&console_owner(), "alpha-name", "BODY-ONE").await;
    for i in 2..=5 {
        let name = if i == 5 { "omega-name" } else { "alpha-name" };
        w.update(&console_owner(), id, name, &format!("BODY-{i}"))
            .await;
    }
    let revs = w.revs(id).await; // newest first: 5,4,3,2,1
    assert_eq!(revs.len(), 5);
    let (second, fifth) = (&revs[3], &revs[0]);
    let url = format!("{}?from={}&to={}", hist(w.ws, id), second.id, fifth.id);
    let page = w.owner.get(&url).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let b = &page.body;
    assert!(b.contains("BODY-2"), "from body");
    assert!(b.contains("BODY-5"), "to body");
    assert!(
        b.contains("alpha-name") && b.contains("omega-name"),
        "name diff"
    );
    assert!(
        b.contains("When alpha-name") && b.contains("When omega-name"),
        "description diff"
    );
    // Revisions of another tenant in the compare: 404 or ignored, never shown.
    let theirs = w.h.workspace("Other", OTHER).await;
    let ok =
        w.h.store
            .tenant(theirs)
            .create_agent(agents_store::AgentDefinition {
                slug: agents_core::AgentId::new("writer").unwrap(),
                name: "W".into(),
                model: "claude-sonnet-5-5".into(),
                effort: Default::default(),
                network: Default::default(),
                instructions: String::new(),
                connectors: vec![],
                resources: None,
                disabled: false,
            })
            .await
            .unwrap();
    let foreign =
        w.h.store
            .tenant(theirs)
            .create_skill(
                ok.key,
                &SkillDraft::new("x", "d", "FOREIGN-BODY"),
                &SkillChangeActor::console(OTHER, None, TenantRole::Owner),
                w.h.clock.now(),
            )
            .await
            .unwrap()
            .unwrap();
    let url = format!(
        "{}?from={}&to={}",
        hist(w.ws, id),
        foreign.revision.id,
        fifth.id
    );
    let page = w.owner.get(&url).await;
    assert!(
        !page.body.contains("FOREIGN-BODY"),
        "foreign revision shown"
    );
}

// ---- admin 直接新增 / 復原 ----

#[tokio::test]
async fn admin_creates_and_restores_with_security_events() {
    let w = setup().await;
    let mut a = from_ip(&w.h, &w.admin);
    let csrf = a.get(&tab(w.ws)).await.csrf();
    let resp = a
        .post(
            &tab(w.ws),
            &csrf,
            &[
                ("name", "Weekly report"),
                ("description", "DESC-SECRET when reporting"),
                ("body", "BODY-SECRET-v1"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let id = w.h.store.tenant(w.ws).skills(w.key).await.unwrap()[0].id;
    let revs = w.revs(id).await;
    assert_eq!(revs.len(), 1);
    assert_eq!(revs[0].action, SkillRevisionAction::Create);
    assert_eq!(revs[0].via, SkillChangeVia::Console);
    assert_eq!(revs[0].actor_id, ADMIN);
    assert_eq!(revs[0].actor_role, Some(TenantRole::Admin));
    // Effective right away: the index has it.
    assert_eq!(
        w.h.store
            .tenant(w.ws)
            .skill_index(w.key)
            .await
            .unwrap()
            .len(),
        1
    );
    w.update(&line_admin(), id, "Weekly report", "BODY-SECRET-v2")
        .await;
    let first = w.revs(id).await.pop().unwrap();
    let resp = a.post(&restore_url(w.ws, id, &first), &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    // web-console「復原技能後回到技能分頁」
    assert!(
        resp.location().starts_with(&tab(w.ws)),
        "{}",
        resp.location()
    );
    let landing = a.get(resp.location()).await;
    assert_eq!(landing.status, StatusCode::OK);
    assert_eq!(
        w.body("Weekly report").await.as_deref(),
        Some("BODY-SECRET-v1")
    );
    let revs = w.revs(id).await;
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].action, SkillRevisionAction::Restore);
    assert_eq!(revs[0].restored_from, Some(first.id));
    assert_eq!(revs[0].via, SkillChangeVia::Console);

    let evs = skill_events(&w.h).await;
    let created = evs
        .iter()
        .find(|e| e.kind == SecurityEventKind::SkillCreated)
        .expect("create event");
    assert_eq!(created.actor_user_id.as_deref(), Some(ADMIN));
    let restored = evs
        .iter()
        .find(|e| e.kind == SecurityEventKind::SkillRestored)
        .expect("restore event");
    assert_eq!(restored.tenant, Some(w.ws));
    assert_eq!(restored.actor_user_id.as_deref(), Some(ADMIN));
    assert_eq!(restored.client_ip, Some(IP.parse().unwrap()));
    assert_eq!(restored.detail.agent.as_deref(), Some("writer"));
    let dump = format!("{restored:?}");
    assert!(dump.contains("Weekly report"), "{dump}");
    for e in &evs {
        let dump = format!("{e:?}");
        assert!(!dump.contains("BODY-SECRET"), "{dump}");
        assert!(!dump.contains("DESC-SECRET"), "{dump}");
        assert!(!dump.contains("EXCERPT-MARK"), "{dump}");
    }
    // No proposal decisions any more.
    let all =
        w.h.store
            .security_events()
            .query(&SecurityEventFilter {
                limit: Some(1_000),
                ..SecurityEventFilter::default()
            })
            .await
            .unwrap();
    assert!(
        !all.iter().any(
            |e| format!("{:?}", e.kind).to_lowercase().contains("proposal")
                && format!("{:?}", e.kind).to_lowercase().contains("skill")
        ),
        "{all:?}"
    );
}

// ---- 還原已刪除的技能 / 名稱衝突 ----

#[tokio::test]
async fn restore_a_deleted_skill_from_the_changes_overview() {
    let mut w = setup().await;
    let id = w
        .create(&console_owner(), "出貨審核流程", "CHECK-TWICE")
        .await;
    w.delete(&line_admin(), id).await;
    // The overview lists the deleted skill's changes.
    let page = w.owner.get(&tab(w.ws)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("出貨審核流程"),
        "deleted skill in overview"
    );
    assert!(page.body.contains(&hist(w.ws, id)), "links to its history");
    // Its history page still works.
    let hp = w.owner.get(&hist(w.ws, id)).await;
    assert_eq!(hp.status, StatusCode::OK, "{}", hp.body);
    let revs = w.revs(id).await;
    let created = revs
        .iter()
        .find(|r| r.action == SkillRevisionAction::Create)
        .unwrap()
        .clone();
    let deletion = revs[0].clone();
    // Restoring the deletion itself is refused.
    let resp = w
        .owner
        .post(&restore_url(w.ws, id, &deletion), &hp.csrf(), &[])
        .await;
    assert_ne!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert!(w.body("出貨審核流程").await.is_none());

    // Name conflict.
    let other = w
        .create(&console_owner(), "出貨審核流程", "OTHER-BODY")
        .await;
    let resp = w
        .owner
        .post(&restore_url(w.ws, id, &created), &hp.csrf(), &[])
        .await;
    let follow = if resp.status == StatusCode::SEE_OTHER {
        w.owner.get(resp.location()).await.body
    } else {
        resp.body.clone()
    };
    assert_eq!(w.body("出貨審核流程").await.as_deref(), Some("OTHER-BODY"));
    assert_eq!(w.revs(id).await.len(), 2, "no restore revision");
    assert_eq!(w.revs(other).await.len(), 1);
    assert!(
        follow.contains("同名") || follow.to_lowercase().contains("name"),
        "explains the conflict"
    );

    // Free the name, then restore: same skill, same timeline.
    w.delete(&console_owner(), other).await;
    let resp = w
        .owner
        .post(&restore_url(w.ws, id, &created), &hp.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let back =
        w.h.store
            .tenant(w.ws)
            .skill_by_name(w.key, "出貨審核流程")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(back.id, id);
    assert_eq!(back.body, "CHECK-TWICE");
    let revs = w.revs(id).await;
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].action, SkillRevisionAction::Restore);
}

// ---- 篩選變動總覽 ----

#[tokio::test]
async fn changes_overview_filters_by_source_and_actor() {
    let mut w = setup().await;
    let kept = w.create(&console_owner(), "CONSOLE-SKILL", "c").await;
    let gone = w.create(&line_admin(), "CHAT-GONE", "g").await;
    w.delete(&console_owner(), gone).await;
    w.update(&line_admin(), kept, "CONSOLE-SKILL", "c2").await;
    let page = w.owner.get(&format!("{}?via=chat", tab(w.ws))).await;
    assert_eq!(page.status, StatusCode::OK);
    let feed = section(&page.body, "skill-changes");
    assert!(
        feed.contains("CHAT-GONE"),
        "deleted skill's chat change listed"
    );
    // Only chat changes: two of them (create of CHAT-GONE, update of
    // CONSOLE-SKILL); the console ones are not listed.
    assert_eq!(rows(feed), 2, "{feed}");
    let page = w.owner.get(&format!("{}?via=console", tab(w.ws))).await;
    let feed = section(&page.body, "skill-changes");
    assert_eq!(rows(feed), 2, "{feed}");
    let page = w.owner.get(&format!("{}?actor={ADMIN}", tab(w.ws))).await;
    let feed = section(&page.body, "skill-changes");
    assert_eq!(rows(feed), 2, "{feed}");
    assert!(!feed.contains("Mei ·"), "{feed}");
    // Unfiltered, newest first.
    let page = w.owner.get(&tab(w.ws)).await;
    let feed = section(&page.body, "skill-changes");
    assert_eq!(rows(feed), 4, "{feed}");
}

/// The part of `body` from the element with `id` on.
fn section<'a>(body: &'a str, id: &str) -> &'a str {
    let start = body
        .find(&format!("id=\"{id}\""))
        .unwrap_or_else(|| panic!("no #{id}"));
    &body[start..]
}

/// Rows of the first table body in `html`.
fn rows(html: &str) -> usize {
    let Some(start) = html.find("<tbody") else {
        return 0;
    };
    let end = start + html[start..].find("</tbody>").unwrap();
    html[start..end].matches("<tr").count()
}

// ---- 其他租戶的紀錄 ----

#[tokio::test]
async fn other_tenants_get_404_and_nothing_changes() {
    let w = setup().await;
    let id = w.create(&console_owner(), "secret", "SECRET-BODY").await;
    w.update(&console_owner(), id, "secret", "SECRET-BODY-2")
        .await;
    let rev = w.revs(id).await.pop().unwrap();
    let theirs = w.h.workspace("Other", OTHER).await;
    let mut o = w.h.signed_in(OTHER, "Ola").await;
    create_agent(&mut o, theirs, "Writer", "writer").await;
    let csrf = o.get(&tab(theirs)).await.csrf();
    for path in [
        tab(w.ws),
        hist(w.ws, id),
        hist(theirs, id),
        format!("{}?from={}&to={}", hist(theirs, id), rev.id, rev.id),
    ] {
        let r = o.get(&path).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
        assert!(!r.body.contains("SECRET-BODY"));
    }
    for path in [
        restore_url(w.ws, id, &rev),
        restore_url(theirs, id, &rev),
        format!("{}/{id}/delete", tab(theirs)),
        format!("{}/{id}", tab(theirs)),
    ] {
        let r = o
            .post(
                &path,
                &csrf,
                &[("name", "x"), ("description", "y"), ("body", "z")],
            )
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(w.body("secret").await.as_deref(), Some("SECRET-BODY-2"));
    assert_eq!(w.revs(id).await.len(), 2);
    // A revision of another skill/agent through this skill's URL: 404.
    let mut ow = w.owner.clone();
    let other_skill = w.create(&console_owner(), "second", "s").await;
    let other_rev = w.revs(other_skill).await.pop().unwrap();
    let c = ow.get(&tab(w.ws)).await.csrf();
    let r = ow.post(&restore_url(w.ws, id, &other_rev), &c, &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "revision of another skill");
    assert_eq!(w.body("secret").await.as_deref(), Some("SECRET-BODY-2"));
}

// ---- old skill proposal URLs ----

#[tokio::test]
async fn old_skill_proposal_urls_are_404() {
    let mut w = setup().await;
    w.create(&console_owner(), "kept", "k").await;
    let csrf = w.owner.get(&tab(w.ws)).await.csrf();
    let admin_csrf = w.admin.get(&tab(w.ws)).await.csrf();
    let id = uuid::Uuid::new_v4();
    for base in [
        format!("/console/w/{}/skill-proposals/{id}", w.ws),
        format!("/console/w/{}/agents/writer/skill-proposals/{id}", w.ws),
    ] {
        let r = w.owner.get(&base).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "GET {base}");
        for action in ["approve", "reject"] {
            let url = format!("{base}/{action}");
            assert_eq!(
                w.owner.get(&url).await.status,
                StatusCode::NOT_FOUND,
                "GET {url}"
            );
            assert_eq!(
                w.owner.post(&url, &csrf, &[]).await.status,
                StatusCode::NOT_FOUND,
                "POST {url}"
            );
            assert_eq!(
                w.admin.post(&url, &admin_csrf, &[]).await.status,
                StatusCode::NOT_FOUND,
                "POST {url}"
            );
        }
    }
    assert_eq!(w.body("kept").await.as_deref(), Some("k"));
}

// ---- web-console 總覽中的技能提案 ----

#[tokio::test]
async fn overview_has_no_skill_items_after_a_chat_change() {
    let mut w = setup().await;
    let id = w.create(&line_admin(), "chat-made", "x").await;
    w.update(&line_admin(), id, "chat-made", "y").await;
    let ov = w.admin.get(&format!("/console/w/{}", w.ws)).await;
    assert_eq!(ov.status, StatusCode::OK);
    assert!(
        !ov.body.contains("chat-made"),
        "skill change on the overview"
    );
    assert!(!ov.body.contains("skill-proposals"));
}

// ---- 「工具與權限」: the renamed setting, editable by members ----

#[tokio::test]
async fn admin_turns_chat_skill_edits_off_and_on() {
    let mut w = setup().await;
    w.admin.accept_language = Some("zh-TW".into());
    let page = w
        .admin
        .get(&format!("/console/w/{}/agents/writer/tools", w.ws))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("允許在聊天中修改技能"),
        "renamed setting"
    );
    assert!(!page.body.contains("接受技能提案"));
    let ts = w.h.store.tenant(w.ws);
    for (value, want) in [("0", false), ("1", true)] {
        let mut fields = vec![
            ("section", "tools"),
            ("network", "none"),
            ("schedule_tools", "0"),
            ("schedule_tools", "1"),
            ("chat_skill_edits", "0"),
        ];
        if value == "1" {
            fields.push(("chat_skill_edits", "1"));
        }
        let resp = w
            .admin
            .post(
                &format!("/console/w/{}/agents/writer", w.ws),
                &page.csrf(),
                &fields,
            )
            .await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
        assert_eq!(
            ts.chat_skill_edits_enabled(w.key).await.unwrap(),
            Some(want)
        );
    }
}

// ---- 刪除 Agent ----

#[tokio::test]
async fn deleting_the_agent_drops_its_skills_and_history() {
    let mut w = setup().await;
    let id = w.create(&line_admin(), "temp", "t").await;
    w.update(&console_owner(), id, "temp", "t2").await;
    let page = w
        .owner
        .get(&format!("/console/w/{}/agents/writer/advanced", w.ws))
        .await;
    let csrf = page.csrf();
    // Try the agent delete form(s) used by the console.
    let mut deleted = false;
    for (path, fields) in [
        (
            format!("/console/w/{}/agents/writer/delete", w.ws),
            vec![("confirm", "writer")],
        ),
        (
            format!("/console/w/{}/agents/writer/delete", w.ws),
            vec![("slug", "writer")],
        ),
    ] {
        let r = w.owner.post(&path, &csrf, &fields).await;
        if r.status == StatusCode::SEE_OTHER && w.h.agent(w.ws, "writer").is_none() {
            deleted = true;
            break;
        }
    }
    assert!(deleted, "agent deleted through the console");
    assert!(w.revs(id).await.is_empty());
    assert!(
        w.h.store
            .tenant(w.ws)
            .skills(w.key)
            .await
            .unwrap()
            .is_empty()
    );
}
