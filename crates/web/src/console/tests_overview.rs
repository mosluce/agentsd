//! console-visual-redesign tasks 5.1–5.4 and 6.1–6.2: the overview's
//! status strip, pending proposals (approve from the overview), upcoming
//! schedules, and the agent list's filter and fix links.

use agents_core::{AgentKey, TenantId};
use agents_scheduler::{Actor, ScheduleChange, ScheduleDelivery, ScheduleDraftInput};
use agents_store::{NewSchedule, ProposalOrigin, ProposalStatus, ScheduleProposal};
use chrono::TimeZone;

use super::*;

const CHANNEL: &str = "1210000000000000001";
const REQUESTER: &str = "100000000000000009";

/// Creates an agent straight in the directory.
async fn agent(h: &Harness, ws: TenantId, slug: &str, name: &str, model: &str, disabled: bool) {
    h.directory
        .create(
            ws,
            agents_store::AgentDefinition {
                slug: agents_core::AgentId::new(slug).unwrap(),
                name: name.into(),
                model: model.into(),
                effort: Default::default(),
                network: Default::default(),
                instructions: String::new(),
                connectors: vec![],
                resources: None,
                disabled,
            },
        )
        .await
        .unwrap();
}

fn key(h: &Harness, ws: TenantId, slug: &str) -> AgentKey {
    h.agent(ws, slug).unwrap().key
}

/// A proposal by an agent run of `slug` (bound to [`CHANNEL`] first).
async fn propose(h: &Harness, ws: TenantId, slug: &str, prompt: &str) -> ScheduleProposal {
    let spec = h.agent(ws, slug).unwrap();
    // Binding twice is fine for the tests' purposes; ignore "already bound".
    let _ = h
        .store
        .tenant(ws)
        .bind_channel("discord", CHANNEL, spec.key, OWNER)
        .await;
    h.scheduler
        .service(ws)
        .propose(
            &spec.id,
            &Actor::Agent {
                run_id: "run-1".into(),
                requester: REQUESTER.into(),
            },
            ScheduleChange::Create(ScheduleDraftInput {
                cron: "30 8 * * 1".into(),
                timezone: "Asia/Taipei".into(),
                prompt: prompt.into(),
                delivery: ScheduleDelivery::channel("discord", CHANNEL),
            }),
            ProposalOrigin {
                guild_id: Some("g1".into()),
                channel_id: Some(CHANNEL.into()),
                thread_id: Some("t1".into()),
                channel_kind: None,
            },
        )
        .await
        .unwrap()
}

/// The HTML of the element starting at `marker` up to the next `</section>`.
fn section<'a>(body: &'a str, marker: &str) -> &'a str {
    let start = body.find(marker).unwrap_or_else(|| panic!("no {marker}"));
    let end = body[start..].find("</section>").unwrap() + start;
    &body[start..end]
}

// ----- overview -----------------------------------------------------------------

/// Spec "一切正常時的總覽": connected bot, usable models, no proposals.
#[tokio::test]
async fn overview_when_everything_is_fine() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let token = bot_token("k9Qx");
    h.discord_bot(&token, "130192837465019283", "acme-helper", true);
    let csrf = b.get(&format!("/console/w/{ws}/bot")).await.csrf();
    let resp = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    h.set_live(ws, BotConnectionState::Connected, &[]);
    agent(&h, ws, "writer", "Writer", "claude-sonnet-5-5", false).await;
    agent(&h, ws, "old", "Old helper", "claude-sonnet-5-5", true).await;

    let page = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(page.status, StatusCode::OK);
    let strip = &page.body[page.body.find("id=\"status-strip\"").unwrap()..];
    assert!(strip.contains("status status--ok"));
    assert!(has(strip, &tr.t("bot-status-connected")));
    assert!(strip.contains("acme-helper"));
    assert!(strip.contains(">1 <small>"));
    assert!(has(strip, &tr.n("overview-strip-disabled", "count", 1)));
    assert!(!has(strip, &tr.n("overview-strip-key-invalid", "count", 1)));
    assert!(has(strip, &tr.n("usage-quota-percent", "percent", 0)));
    assert!(strip.contains(&format!("href=\"/console/w/{ws}/agents\"")));
    assert!(!page.body.contains("id=\"pending-proposals\""));
    // Recently updated agents with their state.
    let recent = section(&page.body, "id=\"recent-h\"");
    assert!(recent.contains("/agents/writer\""));
    assert!(recent.contains("status status--idle"));
}

