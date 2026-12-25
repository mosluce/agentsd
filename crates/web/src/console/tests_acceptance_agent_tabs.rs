//! Acceptance (console-visual-redesign): black-box tests for the spec
//! requirements "Agent 頁分頁" and "精簡的建立 Agent", using only the URLs
//! and form fields named in design.md D10 / D11:
//! tab URLs `…/agents/{agent}`, `/tools`, `/schedules`, `/advanced`; the
//! hidden `section=settings|tools|advanced` field on `POST …/agents/{agent}`;
//! creation via `POST …/agents` with only name / slug / model / instructions.

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentSpec, TenantId};
use agents_scheduler::{Actor, ScheduleChange, ScheduleDelivery, ScheduleDraftInput};
use agents_store::{ProposalOrigin, ProposalStatus, ScheduleProposal};

use super::*;

const CHAN: &str = "1310000000000000042";
const ASKER: &str = "100000000000000042";

fn custom_limits() -> ResourceLimits {
    ResourceLimits {
        cpus: 1.5,
        memory_mb: 1024,
        pids: 256,
    }
}

/// An agent with non-default values in every tab.
async fn seed_agent(h: &Harness, ws: TenantId, slug: &str, name: &str, network: NetworkMode) {
    h.directory
        .create(
            ws,
            agents_store::AgentDefinition {
                slug: agents_core::AgentId::new(slug).unwrap(),
                name: name.into(),
                model: "claude-sonnet-5-5".into(),
                effort: Effort::High,
                network,
                instructions: "Keep it short.".into(),
                connectors: vec!["gdrive".into()],
                resources: Some(custom_limits()),
                disabled: false,
            },
        )
        .await
        .unwrap();
}

async fn schedule_tools(h: &Harness, ws: TenantId, slug: &str) -> Option<bool> {
    let key = h.agent(ws, slug).unwrap().key;
    h.store
        .tenant(ws)
        .schedule_tools_enabled(key)
        .await
        .unwrap()
}

/// Settings-tab fields of a spec.
fn settings_of(s: &AgentSpec) -> (String, String, String, Effort, String) {
    (
        s.name.clone(),
        s.id.to_string(),
        s.model.clone(),
        s.effort,
        s.instructions.clone(),
    )
}

/// Tools-tab fields (schedule tools come from the store separately).
fn tools_of(s: &AgentSpec) -> (NetworkMode, Vec<String>) {
    (s.network, s.connectors.clone())
}

fn agent_url(ws: TenantId, slug: &str) -> String {
    format!("/console/w/{ws}/agents/{slug}")
}

/// The `href` of the tab link marked `aria-current="page"` inside the tab
/// navigation, and how many links that navigation has.
fn current_tab(body: &str) -> (Option<String>, usize) {
    let Some(start) = body.find("class=\"tabs\"") else {
        return (None, 0);
    };
    let rest = &body[start..];
    let end = rest.find("</nav>").unwrap_or(rest.len());
    let nav = &rest[..end];
    let links = nav.matches("<a ").count();
    let mut current = None;
    for chunk in nav.split("<a ").skip(1) {
        let tag = &chunk[..chunk.find('>').unwrap_or(chunk.len())];
        if tag.contains("aria-current=\"page\"")
            && let Some(i) = tag.find("href=\"")
        {
            let h = &tag[i + 6..];
            current = Some(h[..h.find('"').unwrap()].to_owned());
        }
    }
    (current, links)
}

fn path_of(location: &str) -> &str {
    location
        .split('#')
        .next()
        .unwrap()
        .split('?')
        .next()
        .unwrap()
}

