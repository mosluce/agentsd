//! console-visual-redesign tasks 9.1–9.5: the agent page's header and tabs
//! (one URL and one form per tab, saving only that tab's fields), the
//! schedules tab as the target of schedule and proposal actions, and the
//! short create form.

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentKey, TenantId};
use agents_scheduler::{Actor, ScheduleChange, ScheduleDelivery, ScheduleDraftInput};
use agents_store::{AgentRecord, ProposalOrigin, ProposalStatus};

use super::*;

const CHANNEL: &str = "1210000000000000001";
const REQUESTER: &str = "100000000000000009";

/// Mei (OWNER) with the workspace "Acme" and its agent `writer`, created
/// through the full (legacy) form: high effort, "Be brief.", no network,
/// Google Drive, 1.5 CPUs. The workspace has an Anthropic key, so members
/// choose the model and effort (platform-fixed-model D5); the no-key case
/// has its own tests below.
async fn setup() -> (Harness, Browser, TenantId) {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.add_key(ws, agents_store::KeyProvider::Anthropic, false)
        .await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    let mut fields = agent_fields("Writer", "writer", "claude-sonnet-5-5");
    fields.extend([("connectors", "gdrive"), ("cpus", "1.5")]);
    let resp = b
        .post(&format!("/console/w/{ws}/agents"), &csrf, &fields)
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    // Forms never set connectors (connectors-to-console); enable Drive the
    // way the Google services tab does.
    let key = h.agent(ws, "writer").unwrap().key;
    h.directory
        .enable_connector(ws, key, "gdrive")
        .await
        .unwrap();
    (h, b, ws)
}

fn agent_url(ws: TenantId, slug: &str, suffix: &str) -> String {
    format!("/console/w/{ws}/agents/{slug}{suffix}")
}

async fn stored(h: &Harness, ws: TenantId, key: AgentKey) -> AgentRecord {
    h.store
        .tenant(ws)
        .agent_record(key)
        .await
        .unwrap()
        .expect("agent exists")
}

/// The tab bar of a page.
fn tab_bar(body: &str) -> &str {
    let start = body.find("class=\"tabs\"").expect("page has the tab bar");
    let end = start + body[start..].find("</nav>").unwrap();
    &body[start..end]
}

/// The tab links marked as the current page.
fn current_tabs(body: &str) -> Vec<String> {
    tab_bar(body)
        .split("<a ")
        .skip(1)
        .filter(|a| a.contains("aria-current=\"page\""))
        .map(|a| {
            let href = a.split("href=\"").nth(1).unwrap();
            href[..href.find('"').unwrap()].to_owned()
        })
        .collect()
}