/// Spec "模型不可用的 Agent 計入摘要": an agent whose saved model the
/// workspace cannot choose runs on the platform model and is not counted.
#[tokio::test]
async fn agent_on_the_platform_model_is_not_counted_as_needing_attention() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    agent(&h, ws, "writer", "Writer", "claude-sonnet-5-5", false).await;
    agent(&h, ws, "billing", "Billing", "gpt-6.1-sol", false).await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    let strip = &page.body[page.body.find("id=\"status-strip\"").unwrap()..];
    assert!(!has(strip, &tr.n("overview-strip-key-invalid", "count", 1)));
    let recent = section(&page.body, "id=\"recent-h\"");
    assert!(!recent.contains("status status--bad"));
}

/// Spec "Key 失效的 Agent 計入摘要".
#[tokio::test]
async fn invalid_key_agent_is_counted_and_links_to_the_attention_filter() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    h.add_key(ws, agents_store::KeyProvider::OpenAi, true).await;
    agent(&h, ws, "writer", "Writer", "claude-sonnet-5-5", false).await;
    agent(&h, ws, "billing", "Billing", "gpt-6.1-sol", false).await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    let strip = &page.body[page.body.find("id=\"status-strip\"").unwrap()..];
    assert!(has(strip, &tr.n("overview-strip-key-invalid", "count", 1)));
    assert!(strip.contains(&format!("href=\"/console/w/{ws}/agents?filter=attention\"")));
    let recent = section(&page.body, "id=\"recent-h\"");
    assert!(recent.contains("status status--bad"));
}

/// 5.1: the overview lists each pending proposal with requester, agent and
/// expiry, with a view link and an approve form that returns here.
#[tokio::test]
async fn overview_lists_pending_proposals() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    agent(&h, ws, "writer", "Weekly notes", "claude-sonnet-5-5", false).await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(!page.body.contains("id=\"pending-proposals\""));

    let p = propose(&h, ws, "writer", "Every Monday, list the meetings").await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    let list = section(&page.body, "id=\"pending-proposals\"");
    assert!(has(list, &tr.n("overview-proposals-pending", "count", 1)));
    assert!(has(
        list,
        &tr.t2(
            "overview-proposal-title",
            "agent",
            "Weekly notes",
            "kind",
            tr.t("proposals-kind-create")
        )
    ));
    assert!(has(list, "Every Monday, list the meetings"));
    // Unknown requesters are shown by id; the expiry is 24 hours later.
    assert!(has(
        list,
        &tr.t2(
            "overview-proposal-meta",
            "name",
            REQUESTER,
            "date",
            "2026-11-11 09:00 UTC"
        )
    ));
    assert!(list.contains(&format!(
        "/console/w/{ws}/agents/writer/schedules#proposals\""
    )));
    assert!(list.contains(&format!(
        "action=\"/console/w/{ws}/agents/writer/proposals/{}/approve\"",
        p.id
    )));
    assert!(list.contains("name=\"return\" value=\"overview\""));
    // No reject on the overview (design D5).
    assert!(!list.contains("/reject\""));
}

/// 5.4 / spec "從總覽核准".
#[tokio::test]
async fn approving_from_the_overview_returns_to_the_overview() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    agent(&h, ws, "writer", "Writer", "claude-sonnet-5-5", false).await;
    let p = propose(&h, ws, "writer", "Plan the week").await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents/writer/proposals/{}/approve", p.id),
            &page.csrf(),
            &[("return", "overview")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), format!("/console/w/{ws}"));
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(has(&page.body, &tr.t("proposals-flash-approved")));
    assert!(!page.body.contains("id=\"pending-proposals\""));
    let stored = h.scheduler.service(ws).proposal(p.id).await.unwrap();
    assert_eq!(stored.status, ProposalStatus::Approved);
    assert_eq!(
        h.store
            .tenant(ws)
            .list_schedules(key(&h, ws, "writer"))
            .await
            .unwrap()
            .len(),
        1
    );
}