async fn make_proposal(h: &Harness, ws: TenantId, slug: &str, prompt: &str) -> ScheduleProposal {
    let spec = h.agent(ws, slug).unwrap();
    let _ = h
        .store
        .tenant(ws)
        .bind_channel("discord", CHAN, spec.key, OWNER)
        .await;
    h.scheduler
        .service(ws)
        .propose(
            &spec.id,
            &Actor::Agent {
                run_id: "run-tabs".into(),
                requester: ASKER.into(),
            },
            ScheduleChange::Create(ScheduleDraftInput {
                cron: "30 8 * * 1".into(),
                timezone: "UTC".into(),
                prompt: prompt.into(),
                delivery: ScheduleDelivery::channel("discord", CHAN),
            }),
            ProposalOrigin {
                guild_id: Some("g-tabs".into()),
                channel_id: Some(CHAN.into()),
                thread_id: Some("thread-tabs".into()),
                channel_kind: None,
            },
        )
        .await
        .unwrap()
}

// ----- Requirement: Agent 頁分頁 --------------------------------------------------

/// Scenario "儲存工具分頁不影響設定".
#[tokio::test]
async fn acc_tabs_saving_tools_keeps_settings() {
    let h = Harness::new().await;
    let ws = h.workspace("Tabs Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    seed_agent(&h, ws, "helper", "Helper", NetworkMode::None).await;
    let before = h.agent(ws, "helper").unwrap();

    let url = agent_url(ws, "helper");
    let page = b.get(&format!("{url}/tools")).await;
    assert_eq!(page.status, StatusCode::OK);
    let resp = b
        .post(
            &url,
            &page.csrf(),
            &[
                ("section", "tools"),
                ("network", "egress"),
                ("connectors", "gdrive"),
                ("schedule_tools", "0"),
                ("schedule_tools", "1"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(path_of(resp.location()), format!("{url}/tools"));

    let after = h.agent(ws, "helper").unwrap();
    assert_eq!(after.network, NetworkMode::Egress, "network updated");
    assert_eq!(after.connectors, vec!["gdrive".to_owned()]);
    assert_eq!(schedule_tools(&h, ws, "helper").await, Some(true));
    assert_eq!(settings_of(&after), settings_of(&before), "settings kept");
    assert_eq!(after.resources, custom_limits(), "resources kept");
    assert_eq!(after.key, before.key);

    let back = b.get(resp.location()).await;
    assert_eq!(back.status, StatusCode::OK);
    assert!(has(&back.body, &tr.t("agents-flash-saved")), "saved flash");
    assert_eq!(current_tab(&back.body).0, Some(format!("{url}/tools")));
}

/// Scenario "分頁驗證錯誤".
#[tokio::test]
async fn acc_tabs_advanced_validation_error() {
    let h = Harness::new().await;
    let ws = h.workspace("Tabs Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    seed_agent(&h, ws, "helper", "Helper", NetworkMode::None).await;
    let before = h.agent(ws, "helper").unwrap();
    let tools_before = schedule_tools(&h, ws, "helper").await;

    let url = agent_url(ws, "helper");
    let page = b.get(&format!("{url}/advanced")).await;
    assert_eq!(page.status, StatusCode::OK);
    // The platform maximum in the harness is 2 CPUs.
    let resp = b
        .post(
            &url,
            &page.csrf(),
            &[
                ("section", "advanced"),
                ("cpus", "8"),
                ("memory_mb", "1024"),
                ("pids", "256"),
            ],
        )
        .await;
    assert_eq!(
        resp.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        resp.body
    );
    assert_eq!(
        current_tab(&resp.body).0,
        Some(format!("{url}/advanced")),
        "advanced tab shown"
    );
    assert!(resp.body.contains("name=\"cpus\""), "advanced fields shown");
    assert!(resp.body.contains("can be at most"), "field error shown");
    assert!(
        resp.body.contains("name=\"section\" value=\"advanced\""),
        "advanced form"
    );

    let after = h.agent(ws, "helper").unwrap();
    assert_eq!(after.resources, custom_limits(), "agent not modified");
    assert_eq!(settings_of(&after), settings_of(&before));
    assert_eq!(tools_of(&after), tools_of(&before));
    assert_eq!(schedule_tools(&h, ws, "helper").await, tools_before);
}

/// Scenario "核准提案後回到排程分頁".
#[tokio::test]
async fn acc_tabs_approve_returns_to_schedules_tab() {
    let h = Harness::new().await;
    let ws = h.workspace("Tabs Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    seed_agent(&h, ws, "scribe", "Scribe", NetworkMode::None).await;
    let p = make_proposal(&h, ws, "scribe", "Monday planning reminder").await;

    let url = agent_url(ws, "scribe");
    let page = b.get(&format!("{url}/schedules")).await;
    assert_eq!(page.status, StatusCode::OK);
    let approve = format!("{url}/proposals/{}/approve", p.id);
    assert!(
        page.body.contains(&format!("action=\"{approve}\"")),
        "approve form on the schedules tab"
    );
    let resp = b.post(&approve, &page.csrf(), &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(path_of(resp.location()), format!("{url}/schedules"));

    let stored = h.scheduler.service(ws).proposal(p.id).await.unwrap();
    assert_eq!(stored.status, ProposalStatus::Approved, "took effect");
    let key = h.agent(ws, "scribe").unwrap().key;
    assert_eq!(
        h.store.tenant(ws).list_schedules(key).await.unwrap().len(),
        1
    );

    let back = b.get(resp.location()).await;
    assert_eq!(back.status, StatusCode::OK);
    assert!(
        has(&back.body, &tr.t("proposals-flash-approved")),
        "confirmation flash"
    );
    assert_eq!(current_tab(&back.body).0, Some(format!("{url}/schedules")));
}

/// Scenario "其他租戶的 Agent 分頁".
#[tokio::test]
async fn acc_tabs_other_tenant_is_not_found() {
    let h = Harness::new().await;
    let mine = h.workspace("Mine", OWNER).await;
    let theirs = h.workspace("Theirs", OTHER).await;
    seed_agent(&h, theirs, "secret", "Secret Agent", NetworkMode::None).await;
    let before = h.agent(theirs, "secret").unwrap();
    let tools_before = schedule_tools(&h, theirs, "secret").await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{mine}/agents")).await.csrf();

    for ws in [mine, theirs] {
        let url = agent_url(ws, "secret");
        for tab in ["", "/tools", "/schedules", "/advanced"] {
            let resp = b.get(&format!("{url}{tab}")).await;
            assert_eq!(resp.status, StatusCode::NOT_FOUND, "GET {ws}{tab}");
            assert!(!resp.body.contains("Secret Agent"));
        }
        let posts: [Vec<(&str, &str)>; 3] = [
            vec![
                ("section", "settings"),
                ("name", "Stolen"),
                ("slug", "secret"),
                ("model", "claude-opus-5-5"),
                ("effort", "low"),
                ("instructions", "pwned"),
            ],
            vec![
                ("section", "tools"),
                ("network", "egress"),
                ("schedule_tools", "0"),
            ],
            vec![
                ("section", "advanced"),
                ("cpus", "0.5"),
                ("memory_mb", "256"),
                ("pids", "64"),
            ],
        ];
        for fields in posts {
            let resp = b.post(&url, &csrf, &fields).await;
            assert_eq!(
                resp.status,
                StatusCode::NOT_FOUND,
                "POST {ws} {:?}",
                fields[0]
            );
        }
    }

    let after = h.agent(theirs, "secret").unwrap();
    assert_eq!(settings_of(&after), settings_of(&before));
    assert_eq!(tools_of(&after), tools_of(&before));
    assert_eq!(after.resources, custom_limits());
    assert_eq!(schedule_tools(&h, theirs, "secret").await, tools_before);
}

/// Saving the settings tab leaves network, connectors, schedule tools and
/// resources unchanged.
#[tokio::test]
async fn acc_tabs_saving_settings_keeps_other_tabs() {
    let h = Harness::new().await;
    let ws = h.workspace("Tabs Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    // With an Anthropic key the member chooses the model and effort.
    h.add_key(ws, agents_store::KeyProvider::Anthropic, false)
        .await;
    seed_agent(&h, ws, "helper", "Helper", NetworkMode::Egress).await;
    let key = h.agent(ws, "helper").unwrap().key;
    // Non-default schedule tools, so "missing checkbox" would show.
    assert!(
        h.store
            .tenant(ws)
            .set_schedule_tools_enabled(key, false)
            .await
            .unwrap()
    );

    let url = agent_url(ws, "helper");
    let page = b.get(&url).await;
    assert_eq!(page.status, StatusCode::OK);
    let resp = b
        .post(
            &url,
            &page.csrf(),
            &[
                ("section", "settings"),
                ("name", "Helper Two"),
                ("slug", "helper"),
                ("model", "claude-opus-5-5"),
                ("effort", "low"),
                ("instructions", "New words."),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(path_of(resp.location()), url);

    let after = h.agent(ws, "helper").unwrap();
    assert_eq!(after.name, "Helper Two");
    assert_eq!(after.model, "claude-opus-5-5");
    assert_eq!(after.effort, Effort::Low);
    assert_eq!(after.instructions, "New words.");
    assert_eq!(after.network, NetworkMode::Egress, "network kept");
    assert_eq!(
        after.connectors,
        vec!["gdrive".to_owned()],
        "connectors kept"
    );
    assert_eq!(after.resources, custom_limits(), "resources kept");
    assert_eq!(schedule_tools(&h, ws, "helper").await, Some(false));

    let back = b.get(resp.location()).await;
    assert!(has(&back.body, &tr.t("agents-flash-saved")));
    assert_eq!(current_tab(&back.body).0, Some(url));
}

/// Saving the settings tab only changes settings fields, even if fields of
/// other tabs are sent along.
#[tokio::test]
async fn acc_tabs_settings_save_ignores_other_tab_fields() {
    let h = Harness::new().await;
    let ws = h.workspace("Tabs Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    seed_agent(&h, ws, "helper", "Helper", NetworkMode::Egress).await;
    let url = agent_url(ws, "helper");
    let page = b.get(&url).await;
    let resp = b
        .post(
            &url,
            &page.csrf(),
            &[
                ("section", "settings"),
                ("name", "Helper"),
                ("slug", "helper"),
                ("model", "claude-sonnet-5-5"),
                ("effort", "high"),
                ("instructions", "Keep it short."),
                ("network", "none"),
                ("schedule_tools", "0"),
                ("cpus", "0.5"),
                ("memory_mb", "256"),
                ("pids", "64"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let after = h.agent(ws, "helper").unwrap();
    assert_eq!(after.network, NetworkMode::Egress);
    assert_eq!(after.connectors, vec!["gdrive".to_owned()]);
    assert_eq!(after.resources, custom_limits());
    assert_eq!(schedule_tools(&h, ws, "helper").await, Some(true));
}

/// Saving the advanced tab leaves settings and tools fields unchanged.
#[tokio::test]
async fn acc_tabs_saving_advanced_keeps_settings_and_tools() {
    let h = Harness::new().await;
    let ws = h.workspace("Tabs Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    seed_agent(&h, ws, "helper", "Helper", NetworkMode::Egress).await;
    let key = h.agent(ws, "helper").unwrap().key;
    h.store
        .tenant(ws)
        .set_schedule_tools_enabled(key, false)
        .await
        .unwrap();
    let before = h.agent(ws, "helper").unwrap();

    let url = agent_url(ws, "helper");
    let page = b.get(&format!("{url}/advanced")).await;
    assert_eq!(page.status, StatusCode::OK);
    let resp = b
        .post(
            &url,
            &page.csrf(),
            &[
                ("section", "advanced"),
                ("cpus", "0.5"),
                ("memory_mb", "512"),
                ("pids", "128"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(path_of(resp.location()), format!("{url}/advanced"));

    let after = h.agent(ws, "helper").unwrap();
    assert_eq!(
        after.resources,
        ResourceLimits {
            cpus: 0.5,
            memory_mb: 512,
            pids: 128
        }
    );
    assert_eq!(settings_of(&after), settings_of(&before), "settings kept");
    assert_eq!(tools_of(&after), tools_of(&before), "tools kept");
    assert_eq!(schedule_tools(&h, ws, "helper").await, Some(false));

    let back = b.get(resp.location()).await;
    assert!(has(&back.body, &tr.t("agents-flash-saved")));
    assert_eq!(current_tab(&back.body).0, Some(format!("{url}/advanced")));
}

/// All five tab URLs render, each with its own tab marked current, and
/// with the tab's own form section.
#[tokio::test]
async fn acc_tabs_each_url_marks_its_tab() {
    let h = Harness::new().await;
    let ws = h.workspace("Tabs Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    seed_agent(&h, ws, "helper", "Helper", NetworkMode::None).await;
    let url = agent_url(ws, "helper");
    for (suffix, label, section) in [
        ("", "agents-tab-settings", Some("settings")),
        ("/tools", "agents-tab-tools", Some("tools")),
        ("/google", "agents-tab-google", None),
        ("/schedules", "agents-tab-schedules", None),
        ("/skills", "agents-tab-skills", None),
        ("/advanced", "agents-tab-advanced", Some("advanced")),
    ] {
        let page_url = format!("{url}{suffix}");
        let page = b.get(&page_url).await;
        assert_eq!(page.status, StatusCode::OK, "{page_url}");
        let (current, links) = current_tab(&page.body);
        assert_eq!(current.as_deref(), Some(page_url.as_str()), "{page_url}");
        // Six tabs since agent-skills added "Skills".
        assert_eq!(links, 6, "six tabs on {page_url}");
        for other in [
            "",
            "/tools",
            "/google",
            "/schedules",
            "/skills",
            "/advanced",
        ] {
            assert!(
                page.body.contains(&format!("href=\"{url}{other}\"")),
                "link to tab {other} on {page_url}"
            );
        }
        assert!(has(&page.body, &tr.t(label)));
        // Fixed header: name and model on every tab.
        assert!(page.body.contains("Helper"));
        assert!(page.body.contains("claude-sonnet-5-5"));
        if let Some(s) = section {
            assert!(
                page.body
                    .contains(&format!("name=\"section\" value=\"{s}\"")),
                "{s} form on {page_url}"
            );
        }
        // Tabs are plain links and forms; the only script is the optional
        // search dialog (console-search).
        assert_only_search_script(&page.body);
    }
}

// ----- Requirement: 精簡的建立 Agent ----------------------------------------------

/// Scenario "以最少欄位建立".
#[tokio::test]
async fn acc_create_with_minimal_fields() {
    let h = Harness::new().await;
    let ws = h.workspace("Tabs Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);

    let form = b.get(&format!("/console/w/{ws}/agents/new")).await;
    assert_eq!(form.status, StatusCode::OK);
    for f in ["name", "slug", "model", "instructions"] {
        assert!(form.body.contains(&format!("name=\"{f}\"")), "field {f}");
    }
    for f in ["effort", "network", "connectors", "schedule_tools", "cpus"] {
        assert!(
            !form.body.contains(&format!("name=\"{f}\"")),
            "create form does not ask for {f}"
        );
    }

    let resp = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &form.csrf(),
            &[
                ("name", "Writer"),
                ("slug", "writer"),
                ("model", "claude-sonnet-5-5"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let url = agent_url(ws, "writer");
    assert_eq!(path_of(resp.location()), url, "redirect to the agent page");

    let spec = h.agent(ws, "writer").expect("created");
    assert_eq!(spec.name, "Writer");
    assert_eq!(spec.model, "claude-sonnet-5-5");
    assert_eq!(spec.effort, Effort::Medium);
    assert_eq!(spec.network, NetworkMode::None);
    assert!(spec.connectors.is_empty());
    assert_eq!(
        spec.resources,
        ResourceLimits::default(),
        "platform default"
    );
    assert_eq!(schedule_tools(&h, ws, "writer").await, Some(true));

    let page = b.get(resp.location()).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        has(
            &page.body,
            &tr.t2("agents-flash-created", "name", "Writer", "slug", "writer")
        ),
        "created flash with Discord bind hint"
    );
    assert!(page.body.contains("/agent bind agent:writer"));
}