async fn propose(h: &Harness, ws: TenantId, slug: &str) -> agents_store::ScheduleProposal {
    let spec = h.agent(ws, slug).unwrap();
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
                cron: "0 9 * * *".into(),
                timezone: "Asia/Taipei".into(),
                prompt: "Plan the day".into(),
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

// ----- 9.1 header ---------------------------------------------------------------

#[tokio::test]
async fn every_tab_shares_the_agent_header() {
    let (h, _, ws) = setup().await;
    // The store stamps usage with the real clock and the header sums the
    // console clock's month, so the two must agree (the harness default
    // 2026-11-10 stopped matching once the calendar left November). Sign
    // in again afterwards: the jump expires the earlier session.
    h.clock.set(Utc::now());
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let key = h.agent(ws, "writer").unwrap().key;
    h.store
        .tenant(ws)
        .record_usage(&agents_store::UsageRecord {
            agent_key: key,
            conversation_id: None,
            run_id: agents_core::RunId::new(),
            provider: "anthropic".into(),
            model: "claude-sonnet-5-5".into(),
            input_tokens: 1_000,
            output_tokens: 100,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            cost_micros: 6_830_000,
        })
        .await
        .unwrap();
    propose(&h, ws, "writer").await;
    for suffix in ["", "/tools", "/schedules", "/advanced"] {
        let page = b.get(&agent_url(ws, "writer", suffix)).await;
        assert_eq!(page.status, StatusCode::OK, "{suffix}");
        let body = &page.body;
        assert!(body.contains("class=\"agent-head\""), "{suffix}");
        assert!(body.contains("<h1>Writer "), "{suffix}");
        assert!(has(body, &tr.t("agents-status-active")), "{suffix}");
        assert!(body.contains("claude-sonnet-5-5"), "{suffix}");
        assert!(
            has(
                body,
                &tr.t1("agents-head-effort", "level", tr.t("agents-effort-high"))
            ),
            "{suffix}"
        );
        assert!(
            has(body, &tr.t1("agents-head-cost", "amount", "$6.83")),
            "{suffix}"
        );
        assert!(
            body.contains("<code>/agent bind agent:writer</code>"),
            "{suffix}"
        );
        // The breadcrumb leads back to the list.
        assert!(
            body.contains(&format!("href=\"/console/w/{ws}/agents\"")),
            "{suffix}"
        );
        // Six tabs (the platform offers Google Drive; agent-skills added
        // "Skills"); the schedules tab counts the pending proposal.
        let bar = tab_bar(body);
        assert_eq!(bar.matches("<a ").count(), 6, "{suffix}");
        for t in [
            "",
            "/tools",
            "/google",
            "/schedules",
            "/skills",
            "/advanced",
        ] {
            assert!(
                bar.contains(&format!("href=\"{}\"", agent_url(ws, "writer", t))),
                "{suffix} links {t}"
            );
        }
        assert!(
            bar.contains(&format!(
                "aria-label=\"{}\">1</span>",
                esc(&tr.n("proposals-pending-count", "count", 1))
            )),
            "{suffix}"
        );
    }
}

#[tokio::test]
async fn header_shows_disabled_and_invalid_key() {
    let (h, mut b, ws) = setup().await;
    let tr = Tr::new(Lang::En);
    let csrf = b.get(&agent_url(ws, "writer", "")).await.csrf();
    b.post(
        &agent_url(ws, "writer", "/disable"),
        &csrf,
        &[("back", "advanced")],
    )
    .await;
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    assert!(page.body.contains("status status--idle"));
    assert!(has(&page.body, &tr.t("agents-status-disabled")));
    assert!(has(&page.body, &tr.t("agents-disabled-banner")));
    // No pending proposals: no count on the schedules tab.
    assert!(!tab_bar(&page.body).contains("class=\"count\""));

    h.add_key(ws, agents_store::KeyProvider::OpenAi, true).await;
    h.directory
        .create(
            ws,
            agents_store::AgentDefinition {
                slug: agents_core::AgentId::new("old").unwrap(),
                name: "Old".into(),
                model: "gpt-6.1-sol".into(),
                effort: Effort::default(),
                network: NetworkMode::None,
                instructions: String::new(),
                connectors: vec![],
                resources: None,
                disabled: false,
            },
        )
        .await
        .unwrap();
    let page = b.get(&agent_url(ws, "old", "/advanced")).await;
    assert!(page.body.contains("status status--bad"));
    assert!(has(&page.body, &tr.t("agents-status-key-invalid")));
}

// ----- 9.2 tabs -------------------------------------------------------------------

#[tokio::test]
async fn four_tab_urls_with_the_current_tab_marked() {
    let (_h, mut b, ws) = setup().await;
    for suffix in ["", "/tools", "/schedules", "/advanced"] {
        let page = b.get(&agent_url(ws, "writer", suffix)).await;
        assert_eq!(page.status, StatusCode::OK, "{suffix}");
        assert_eq!(
            current_tabs(&page.body),
            vec![agent_url(ws, "writer", suffix)],
            "{suffix}"
        );
    }
}

#[tokio::test]
async fn each_tab_shows_only_its_own_fields() {
    let (_h, mut b, ws) = setup().await;
    let settings = b.get(&agent_url(ws, "writer", "")).await.body;
    assert!(settings.contains("name=\"section\" value=\"settings\""));
    for field in ["name", "slug", "model", "instructions"] {
        assert!(settings.contains(&format!("name=\"{field}\"")), "{field}");
    }
    // Reasoning effort is a compact radio group.
    assert!(settings.contains("class=\"pick\""));
    assert_eq!(
        settings.matches("type=\"radio\" name=\"effort\"").count(),
        5
    );
    assert!(settings.contains("value=\"high\" checked"));
    for field in ["network", "connectors", "schedule_tools", "cpus"] {
        assert!(!settings.contains(&format!("name=\"{field}\"")), "{field}");
    }

    let tools = b.get(&agent_url(ws, "writer", "/tools")).await.body;
    assert!(tools.contains("name=\"section\" value=\"tools\""));
    assert!(tools.contains("name=\"network\" value=\"none\" checked"));
    // Connectors live on the Google services tab (connectors-to-console).
    assert!(!tools.contains("name=\"connectors\""));
    assert!(tools.contains("name=\"schedule_tools\" value=\"1\" checked"));
    for field in ["name", "model", "effort", "cpus"] {
        assert!(!tools.contains(&format!("name=\"{field}\"")), "{field}");
    }

    let advanced = b.get(&agent_url(ws, "writer", "/advanced")).await.body;
    assert!(advanced.contains("name=\"section\" value=\"advanced\""));
    assert!(advanced.contains("name=\"cpus\""));
    assert!(advanced.contains("value=\"1.5\""));
    assert!(advanced.contains(&format!(
        "action=\"{}\"",
        agent_url(ws, "writer", "/disable")
    )));
    assert!(advanced.contains(&format!("href=\"{}\"", agent_url(ws, "writer", "/delete"))));
    for field in ["name", "network", "effort"] {
        assert!(!advanced.contains(&format!("name=\"{field}\"")), "{field}");
    }

    let schedules = b.get(&agent_url(ws, "writer", "/schedules")).await.body;
    assert!(schedules.contains("id=\"schedules\""));
    assert!(schedules.contains("id=\"proposals\""));
    assert!(!schedules.contains("name=\"section\""));
}

/// Spec "其他租戶的 Agent 分頁".
#[tokio::test]
async fn tabs_of_another_workspaces_agent_are_not_found() {
    let h = Harness::new().await;
    let mine = h.workspace("Mine", OWNER).await;
    let theirs = h.workspace("Theirs", OTHER).await;
    let mut them = h.signed_in(OTHER, "Ken").await;
    create_agent(&mut them, theirs, "Secret", "secret").await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{mine}/agents")).await.csrf();
    for suffix in ["", "/tools", "/schedules", "/advanced"] {
        let resp = b.get(&agent_url(mine, "secret", suffix)).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{suffix}");
        assert!(!resp.body.contains("Secret"), "{suffix}");
        assert_eq!(
            b.get(&agent_url(theirs, "secret", suffix)).await.status,
            StatusCode::NOT_FOUND,
            "{suffix}"
        );
    }
    for (section, fields) in [
        ("settings", vec![("name", "Mine now"), ("slug", "secret")]),
        ("tools", vec![("network", "egress")]),
        ("advanced", vec![("cpus", "2")]),
    ] {
        let mut fields = fields;
        fields.push(("section", section));
        let resp = b.post(&agent_url(mine, "secret", ""), &csrf, &fields).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{section}");
    }
    let spec = h.agent(theirs, "secret").unwrap();
    assert_eq!(spec.name, "Secret");
    assert_eq!(spec.network, NetworkMode::None);
    assert_eq!(spec.resources, ResourceLimits::default());
}

// ----- 9.3 saving one tab ----------------------------------------------------------

/// Spec "儲存工具分頁不影響設定".
#[tokio::test]
async fn saving_the_tools_tab_keeps_the_other_fields() {
    let (h, mut b, ws) = setup().await;
    let tr = Tr::new(Lang::En);
    let key = h.agent(ws, "writer").unwrap().key;
    let before = stored(&h, ws, key).await.definition;
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &page.csrf(),
            &[
                ("section", "tools"),
                ("network", "egress"),
                ("connectors", "gdrive"),
                ("schedule_tools", "0"),
                ("schedule_tools", "1"),
                // Fields of other tabs are ignored.
                ("name", "Hijacked"),
                ("instructions", ""),
                ("cpus", "2"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), agent_url(ws, "writer", "/tools"));
    let after = stored(&h, ws, key).await.definition;
    assert_eq!(after.network, NetworkMode::Egress);
    assert_eq!(after.name, before.name);
    assert_eq!(after.slug, before.slug);
    assert_eq!(after.model, before.model);
    assert_eq!(after.effort, Effort::High);
    assert_eq!(after.instructions, "Be brief.");
    assert_eq!(after.resources, before.resources);
    assert_eq!(after.connectors, vec!["gdrive".to_owned()]);
    let page = b.get(resp.location()).await;
    assert!(has(&page.body, &tr.t("agents-flash-saved")));
    assert_eq!(
        current_tabs(&page.body),
        vec![agent_url(ws, "writer", "/tools")]
    );

    // Connectors are not on the tools form: saving it keeps them.
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &page.csrf(),
            &[("section", "tools"), ("network", "egress")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let after = stored(&h, ws, key).await.definition;
    assert_eq!(after.connectors, vec!["gdrive".to_owned()]);
    assert_eq!(
        h.store
            .tenant(ws)
            .schedule_tools_enabled(key)
            .await
            .unwrap(),
        Some(false)
    );
    assert_eq!(after.name, "Writer");
    assert_eq!(after.instructions, "Be brief.");
}

#[tokio::test]
async fn saving_the_settings_tab_keeps_tools_and_resources() {
    let (h, mut b, ws) = setup().await;
    let key = h.agent(ws, "writer").unwrap().key;
    let before = stored(&h, ws, key).await.definition;
    let csrf = b.get(&agent_url(ws, "writer", "")).await.csrf();
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &csrf,
            &[
                ("section", "settings"),
                ("name", "Writer v2"),
                ("slug", "writer2"),
                ("model", "claude-opus-5-5"),
                ("effort", "low"),
                ("instructions", "Longer answers."),
                // Not this tab's: ignored, so no CPU error either.
                ("network", "egress"),
                ("cpus", "99"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    // Back to the settings tab under the new ID.
    assert_eq!(resp.location(), agent_url(ws, "writer2", ""));
    let after = stored(&h, ws, key).await.definition;
    assert_eq!(after.name, "Writer v2");
    assert_eq!(after.slug.as_str(), "writer2");
    assert_eq!(after.model, "claude-opus-5-5");
    assert_eq!(after.effort, Effort::Low);
    assert_eq!(after.instructions, "Longer answers.");
    // Untouched: the tools and advanced tabs' fields.
    assert_eq!(after.network, before.network);
    assert_eq!(after.connectors, before.connectors);
    assert_eq!(after.resources, before.resources);
    assert_eq!(after.disabled, before.disabled);
    assert_eq!(
        h.store
            .tenant(ws)
            .schedule_tools_enabled(key)
            .await
            .unwrap(),
        Some(true)
    );
}

#[tokio::test]
async fn saving_the_advanced_tab_keeps_settings_and_tools() {
    let (h, mut b, ws) = setup().await;
    let key = h.agent(ws, "writer").unwrap().key;
    h.store
        .tenant(ws)
        .set_schedule_tools_enabled(key, false)
        .await
        .unwrap();
    let before = stored(&h, ws, key).await.definition;
    let csrf = b.get(&agent_url(ws, "writer", "/advanced")).await.csrf();
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &csrf,
            &[
                ("section", "advanced"),
                ("cpus", "2"),
                ("memory_mb", ""),
                ("pids", "512"),
                ("name", "Ignored"),
                ("effort", "max"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), agent_url(ws, "writer", "/advanced"));
    let after = stored(&h, ws, key).await.definition;
    let res = after.resources.expect("override stored");
    assert_eq!((res.cpus, res.pids), (2.0, 512));
    assert_eq!(after.name, before.name);
    assert_eq!(after.model, before.model);
    assert_eq!(after.effort, before.effort);
    assert_eq!(after.instructions, before.instructions);
    assert_eq!(after.network, before.network);
    assert_eq!(after.connectors, before.connectors);
    // The schedule tools switch is not on this tab: it stays off.
    assert_eq!(
        h.store
            .tenant(ws)
            .schedule_tools_enabled(key)
            .await
            .unwrap(),
        Some(false)
    );
    // Clearing every field goes back to the platform default.
    b.post(
        &agent_url(ws, "writer", ""),
        &csrf,
        &[
            ("section", "advanced"),
            ("cpus", ""),
            ("memory_mb", ""),
            ("pids", ""),
        ],
    )
    .await;
    assert_eq!(stored(&h, ws, key).await.definition.resources, None);
}

/// Spec "分頁驗證錯誤".
#[tokio::test]
async fn a_tab_validation_error_stays_on_that_tab() {
    let (h, mut b, ws) = setup().await;
    let tr = Tr::new(Lang::En);
    let key = h.agent(ws, "writer").unwrap().key;
    let before = stored(&h, ws, key).await;
    let events = h.events().len();
    let csrf = b.get(&agent_url(ws, "writer", "/advanced")).await.csrf();
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &csrf,
            &[("section", "advanced"), ("cpus", "3")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        current_tabs(&resp.body),
        vec![agent_url(ws, "writer", "/advanced")]
    );
    assert!(has(
        &resp.body,
        &tr.t2(
            "agents-error-resource-max",
            "field",
            tr.t("agents-field-cpus"),
            "max",
            "2.0"
        )
    ));
    assert!(resp.body.contains("id=\"cpus\""));
    assert!(resp.body.contains("value=\"3\""));
    assert_eq!(stored(&h, ws, key).await.definition, before.definition);
    assert_eq!(h.events().len(), events);

    // The settings tab, likewise.
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &csrf,
            &[
                ("section", "settings"),
                ("name", ""),
                ("slug", "writer"),
                ("model", "claude-sonnet-5-5"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(current_tabs(&resp.body), vec![agent_url(ws, "writer", "")]);
    assert!(has(&resp.body, &tr.t("agents-error-name-required")));
    assert_eq!(stored(&h, ws, key).await.definition, before.definition);
}

/// The tools and advanced tabs leave the model alone, so an agent whose
/// model is no longer offered can still change them.
#[tokio::test]
async fn other_tabs_save_while_the_model_is_unavailable() {
    let (h, mut b, ws) = setup().await;
    h.directory
        .create(
            ws,
            agents_store::AgentDefinition {
                slug: agents_core::AgentId::new("old").unwrap(),
                name: "Old".into(),
                model: "claude-haiku-4-5".into(),
                effort: Effort::default(),
                network: NetworkMode::None,
                instructions: String::new(),
                connectors: vec![],
                resources: None,
                disabled: false,
            },
        )
        .await
        .unwrap();
    let key = h.agent(ws, "old").unwrap().key;
    let csrf = b.get(&agent_url(ws, "old", "/tools")).await.csrf();
    let resp = b
        .post(
            &agent_url(ws, "old", ""),
            &csrf,
            &[("section", "tools"), ("network", "egress")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let after = stored(&h, ws, key).await.definition;
    assert_eq!(after.network, NetworkMode::Egress);
    assert_eq!(after.model, "claude-haiku-4-5");
    // The settings tab still asks for a model the workspace can choose.
    let resp = b
        .post(
            &agent_url(ws, "old", ""),
            &csrf,
            &[
                ("section", "settings"),
                ("name", "Old"),
                ("slug", "old"),
                ("model", "claude-haiku-4-5"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ----- 9.4 back to the schedules tab ------------------------------------------------

/// Spec "核准提案後回到排程分頁".
#[tokio::test]
async fn approving_on_the_schedules_tab_returns_to_it() {
    let (h, mut b, ws) = setup().await;
    let tr = Tr::new(Lang::En);
    let p = propose(&h, ws, "writer").await;
    let page = b.get(&agent_url(ws, "writer", "/schedules")).await;
    let approve = agent_url(ws, "writer", &format!("/proposals/{}/approve", p.id));
    assert!(page.body.contains(&format!("action=\"{approve}\"")));
    let resp = b.post(&approve, &page.csrf(), &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(
        resp.location(),
        agent_url(ws, "writer", "/schedules#proposals")
    );
    assert_eq!(
        h.scheduler.service(ws).proposal(p.id).await.unwrap().status,
        ProposalStatus::Approved
    );
    let page = b.get(&agent_url(ws, "writer", "/schedules")).await;
    assert!(has(
        &page.body,
        &tr.msg(
            &Message::new("proposals-flash-approved-next")
                .text("next", "2026-11-11 09:00")
                .text("timezone", "Asia/Taipei")
        )
    ));
    assert_eq!(
        current_tabs(&page.body),
        vec![agent_url(ws, "writer", "/schedules")]
    );
    // The schedule now exists and its actions return here too.
    let key = h.agent(ws, "writer").unwrap().key;
    let id = h.store.tenant(ws).list_schedules(key).await.unwrap()[0].id;
    let resp = b
        .post(
            &agent_url(ws, "writer", &format!("/schedules/{id}/pause")),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(resp.location(), agent_url(ws, "writer", "/schedules"));
    // Cancel on the schedule pages goes back to the tab.
    let form = b
        .get(&agent_url(ws, "writer", &format!("/schedules/{id}")))
        .await;
    assert!(form.body.contains(&format!(
        "href=\"{}\"",
        agent_url(ws, "writer", "/schedules")
    )));
    // The overview's "view" link points at the tab's proposals.
    propose(&h, ws, "writer").await;
    let overview = b.get(&format!("/console/w/{ws}")).await;
    assert!(overview.body.contains(&format!(
        "href=\"{}\"",
        agent_url(ws, "writer", "/schedules#proposals")
    )));
}

#[tokio::test]
async fn disable_and_enable_from_the_advanced_tab_return_to_it() {
    let (h, mut b, ws) = setup().await;
    let page = b.get(&agent_url(ws, "writer", "/advanced")).await;
    assert!(page.body.contains("name=\"back\" value=\"advanced\""));
    let resp = b
        .post(
            &agent_url(ws, "writer", "/disable"),
            &page.csrf(),
            &[("back", "advanced")],
        )
        .await;
    assert_eq!(resp.location(), agent_url(ws, "writer", "/advanced"));
    assert!(h.agent(ws, "writer").unwrap().disabled);
    let page = b.get(resp.location()).await;
    assert!(page.body.contains(&format!(
        "action=\"{}\"",
        agent_url(ws, "writer", "/enable")
    )));
    let resp = b
        .post(
            &agent_url(ws, "writer", "/enable"),
            &page.csrf(),
            &[("back", "advanced")],
        )
        .await;
    assert_eq!(resp.location(), agent_url(ws, "writer", "/advanced"));
    assert!(!h.agent(ws, "writer").unwrap().disabled);
    // Unknown `back` values go to the list, never to an arbitrary URL.
    let resp = b
        .post(
            &agent_url(ws, "writer", "/disable"),
            &page.csrf(),
            &[("back", "https://evil.example/")],
        )
        .await;
    assert_eq!(resp.location(), format!("/console/w/{ws}/agents"));
}

// ----- 9.5 short create form -------------------------------------------------------

#[tokio::test]
async fn create_form_asks_only_four_things() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}/agents/new")).await;
    assert_eq!(page.status, StatusCode::OK);
    for field in ["name", "slug", "model", "instructions"] {
        assert!(page.body.contains(&format!("name=\"{field}\"")), "{field}");
    }
    for field in [
        "effort",
        "network",
        "connectors",
        "schedule_tools",
        "cpus",
        "memory_mb",
        "pids",
    ] {
        assert!(!page.body.contains(&format!("name=\"{field}\"")), "{field}");
    }
    assert!(has(&page.body, &tr.t("agents-new-later-title")));
    assert!(has(&page.body, &tr.t("agents-new-later-effort")));
    assert!(!page.body.contains("class=\"tabs\""));
}

/// Spec "以最少欄位建立".
#[tokio::test]
async fn create_with_the_fewest_fields_uses_the_defaults() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &[
                ("name", "Writer"),
                ("slug", "writer"),
                ("model", "claude-sonnet-5-5"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), agent_url(ws, "writer", ""));
    let spec = h.agent(ws, "writer").unwrap();
    assert_eq!(spec.effort, Effort::Medium);
    assert_eq!(spec.network, NetworkMode::None);
    assert!(spec.connectors.is_empty());
    assert_eq!(spec.instructions, "");
    let r = stored(&h, ws, spec.key).await;
    assert_eq!(r.definition.resources, None);
    assert_ne!(
        h.store
            .tenant(ws)
            .schedule_tools_enabled(spec.key)
            .await
            .unwrap(),
        Some(false)
    );
    // The agent page says how to bind it in Discord.
    let page = b.get(resp.location()).await;
    assert!(has(
        &page.body,
        &tr.t2("agents-flash-created", "name", "Writer", "slug", "writer")
    ));
    assert_eq!(current_tabs(&page.body), vec![agent_url(ws, "writer", "")]);
}

#[tokio::test]
async fn create_errors_and_the_setup_flow() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let page = b
        .get(&format!("/console/w/{ws}/agents/new?from=setup"))
        .await;
    assert!(page.body.contains("name=\"from\" value=\"setup\""));
    let csrf = page.csrf();
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &[("name", "Ops"), ("slug", "Bad Slug"), ("from", "setup")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &tr.t("agents-error-slug-format")));
    assert!(has(&resp.body, &tr.t("agents-error-model-required")));
    // The short form again, input and origin kept.
    assert!(resp.body.contains("value=\"Bad Slug\""));
    assert!(resp.body.contains("name=\"from\" value=\"setup\""));
    assert!(!resp.body.contains("name=\"effort\""));
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &[
                ("name", "Ops"),
                ("slug", "ops"),
                ("model", "claude-sonnet-5-5"),
                ("from", "setup"),
            ],
        )
        .await;
    assert_eq!(resp.location(), format!("/console/w/{ws}/setup#bind"));
    assert!(h.agent(ws, "ops").is_some());
}

#[tokio::test]
async fn tabs_render_in_every_language() {
    let (_h, mut b, ws) = setup().await;
    for lang in Lang::ALL {
        b.accept_language = Some(lang.code().into());
        let tr = Tr::new(lang);
        for (suffix, key) in [
            ("", "agents-save-settings"),
            ("/tools", "agents-save-tools"),
            ("/advanced", "agents-save-advanced"),
            ("/schedules", "schedules-title"),
        ] {
            let page = b.get(&agent_url(ws, "writer", suffix)).await;
            assert_eq!(page.status, StatusCode::OK, "{lang:?} {suffix}");
            assert!(has(&page.body, &tr.t(key)), "{lang:?} {suffix}");
            assert!(has(&page.body, &tr.t("agents-tab-tools")), "{lang:?}");
        }
        let new = b.get(&format!("/console/w/{ws}/agents/new")).await;
        assert!(has(&new.body, &tr.t("agents-new-lead")), "{lang:?}");
    }
}

// ----- discord-progress-feedback 5.2: progress display on the advanced tab -------

async fn progress_of(h: &Harness, ws: TenantId, key: AgentKey) -> agents_core::ProgressDisplay {
    h.store
        .tenant(ws)
        .progress_display(key)
        .await
        .unwrap()
        .expect("agent exists")
}

#[tokio::test]
async fn advanced_tab_shows_the_four_progress_options_with_the_stored_one_checked() {
    let (h, mut b, ws) = setup().await;
    let key = h.agent(ws, "writer").unwrap().key;
    let page = b.get(&agent_url(ws, "writer", "/advanced")).await;
    assert_eq!(page.status, StatusCode::OK);
    for v in ["off", "delete", "collapse", "keep"] {
        assert!(
            page.body
                .contains(&format!("name=\"progress_display\" value=\"{v}\"")),
            "{v}"
        );
    }
    assert!(
        page.body
            .contains("name=\"progress_display\" value=\"delete\" checked")
    );
    h.store
        .tenant(ws)
        .set_progress_display(key, agents_core::ProgressDisplay::Collapse)
        .await
        .unwrap();
    let page = b.get(&agent_url(ws, "writer", "/advanced")).await;
    assert!(
        page.body
            .contains("name=\"progress_display\" value=\"collapse\" checked")
    );
    assert!(!page.body.contains("value=\"delete\" checked"));
    // Not on the other tabs or the short create form.
    for suffix in ["", "/tools"] {
        let page = b.get(&agent_url(ws, "writer", suffix)).await;
        assert!(!page.body.contains("progress_display"), "{suffix}");
    }
    let new = b.get(&format!("/console/w/{ws}/agents/new")).await;
    assert!(!new.body.contains("progress_display"));
}

#[tokio::test]
async fn saving_advanced_persists_progress_and_keeps_the_other_tabs() {
    let (h, mut b, ws) = setup().await;
    let key = h.agent(ws, "writer").unwrap().key;
    h.store
        .tenant(ws)
        .set_schedule_tools_enabled(key, false)
        .await
        .unwrap();
    let before = stored(&h, ws, key).await.definition;
    let csrf = b.get(&agent_url(ws, "writer", "/advanced")).await.csrf();
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &csrf,
            &[
                ("section", "advanced"),
                ("progress_display", "keep"),
                ("cpus", "1.5"),
                ("name", "Ignored"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(
        progress_of(&h, ws, key).await,
        agents_core::ProgressDisplay::Keep
    );
    let after = stored(&h, ws, key).await.definition;
    assert_eq!(after.name, before.name);
    assert_eq!(after.effort, before.effort);
    assert_eq!(after.instructions, before.instructions);
    assert_eq!(after.network, before.network);
    assert_eq!(after.connectors, before.connectors);
    assert_eq!(
        h.store
            .tenant(ws)
            .schedule_tools_enabled(key)
            .await
            .unwrap(),
        Some(false)
    );
    // An advanced save without the field keeps it.
    b.post(
        &agent_url(ws, "writer", ""),
        &csrf,
        &[("section", "advanced"), ("cpus", "2")],
    )
    .await;
    assert_eq!(
        progress_of(&h, ws, key).await,
        agents_core::ProgressDisplay::Keep
    );
}

#[tokio::test]
async fn saving_other_tabs_does_not_change_progress() {
    let (h, mut b, ws) = setup().await;
    let key = h.agent(ws, "writer").unwrap().key;
    h.store
        .tenant(ws)
        .set_progress_display(key, agents_core::ProgressDisplay::Off)
        .await
        .unwrap();
    let csrf = b.get(&agent_url(ws, "writer", "")).await.csrf();
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &csrf,
            &[
                ("section", "settings"),
                ("name", "Writer 2"),
                ("slug", "writer"),
                ("model", "claude-sonnet-5-5"),
                ("progress_display", "keep"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &csrf,
            &[
                ("section", "tools"),
                ("network", "none"),
                ("progress_display", "keep"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(
        progress_of(&h, ws, key).await,
        agents_core::ProgressDisplay::Off
    );
}

#[tokio::test]
async fn an_invalid_progress_value_is_a_422_on_the_advanced_tab() {
    let (h, mut b, ws) = setup().await;
    let tr = Tr::new(Lang::En);
    let key = h.agent(ws, "writer").unwrap().key;
    let before = stored(&h, ws, key).await;
    let csrf = b.get(&agent_url(ws, "writer", "/advanced")).await.csrf();
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &csrf,
            &[
                ("section", "advanced"),
                ("progress_display", "verbose"),
                ("cpus", "2"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        current_tabs(&resp.body),
        vec![agent_url(ws, "writer", "/advanced")]
    );
    assert!(has(&resp.body, &tr.t("agents-error-progress-invalid")));
    assert_eq!(
        progress_of(&h, ws, key).await,
        agents_core::ProgressDisplay::Delete
    );
    assert_eq!(stored(&h, ws, key).await.definition, before.definition);
}

#[tokio::test]
async fn progress_of_another_workspaces_agent_is_not_saved() {
    let h = Harness::new().await;
    let mine = h.workspace("Mine", OWNER).await;
    let theirs = h.workspace("Theirs", OTHER).await;
    let mut them = h.signed_in(OTHER, "Ken").await;
    create_agent(&mut them, theirs, "Secret", "secret").await;
    let key = h.agent(theirs, "secret").unwrap().key;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{mine}/agents")).await.csrf();
    let resp = b
        .post(
            &agent_url(mine, "secret", ""),
            &csrf,
            &[("section", "advanced"), ("progress_display", "keep")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(
        progress_of(&h, theirs, key).await,
        agents_core::ProgressDisplay::Delete
    );
}

// ----- platform-fixed-model: model and effort by credential source -----------------

/// Spec "沒有 Key 的 Agent 設定分頁".
#[tokio::test]
async fn settings_tab_without_keys_shows_the_platform_model_read_only() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    create_agent(&mut b, ws, "Writer", "writer").await;
    let page = b.get(&agent_url(ws, "writer", "")).await;
    assert_eq!(page.status, StatusCode::OK);
    let body = &page.body;
    assert!(body.contains("claude-sonnet-5-5"));
    assert!(has(body, &tr.t("agents-model-platform-badge")));
    assert!(has(
        body,
        &tr.t1(
            "agents-effort-platform",
            "level",
            tr.t("agents-effort-medium")
        )
    ));
    assert!(body.contains(&format!("href=\"/console/w/{ws}/settings#model-keys\"")));
    assert!(!body.contains("name=\"model\""));
    assert!(!body.contains("name=\"effort\""));
    // The header shows what runs use.
    assert!(has(
        body,
        &tr.t1("agents-head-effort", "level", tr.t("agents-effort-medium"))
    ));
}

/// Spec "有 Key 時可調 effort".
#[tokio::test]
async fn with_an_anthropic_key_effort_can_be_changed() {
    let (h, mut b, ws) = setup().await;
    let key = h.agent(ws, "writer").unwrap().key;
    let page = b.get(&agent_url(ws, "writer", "")).await;
    assert_eq!(
        page.body.matches("type=\"radio\" name=\"effort\"").count(),
        5
    );
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &page.csrf(),
            &[
                ("section", "settings"),
                ("name", "Writer"),
                ("slug", "writer"),
                ("model", "claude-opus-5-5"),
                ("effort", "low"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let after = stored(&h, ws, key).await.definition;
    assert_eq!(after.model, "claude-opus-5-5");
    assert_eq!(after.effort, Effort::Low);
}

/// Spec "直接送出平台憑證下的 effort".
#[tokio::test]
async fn effort_posted_under_platform_credentials_is_ignored() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    create_agent(&mut b, ws, "Writer", "writer").await;
    let key = h.agent(ws, "writer").unwrap().key;
    let before = stored(&h, ws, key).await.definition;
    let page = b.get(&agent_url(ws, "writer", "")).await;
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &page.csrf(),
            &[
                ("section", "settings"),
                ("name", "Writer"),
                ("slug", "writer"),
                ("model", "claude-sonnet-5-5"),
                ("effort", "max"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let after = stored(&h, ws, key).await.definition;
    assert_eq!(after.effort, before.effort);
    assert_ne!(after.effort, Effort::Max);
}

/// Spec "存的模型與實際使用的不同".
#[tokio::test]
async fn stored_model_that_differs_from_the_running_one_is_explained() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    h.directory
        .create(
            ws,
            agents_store::AgentDefinition {
                slug: agents_core::AgentId::new("gpt").unwrap(),
                name: "Analyst".into(),
                model: "gpt-6.1-sol".into(),
                effort: Effort::High,
                network: NetworkMode::None,
                instructions: String::new(),
                connectors: vec![],
                resources: None,
                disabled: false,
            },
        )
        .await
        .unwrap();
    let page = b.get(&agent_url(ws, "gpt", "")).await;
    assert!(has(
        &page.body,
        &tr.t2(
            "agents-model-stored-pending",
            "model",
            "gpt-6.1-sol",
            "provider",
            "OpenAI"
        )
    ));
    // The header names the model runs use, not the stored one.
    let head_start = page.body.find("class=\"agent-head\"").unwrap();
    let head = &page.body
        [head_start..head_start + page.body[head_start..].find("class=\"tabs\"").unwrap()];
    assert!(head.contains("claude-sonnet-5-5"), "{head}");
    assert!(!head.contains("gpt-6.1-sol"), "{head}");
}

// ----- image generation (image-generation task 8.1) ------------------------------

async fn image_of(h: &Harness, ws: TenantId, key: AgentKey) -> Option<bool> {
    h.store
        .tenant(ws)
        .image_generation_enabled(key)
        .await
        .unwrap()
}

/// The image switch is sent (hidden `0` + checkbox) only while available.
fn image_switch_is_live(body: &str) -> bool {
    body.contains("name=\"image_generation\"")
}

#[tokio::test]
async fn without_a_usable_credential_the_switch_is_disabled_with_the_reason() {
    let (_h, mut b, ws) = setup().await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    assert!(!image_switch_is_live(&page.body));
    assert!(page.body.contains("id=\"image-unavailable\""));
    assert!(has(&page.body, &tr.t("agents-image-unavailable-no-key")));
    // Drive storage and the quota are explained.
    assert!(has(&page.body, &tr.t("agents-field-image-generation-hint")));
}

#[tokio::test]
async fn forcing_image_generation_on_without_a_credential_is_a_422() {
    let (h, mut b, ws) = setup().await;
    let tr = Tr::new(Lang::En);
    let key = h.agent(ws, "writer").unwrap().key;
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &page.csrf(),
            &[
                ("section", "tools"),
                ("network", "egress"),
                ("image_generation", "0"),
                ("image_generation", "1"),
            ],
        )
        .await;
    assert_eq!(
        resp.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        resp.body
    );
    assert!(has(&resp.body, &tr.t("agents-image-unavailable-no-key")));
    assert_eq!(image_of(&h, ws, key).await, Some(false));
    // Nothing else of the form was saved either.
    assert_eq!(h.agent(ws, "writer").unwrap().network, NetworkMode::None);
}

#[tokio::test]
async fn saving_the_image_switch_keeps_the_other_switches() {
    let (h, mut b, ws) = setup().await;
    h.add_key(ws, agents_store::KeyProvider::OpenAi, false)
        .await;
    let key = h.agent(ws, "writer").unwrap().key;
    let t = h.store.tenant(ws);
    t.set_schedule_tools_enabled(key, false).await.unwrap();
    t.set_chat_skill_edits_enabled(key, false).await.unwrap();
    let before = stored(&h, ws, key).await.definition;
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    assert!(image_switch_is_live(&page.body));
    // The form as the page sends it after ticking only the image switch.
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &page.csrf(),
            &[
                ("section", "tools"),
                ("image_generation", "0"),
                ("image_generation", "1"),
                ("schedule_tools", "0"),
                ("chat_skill_edits", "0"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), agent_url(ws, "writer", "/tools"));
    assert_eq!(image_of(&h, ws, key).await, Some(true));
    let after = stored(&h, ws, key).await.definition;
    assert_eq!(after.network, before.network);
    assert_eq!(after.instructions, before.instructions);
    assert_eq!(t.schedule_tools_enabled(key).await.unwrap(), Some(false));
    assert_eq!(t.chat_skill_edits_enabled(key).await.unwrap(), Some(false));
    let page = b.get(resp.location()).await;
    assert!(
        page.body
            .contains("name=\"image_generation\" value=\"1\" checked")
    );

    // Turning it off is always allowed.
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &page.csrf(),
            &[
                ("section", "tools"),
                ("image_generation", "0"),
                ("schedule_tools", "1"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(image_of(&h, ws, key).await, Some(false));
}

#[tokio::test]
async fn an_enabled_switch_without_drive_links_to_the_google_tab() {
    let (h, mut b, ws) = setup().await;
    let tr = Tr::new(Lang::En);
    h.add_key(ws, agents_store::KeyProvider::OpenAi, false)
        .await;
    let key = h.agent(ws, "writer").unwrap().key;
    // Off: no hint.
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    assert!(!page.body.contains("id=\"image-needs-drive\""));
    h.store
        .tenant(ws)
        .set_image_generation_enabled(key, true)
        .await
        .unwrap();
    // On, but Drive is not authorized.
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    assert!(page.body.contains("id=\"image-needs-drive\""));
    assert!(has(&page.body, &tr.t("agents-image-needs-drive")));
    assert!(
        page.body
            .contains(&format!("href=\"{}\"", agent_url(ws, "writer", "/google")))
    );
}

#[tokio::test]
async fn removing_the_openai_key_disables_the_switch_but_keeps_the_value() {
    let (h, mut b, ws) = setup().await;
    let tr = Tr::new(Lang::En);
    h.add_key(ws, agents_store::KeyProvider::OpenAi, false)
        .await;
    let key = h.agent(ws, "writer").unwrap().key;
    h.store
        .tenant(ws)
        .set_image_generation_enabled(key, true)
        .await
        .unwrap();
    assert!(
        h.store
            .tenant(ws)
            .remove_model_key(agents_store::KeyProvider::OpenAi)
            .await
            .unwrap()
    );
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    assert!(!image_switch_is_live(&page.body));
    assert!(has(&page.body, &tr.t("agents-image-unavailable-no-key")));
    assert_eq!(image_of(&h, ws, key).await, Some(true));

    // Saving the tab (the disabled switch is not sent) keeps the value.
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &page.csrf(),
            &[("section", "tools"), ("network", "none")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(image_of(&h, ws, key).await, Some(true));

    // Registering the key again restores the live, checked switch.
    h.add_key(ws, agents_store::KeyProvider::OpenAi, false)
        .await;
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    assert!(image_switch_is_live(&page.body));
    assert!(
        page.body
            .contains("name=\"image_generation\" value=\"1\" checked")
    );
}

#[tokio::test]
async fn a_key_in_any_status_makes_the_switch_available() {
    let (h, mut b, ws) = setup().await;
    h.add_key(ws, agents_store::KeyProvider::OpenAi, true).await;
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    assert!(image_switch_is_live(&page.body));
}

#[tokio::test]
async fn without_platform_drive_the_switch_says_so_and_on_is_refused() {
    let h = Harness::with_google(false, false).await;
    let ws = h.workspace("Acme", OWNER).await;
    let tr = Tr::new(Lang::En);
    h.add_key(ws, agents_store::KeyProvider::OpenAi, false)
        .await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &[
                ("name", "Writer"),
                ("slug", "writer"),
                ("model", "claude-sonnet-5-5"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let key = h.agent(ws, "writer").unwrap().key;
    let page = b.get(&agent_url(ws, "writer", "/tools")).await;
    assert!(!image_switch_is_live(&page.body));
    assert!(has(&page.body, &tr.t("agents-image-unavailable-no-drive")));
    let resp = b
        .post(
            &agent_url(ws, "writer", ""),
            &page.csrf(),
            &[("section", "tools"), ("image_generation", "1")],
        )
        .await;
    assert_eq!(
        resp.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        resp.body
    );
    assert_eq!(image_of(&h, ws, key).await, Some(false));
}

#[tokio::test]
async fn minimal_create_leaves_image_generation_off() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.add_key(ws, agents_store::KeyProvider::OpenAi, false)
        .await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &[
                ("name", "Writer"),
                ("slug", "writer"),
                ("model", "claude-sonnet-5-5"),
                // Not part of the create form: ignored.
                ("image_generation", "1"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let key = h.agent(ws, "writer").unwrap().key;
    assert_eq!(image_of(&h, ws, key).await, Some(false));
}