/// 5.4: any other `return` value (or none) keeps going to the agent page;
/// it is never used as a URL.
#[tokio::test]
async fn other_return_values_go_to_the_agent_page() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    agent(&h, ws, "writer", "Writer", "claude-sonnet-5-5", false).await;
    let agent_page = format!("/console/w/{ws}/agents/writer/schedules#proposals");
    for value in ["https://evil.example/", "/console/w", "Overview", ""] {
        let p = propose(&h, ws, "writer", "Plan the week").await;
        let csrf = b.get(&format!("/console/w/{ws}")).await.csrf();
        let resp = b
            .post(
                &format!("/console/w/{ws}/agents/writer/proposals/{}/reject", p.id),
                &csrf,
                &[("return", value)],
            )
            .await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{value}");
        assert_eq!(resp.location(), agent_page, "{value}");
    }
    let p = propose(&h, ws, "writer", "Plan the week").await;
    let csrf = b.get(&format!("/console/w/{ws}")).await.csrf();
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents/writer/proposals/{}/approve", p.id),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(resp.location(), agent_page);
}

/// 5.4 / spec "其他 workspace 的提案": still 404 with `return=overview`.
#[tokio::test]
async fn another_workspaces_proposal_is_not_found_from_the_overview() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let theirs = h.workspace("Other", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    agent(&h, ws, "writer", "Writer", "claude-sonnet-5-5", false).await;
    agent(
        &h,
        theirs,
        "writer",
        "Their writer",
        "claude-sonnet-5-5",
        false,
    )
    .await;
    let p = propose(&h, theirs, "writer", "Plan the week").await;
    let csrf = b.get(&format!("/console/w/{ws}")).await.csrf();
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents/writer/proposals/{}/approve", p.id),
            &csrf,
            &[("return", "overview")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    let stored = h.scheduler.service(theirs).proposal(p.id).await.unwrap();
    assert_eq!(stored.status, ProposalStatus::Pending);
    // Nor does it show on this workspace's overview.
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(!page.body.contains("id=\"pending-proposals\""));
}

fn new_schedule(at: chrono::DateTime<Utc>, timezone: &str) -> NewSchedule {
    NewSchedule {
        cron: "0 9 * * *".into(),
        timezone: timezone.into(),
        prompt: "Summarize".into(),
        channel_kind: "discord".into(),
        channel_key: CHANNEL.into(),
        next_run_at: at,
        created_by: OWNER.into(),
    }
}

/// Specs "接下來的排程排除暫停與停用" and "其他租戶的排程不出現".
#[tokio::test]
async fn upcoming_schedules_skip_paused_disabled_and_other_workspaces() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let theirs = h.workspace("Other", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    agent(&h, ws, "writer", "Writer", "claude-sonnet-5-5", false).await;
    agent(&h, ws, "digest", "Digest", "claude-sonnet-5-5", false).await;
    agent(&h, ws, "old", "Old helper", "claude-sonnet-5-5", true).await;
    agent(&h, theirs, "spy", "Spy", "claude-sonnet-5-5", false).await;
    let ts = h.store.tenant(ws);
    let at = |hour: u32| Utc.with_ymd_and_hms(2026, 11, 11, hour, 0, 0).unwrap();

    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(has(
        section(&page.body, "id=\"upcoming\""),
        &tr.t("overview-upcoming-none")
    ));

    // Six unpaused schedules of enabled agents, 01:00 … 06:00 UTC.
    for hour in 1..=6 {
        let slug = if hour % 2 == 0 { "digest" } else { "writer" };
        ts.create_schedule(key(&h, ws, slug), new_schedule(at(hour), "UTC"))
            .await
            .unwrap();
    }
    // Sooner, but paused / of a disabled agent / of another workspace.
    let paused = ts
        .create_schedule(key(&h, ws, "writer"), new_schedule(at(0), "UTC"))
        .await
        .unwrap();
    ts.set_schedule_paused(key(&h, ws, "writer"), paused.id, true)
        .await
        .unwrap();
    ts.create_schedule(
        key(&h, ws, "old"),
        new_schedule(Utc.with_ymd_and_hms(2026, 11, 10, 23, 0, 0).unwrap(), "UTC"),
    )
    .await
    .unwrap();
    h.store
        .tenant(theirs)
        .create_schedule(
            key(&h, theirs, "spy"),
            new_schedule(Utc.with_ymd_and_hms(2026, 11, 10, 22, 0, 0).unwrap(), "UTC"),
        )
        .await
        .unwrap();

    let page = b.get(&format!("/console/w/{ws}")).await;
    let upcoming = section(&page.body, "id=\"upcoming\"");
    assert_eq!(upcoming.matches("<li>").count(), 5, "{upcoming}");
    let times: Vec<usize> = (1..=5)
        .map(|hour| {
            upcoming
                .find(&format!("2026-11-11 0{hour}:00"))
                .unwrap_or_else(|| panic!("{hour}:00 missing"))
        })
        .collect();
    assert!(times.windows(2).all(|w| w[0] < w[1]), "sorted by next run");
    for absent in [
        "2026-11-11 06:00",
        "2026-11-11 00:00",
        "2026-11-10 23:00",
        "2026-11-10 22:00",
    ] {
        assert!(!upcoming.contains(absent), "{absent}");
    }
    assert!(!upcoming.contains("Old helper"));
    assert!(!upcoming.contains("Spy"));
    assert!(upcoming.contains(&format!("/console/w/{ws}/agents/digest/schedules\"")));
    assert!(has(
        upcoming,
        &tr.t1("schedules-delivery-channel", "channel", CHANNEL)
    ));
}

/// Upcoming runs are shown in the schedule's own time zone.
#[tokio::test]
async fn upcoming_schedules_use_the_schedules_time_zone() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    agent(&h, ws, "writer", "Writer", "claude-sonnet-5-5", false).await;
    h.store
        .tenant(ws)
        .create_schedule(
            key(&h, ws, "writer"),
            new_schedule(
                Utc.with_ymd_and_hms(2026, 11, 11, 1, 0, 0).unwrap(),
                "Asia/Taipei",
            ),
        )
        .await
        .unwrap();
    let page = b.get(&format!("/console/w/{ws}")).await;
    let upcoming = section(&page.body, "id=\"upcoming\"");
    assert!(upcoming.contains("2026-11-11 09:00"), "{upcoming}");
    assert!(upcoming.contains("Asia/Taipei"));
}

// ----- agent list ---------------------------------------------------------------

/// 3 fine agents, one running with an invalid workspace key, one disabled.
async fn five_agents(h: &Harness, ws: TenantId) {
    // Billing runs with the workspace's OpenAI key, which was rejected.
    h.add_key(ws, agents_store::KeyProvider::OpenAi, true).await;
    agent(h, ws, "alpha", "Alpha", "claude-sonnet-5-5", false).await;
    agent(h, ws, "beta", "Beta", "claude-opus-5-5", false).await;
    agent(h, ws, "gamma", "Gamma", "claude-sonnet-5-5", false).await;
    agent(h, ws, "billing", "Billing", "gpt-6.1-sol", false).await;
    agent(h, ws, "legacy", "Legacy", "claude-sonnet-5-5", true).await;
}

fn shows(body: &str, slug: &str) -> bool {
    body.contains(&format!("/agents/{slug}/disable\""))
        || body.contains(&format!("/agents/{slug}/enable\""))
}

/// Spec "只看需要處理的 Agent".
#[tokio::test]
async fn attention_filter_shows_only_invalid_key_agents() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    five_agents(&h, ws).await;
    let page = b
        .get(&format!("/console/w/{ws}/agents?filter=attention"))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(shows(&page.body, "billing"));
    for slug in ["alpha", "beta", "gamma", "legacy"] {
        assert!(!shows(&page.body, slug), "{slug}");
    }
    for (label, n) in [
        ("All", 5),
        ("Active", 4),
        ("Needs attention", 1),
        ("Disabled", 1),
    ] {
        assert!(
            page.body
                .contains(&format!(">{label} <span class=\"n\">{n}</span></a>")),
            "{label} {n}"
        );
    }
    assert!(page.body.contains(&format!(
        "<a href=\"/console/w/{ws}/agents?filter=attention\" aria-current=\"true\">"
    )));
    assert_eq!(filter_bar(&page.body).matches("aria-current").count(), 1);

    let page = b
        .get(&format!("/console/w/{ws}/agents?filter=disabled"))
        .await;
    assert!(shows(&page.body, "legacy"));
    assert!(page.body.contains("class=\"is-off\""));
    assert!(!shows(&page.body, "alpha"));
    let page = b
        .get(&format!("/console/w/{ws}/agents?filter=active"))
        .await;
    for slug in ["alpha", "beta", "gamma", "billing"] {
        assert!(shows(&page.body, slug), "{slug}");
    }
    assert!(!shows(&page.body, "legacy"));
}

/// The filter bar's HTML.
fn filter_bar(body: &str) -> &str {
    let start = body.find("class=\"seg\"").unwrap();
    let end = body[start..].find("</nav>").unwrap() + start;
    &body[start..end]
}

/// Spec "無法辨識的篩選值".
#[tokio::test]
async fn unknown_filter_values_show_everything() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    five_agents(&h, ws).await;
    for q in [
        "?filter=bogus",
        "?filter=",
        "?filter=%ZZ",
        "?filter=a&filter=b",
        "",
    ] {
        let page = b.get(&format!("/console/w/{ws}/agents{q}")).await;
        assert_eq!(page.status, StatusCode::OK, "{q}");
        for slug in ["alpha", "beta", "gamma", "billing", "legacy"] {
            assert!(shows(&page.body, slug), "{q} {slug}");
        }
        assert!(
            page.body.contains(&format!(
                "<a href=\"/console/w/{ws}/agents\" aria-current=\"true\">"
            )),
            "{q}"
        );
    }
}

/// A filter without matches says so and links back to all agents.
#[tokio::test]
async fn empty_filter_result_offers_all_agents() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    agent(&h, ws, "alpha", "Alpha", "claude-sonnet-5-5", false).await;
    let page = b
        .get(&format!("/console/w/{ws}/agents?filter=disabled"))
        .await;
    assert!(page.body.contains("id=\"filter-empty\""));
    assert!(has(&page.body, &tr.t("agents-filter-empty")));
    assert!(!has(&page.body, &tr.t("agents-empty-title")));
    // An empty workspace still gets the first-agent prompt.
    let empty = h.workspace("Empty", OWNER).await;
    let page = b
        .get(&format!("/console/w/{empty}/agents?filter=disabled"))
        .await;
    assert!(has(&page.body, &tr.t("agents-empty-title")));
}

/// Spec "修正連結": an agent running with an invalid workspace key links to
/// the settings to replace it; a model the workspace cannot choose just runs
/// on the platform model, with nothing to fix.
#[tokio::test]
async fn invalid_key_agents_link_to_replace_the_key() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    h.add_key(ws, agents_store::KeyProvider::OpenAi, true).await;
    agent(&h, ws, "billing", "Billing", "gpt-6.1-sol", false).await;
    agent(&h, ws, "old", "Translator", "claude-haiku-4-5", false).await;
    agent(&h, ws, "alpha", "Alpha", "claude-sonnet-5-5", false).await;
    agent(&h, ws, "parked", "Parked", "gpt-6.1-sol", true).await;
    let page = b.get(&format!("/console/w/{ws}/agents")).await;
    let fix = |href: &str, label: &str| format!("<a class=\"fix\" href=\"{href}\">{}", esc(label));
    assert!(page.body.contains(&fix(
        &format!("/console/w/{ws}/settings#model-keys"),
        &tr.t1("agents-fix-replace-key", "provider", "OpenAI")
    )));
    // Only the enabled agent with the invalid key gets a fix.
    assert_eq!(page.body.matches("class=\"fix\"").count(), 1);
    assert_eq!(page.body.matches("status status--bad").count(), 1);
    assert!(page.body.contains("status status--idle"));
    assert!(page.body.contains("status status--ok"));
}

/// New copy exists in every language (the overview and the list render).
#[tokio::test]
async fn overview_and_list_render_in_every_language() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    agent(&h, ws, "billing", "Billing", "gpt-6.1-sol", false).await;
    for (lang, code) in [
        (Lang::En, "en"),
        (Lang::ZhHant, "zh-Hant"),
        (Lang::Ja, "ja"),
    ] {
        let mut b = h.signed_in(OWNER, "Mei").await;
        b.accept_language = Some(code.into());
        let tr = Tr::new(lang);
        let page = b.get(&format!("/console/w/{ws}")).await;
        assert!(has(&page.body, &tr.t("overview-upcoming-title")), "{code}");
        let page = b.get(&format!("/console/w/{ws}/agents")).await;
        assert!(has(&page.body, &tr.t("agents-filter-attention")), "{code}");
    }
}
