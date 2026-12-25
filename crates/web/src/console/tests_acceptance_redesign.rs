//! Acceptance (console-visual-redesign): black-box tests written from
//! `specs/web-console/spec.md` and the routes / forms named in design.md
//! (D2 font route + CSP, D4 upcoming schedules, D5 `return=overview`,
//! D6 `?filter=`). One test per testable scenario; purely visual
//! scenarios are checked through what the HTML / CSS can show.

use agents_core::TenantId;
use agents_scheduler::{
    Actor, DecisionSource, ScheduleChange, ScheduleDelivery, ScheduleDraftInput,
};
use agents_store::{NewSchedule, ProposalOrigin, ProposalStatus, ScheduleProposal};
use chrono::TimeZone;

use super::*;

const CHAN: &str = "1310000000000000007";
const ASKER: &str = "100000000000000077";

async fn make_agent(h: &Harness, ws: TenantId, slug: &str, name: &str, model: &str, off: bool) {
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
                disabled: off,
            },
        )
        .await
        .unwrap();
}

fn akey(h: &Harness, ws: TenantId, slug: &str) -> agents_core::AgentKey {
    h.agent(ws, slug).expect("agent exists").key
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
                run_id: "run-acc".into(),
                requester: ASKER.into(),
            },
            ScheduleChange::Create(ScheduleDraftInput {
                cron: "15 7 * * 2".into(),
                timezone: "UTC".into(),
                prompt: prompt.into(),
                delivery: ScheduleDelivery::channel("discord", CHAN),
            }),
            ProposalOrigin {
                guild_id: Some("g-acc".into()),
                channel_id: Some(CHAN.into()),
                thread_id: Some("thread-acc".into()),
                channel_kind: None,
            },
        )
        .await
        .unwrap()
}

fn sched(at: chrono::DateTime<Utc>, tz: &str) -> NewSchedule {
    NewSchedule {
        cron: "0 9 * * *".into(),
        timezone: tz.into(),
        prompt: "acceptance prompt".into(),
        channel_kind: "discord".into(),
        channel_key: CHAN.into(),
        next_run_at: at,
        created_by: OWNER.into(),
    }
}

fn utc(d: u32, h: u32, m: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, d, h, m, 0).unwrap()
}

/// Strips tags and collapses whitespace.
fn text_of(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The visible text of each `<a href="{href}">…</a>` on the page.
fn link_texts(body: &str, href: &str) -> Vec<String> {
    let marker = format!("href=\"{href}\"");
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find(&marker) {
        let after = &rest[i + marker.len()..];
        let open_end = after.find('>').unwrap();
        let inner = &after[open_end + 1..];
        let close = inner.find("</a>").unwrap_or(inner.len());
        out.push(text_of(&inner[..close]));
        rest = after;
    }
    out
}

/// The count shown on the filter link `href` with the label `label`.
fn filter_count(body: &str, hrefs: &[String], label: &str) -> Option<u32> {
    for href in hrefs {
        for t in link_texts(body, href) {
            if let Some(rest) = t.strip_prefix(label) {
                let digits: String = rest
                    .trim()
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(n) = digits.parse() {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Registers and connects a bot for `ws`.
async fn connect_bot(h: &Harness, b: &mut Browser, ws: TenantId) {
    let token = bot_token("Acc1");
    h.discord_bot(&token, "130192837465019999", "acc-bot", true);
    let csrf = b.get(&format!("/console/w/{ws}/bot")).await.csrf();
    let resp = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    h.set_live(ws, BotConnectionState::Connected, &[]);
}

// ----- 工作區總覽 ----------------------------------------------------------------

/// Scenario "一切正常時的總覽".
#[tokio::test]
async fn acc_overview_all_fine() {
    let h = Harness::new().await;
    let ws = h.workspace("Fine Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    connect_bot(&h, &mut b, ws).await;
    make_agent(&h, ws, "one", "Agent One", "claude-sonnet-5-5", false).await;
    make_agent(&h, ws, "two", "Agent Two", "claude-opus-5-5", false).await;
    make_agent(&h, ws, "off", "Agent Off", "claude-sonnet-5-5", true).await;

    let page = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        has(&page.body, &tr.t("bot-status-connected")),
        "bot connected"
    );
    // Agent counts: 2 active, 1 disabled.
    assert!(
        has(&page.body, &tr.n("overview-strip-disabled", "count", 1)),
        "disabled count"
    );
    let text = text_of(&page.body);
    assert!(
        text.contains(&format!("2 {}", tr.t("overview-strip-active"))),
        "active count: {text}"
    );
    // Quota share of this month.
    assert!(has(&page.body, &tr.n("usage-quota-percent", "percent", 0)));
    // No invalid keys, no pending proposals block.
    assert!(!has(
        &page.body,
        &tr.n("overview-strip-key-invalid", "count", 1)
    ));
    assert!(
        !page.body.contains("/proposals/"),
        "no proposal forms/links"
    );
    assert!(!page.body.contains("name=\"return\""));
    assert!(!has(
        &page.body,
        &tr.n("overview-proposals-pending", "count", 1)
    ));
}

/// Scenario "接下來的排程排除暫停與停用" (+ at most 5, soonest first).
#[tokio::test]
async fn acc_upcoming_excludes_paused_and_disabled_and_caps_at_five() {
    let h = Harness::new().await;
    let ws = h.workspace("Sched Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    make_agent(&h, ws, "red", "Red Runner", "claude-sonnet-5-5", false).await;
    make_agent(&h, ws, "blue", "Blue Runner", "claude-sonnet-5-5", false).await;
    make_agent(&h, ws, "grey", "Grey Sleeper", "claude-sonnet-5-5", true).await;
    let ts = h.store.tenant(ws);

    // Six unpaused, enabled: inserted out of order.
    let minutes = [41u32, 13, 52, 27, 8, 34];
    for (i, m) in minutes.iter().enumerate() {
        let slug = if i % 2 == 0 { "red" } else { "blue" };
        ts.create_schedule(akey(&h, ws, slug), sched(utc(12, 3, *m), "UTC"))
            .await
            .unwrap();
    }
    // Paused (soonest of all) and one of a disabled agent.
    let p = ts
        .create_schedule(akey(&h, ws, "red"), sched(utc(12, 2, 1), "UTC"))
        .await
        .unwrap();
    assert!(
        ts.set_schedule_paused(akey(&h, ws, "red"), p.id, true)
            .await
            .unwrap()
    );
    ts.create_schedule(akey(&h, ws, "grey"), sched(utc(12, 2, 2), "UTC"))
        .await
        .unwrap();

    let page = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(page.status, StatusCode::OK);
    let body = &page.body;
    // The 5 soonest, in order: 03:08, 03:13, 03:27, 03:34, 03:41.
    let mut last = 0usize;
    for m in [8u32, 13, 27, 34, 41] {
        let needle = format!("2026-11-12 03:{m:02}");
        let pos = body
            .find(&needle)
            .unwrap_or_else(|| panic!("{needle} missing"));
        assert!(pos > last, "{needle} out of order");
        last = pos;
    }
    // Sixth, paused and disabled-agent schedules are absent.
    for absent in ["2026-11-12 03:52", "2026-11-12 02:01", "2026-11-12 02:02"] {
        assert!(!body.contains(absent), "{absent} shown");
    }
    // Each entry shows its agent and delivery place.
    assert!(body.contains("Red Runner") && body.contains("Blue Runner"));
    assert!(body.contains(CHAN), "delivery channel shown");
}

/// Upcoming runs are shown in the schedule's own time zone.
#[tokio::test]
async fn acc_upcoming_uses_schedule_time_zone() {
    let h = Harness::new().await;
    let ws = h.workspace("TZ Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    make_agent(&h, ws, "tok", "Tokyo Bot", "claude-sonnet-5-5", false).await;
    h.store
        .tenant(ws)
        .create_schedule(akey(&h, ws, "tok"), sched(utc(12, 0, 46), "Asia/Tokyo"))
        .await
        .unwrap();
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(page.body.contains("2026-11-12 09:46"), "local time shown");
    assert!(!page.body.contains("2026-11-12 00:46"), "not UTC");
    assert!(page.body.contains("Asia/Tokyo"));
}

/// Scenario "其他租戶的排程不出現".
#[tokio::test]
async fn acc_other_tenants_schedules_not_shown() {
    let h = Harness::new().await;
    let ws = h.workspace("Mine", OWNER).await;
    let theirs = h.workspace("Theirs", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    make_agent(&h, ws, "mine", "My Agent", "claude-sonnet-5-5", false).await;
    make_agent(
        &h,
        theirs,
        "mine",
        "Intruder Agent",
        "claude-sonnet-5-5",
        false,
    )
    .await;
    h.store
        .tenant(ws)
        .create_schedule(akey(&h, ws, "mine"), sched(utc(13, 5, 55), "UTC"))
        .await
        .unwrap();
    h.store
        .tenant(theirs)
        .create_schedule(akey(&h, theirs, "mine"), sched(utc(11, 1, 11), "UTC"))
        .await
        .unwrap();
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(page.body.contains("2026-11-13 05:55"), "own schedule shown");
    assert!(
        !page.body.contains("2026-11-11 01:11"),
        "other tenant's run"
    );
    assert!(!page.body.contains("Intruder Agent"));
}

/// Scenario "模型不可用的 Agent 計入摘要" (platform-fixed-model): an agent whose
/// saved model the workspace cannot choose runs on the platform model and is
/// not counted.
#[tokio::test]
async fn acc_unavailable_model_is_not_counted() {
    let h = Harness::new().await;
    let ws = h.workspace("Broken Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    make_agent(&h, ws, "ok", "Fine Agent", "claude-sonnet-5-5", false).await;
    make_agent(&h, ws, "gpt", "Needs Key", "gpt-6.1-sol", false).await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(!has(
        &page.body,
        &tr.n("overview-strip-key-invalid", "count", 1)
    ));
    let list = b
        .get(&format!("/console/w/{ws}/agents?filter=attention"))
        .await;
    assert!(!list.body.contains("Needs Key"));
}

/// Scenario "Key 失效的 Agent 計入摘要".
#[tokio::test]
async fn acc_invalid_key_counted_with_attention_link() {
    let h = Harness::new().await;
    let ws = h.workspace("Broken Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    h.add_key(ws, agents_store::KeyProvider::OpenAi, true).await;
    make_agent(&h, ws, "ok", "Fine Agent", "claude-sonnet-5-5", false).await;
    make_agent(&h, ws, "gpt", "Needs Key", "gpt-6.1-sol", false).await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(has(
        &page.body,
        &tr.n("overview-strip-key-invalid", "count", 1)
    ));
    let link = format!("/console/w/{ws}/agents?filter=attention");
    assert!(page.body.contains(&format!("href=\"{link}\"")));
    // The link works and lists the agent.
    let list = b.get(&link).await;
    assert_eq!(list.status, StatusCode::OK);
    assert!(list.body.contains("Needs Key"));
    assert!(!list.body.contains("Fine Agent"));
}

// ----- Agent 列表篩選 ------------------------------------------------------------

async fn five(h: &Harness, ws: TenantId) {
    // Dahlia runs with the workspace's OpenAI key, which was rejected.
    h.add_key(ws, agents_store::KeyProvider::OpenAi, true).await;
    make_agent(h, ws, "a1", "Agent Aster", "claude-sonnet-5-5", false).await;
    make_agent(h, ws, "a2", "Agent Birch", "claude-opus-5-5", false).await;
    make_agent(h, ws, "a3", "Agent Cedar", "claude-sonnet-5-5", false).await;
    make_agent(h, ws, "bad", "Agent Dahlia", "gpt-6.1-sol", false).await;
    make_agent(h, ws, "zz", "Agent Elm", "claude-sonnet-5-5", true).await;
}

const FIVE: [&str; 5] = [
    "Agent Aster",
    "Agent Birch",
    "Agent Cedar",
    "Agent Dahlia",
    "Agent Elm",
];

/// Scenario "只看需要處理的 Agent".
#[tokio::test]
async fn acc_attention_filter() {
    let h = Harness::new().await;
    let ws = h.workspace("Filter Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    five(&h, ws).await;
    let base = format!("/console/w/{ws}/agents");
    let page = b.get(&format!("{base}?filter=attention")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Agent Dahlia"));
    for other in ["Agent Aster", "Agent Birch", "Agent Cedar", "Agent Elm"] {
        assert!(!page.body.contains(other), "{other} shown");
    }
    let all_hrefs = vec![base.clone(), format!("{base}?filter=all")];
    let counts = [
        (all_hrefs, tr.t("agents-filter-all"), 5),
        (
            vec![format!("{base}?filter=active")],
            tr.t("agents-filter-active"),
            4,
        ),
        (
            vec![format!("{base}?filter=attention")],
            tr.t("agents-filter-attention"),
            1,
        ),
        (
            vec![format!("{base}?filter=disabled")],
            tr.t("agents-filter-disabled"),
            1,
        ),
    ];
    let mut last = 0usize;
    for (hrefs, label, n) in &counts {
        assert_eq!(
            filter_count(&page.body, hrefs, label),
            Some(*n),
            "{label} count"
        );
        // Order: All, Active, Needs attention, Disabled.
        let pos = page
            .body
            .find(&format!(">{}", esc(label)))
            .or_else(|| page.body.find(&esc(label)))
            .unwrap();
        assert!(pos >= last, "{label} out of order");
        last = pos;
    }
    // The other filters, via GET.
    let active = b.get(&format!("{base}?filter=active")).await;
    for n in ["Agent Aster", "Agent Birch", "Agent Cedar", "Agent Dahlia"] {
        assert!(active.body.contains(n), "active: {n}");
    }
    assert!(!active.body.contains("Agent Elm"));
    let disabled = b.get(&format!("{base}?filter=disabled")).await;
    assert!(disabled.body.contains("Agent Elm"));
    for n in ["Agent Aster", "Agent Birch", "Agent Cedar", "Agent Dahlia"] {
        assert!(!disabled.body.contains(n), "disabled: {n}");
    }
    // No JavaScript needed: the filters are links; the only script is the
    // optional search dialog (console-search).
    assert_only_search_script(&page.body);
}

/// Scenario "無法辨識的篩選值".
#[tokio::test]
async fn acc_unknown_filter_is_all() {
    let h = Harness::new().await;
    let ws = h.workspace("Unknown Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    five(&h, ws).await;
    for q in [
        "?filter=nope",
        "?filter=ATTENTION",
        "?filter=",
        "?filter=%E4%B8%AD",
        "",
    ] {
        let page = b.get(&format!("/console/w/{ws}/agents{q}")).await;
        assert_eq!(page.status, StatusCode::OK, "{q}");
        for n in FIVE {
            assert!(page.body.contains(n), "{q}: {n}");
        }
    }
}

/// Scenario "修正連結".
#[tokio::test]
async fn acc_fix_link_to_replace_key() {
    let h = Harness::new().await;
    let ws = h.workspace("Fix Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    h.add_key(ws, agents_store::KeyProvider::OpenAi, true).await;
    make_agent(&h, ws, "gpt", "Key Hungry", "gpt-6.1-sol", false).await;
    make_agent(&h, ws, "ok", "All Good", "claude-sonnet-5-5", false).await;
    let fix = format!("href=\"/console/w/{ws}/settings#model-keys\"");
    let page = b.get(&format!("/console/w/{ws}/agents")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.body.matches(&fix).count(), 1, "one fix link");
    // The link belongs to the Key Hungry row (comes after its name, before
    // the next row's name or the end).
    let row = page.body.find("Key Hungry").unwrap();
    let link = page.body.find(&fix).unwrap();
    let good = page.body.find("All Good").unwrap();
    assert!(
        link > row && (good < row || link < good),
        "fix link in the right row"
    );

    // Once the key is replaced (valid again), nothing needs fixing.
    h.add_key(ws, agents_store::KeyProvider::OpenAi, false)
        .await;
    let page = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(
        !page.body.contains(&fix),
        "fix link gone after the key works"
    );
}

/// Scenario "沒有 Key 的 Agent 不需要處理".
#[tokio::test]
async fn acc_agent_without_key_runs_on_the_platform_model() {
    let h = Harness::new().await;
    let ws = h.workspace("Plain Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    make_agent(&h, ws, "gpt", "Key Hungry", "gpt-6.1-sol", false).await;
    let page = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(!page.body.contains("class=\"fix\""));
    assert!(!has(&page.body, &tr.t("agents-status-key-invalid")));
    // The row shows the model runs use.
    assert!(page.body.contains("claude-sonnet-5-5"));
    assert!(!page.body.contains("gpt-6.1-sol"));
}

// ----- 介面呈現與資源限制 ---------------------------------------------------------

fn csp(resp: &Resp) -> BTreeMap<String, String> {
    resp.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .split(';')
        .filter_map(|d| {
            let d = d.trim();
            let (n, v) = d.split_once(' ').unwrap_or((d, ""));
            (!n.is_empty()).then(|| (n.to_owned(), v.trim().to_owned()))
        })
        .collect()
}

/// Scenario "字型只從同源載入".
#[tokio::test]
async fn acc_fonts_same_origin_only() {
    let h = Harness::new().await;
    let ws = h.workspace("Font Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    make_agent(&h, ws, "x", "X", "claude-sonnet-5-5", false).await;
    let pages = vec![
        ("landing", h.browser().get("/").await),
        ("login", h.browser().get("/console/login").await),
        ("overview", b.get(&format!("/console/w/{ws}")).await),
        ("agents", b.get(&format!("/console/w/{ws}/agents")).await),
        ("workspaces", b.get("/console/workspaces").await),
    ];
    for (name, page) in &pages {
        assert_eq!(page.status, StatusCode::OK, "{name}");
        let c = csp(page);
        assert_eq!(
            c.get("font-src").map(String::as_str),
            Some("'self'"),
            "{name}"
        );
        for (d, v) in &c {
            if d == "form-action" {
                continue;
            }
            assert!(
                !v.contains("http") && !v.contains('*') && !v.contains("data:"),
                "{name}: {d} {v}"
            );
        }
        // Every loaded resource (`src`, `<link href>`) stays on this
        // origin; plain navigation links (`<a href>`) are not resources.
        let mut urls: Vec<String> = Vec::new();
        for part in page.body.split(" src=\"").skip(1) {
            urls.push(part.split('"').next().unwrap().to_owned());
        }
        for tag in page.body.split("<link").skip(1) {
            let tag = tag.split('>').next().unwrap();
            if let Some(href) = tag.split("href=\"").nth(1) {
                urls.push(href.split('"').next().unwrap().to_owned());
            }
        }
        for url in &urls {
            assert!(
                url.starts_with('/') && !url.starts_with("//"),
                "{name}: external resource {url}"
            );
        }
        assert!(!page.body.contains("@import"), "{name}");
    }
    // The stylesheet's fonts come from this origin, served by the font route.
    let css = h.browser().get("/console/static/console.css").await;
    assert_eq!(css.status, StatusCode::OK);
    assert!(!css.body.contains("http://") && !css.body.contains("https://"));
    for part in css.body.split("url(").skip(1) {
        let url = part
            .split(')')
            .next()
            .unwrap()
            .trim_matches(|c| c == '"' || c == '\'');
        assert!(
            url.starts_with('/') && !url.starts_with("//"),
            "css url {url}"
        );
    }
    assert!(
        css.body
            .contains("/console/static/fonts/bricolage-grotesque.woff2")
    );
    let font = h
        .browser()
        .get("/console/static/fonts/bricolage-grotesque.woff2")
        .await;
    assert_eq!(font.status, StatusCode::OK);
    assert_eq!(font.headers[header::CONTENT_TYPE], "font/woff2");
    let cache = font.headers[header::CACHE_CONTROL].to_str().unwrap();
    assert!(
        cache.contains("immutable") && cache.contains("max-age="),
        "{cache}"
    );
    assert!(font.headers.contains_key(header::CONTENT_SECURITY_POLICY));
}

/// Scenario "手機寬度仍可登出": the account menu (the one control shown at
/// every width) carries both the language switch and sign-out.
#[tokio::test]
async fn acc_account_menu_has_language_and_logout() {
    let h = Harness::new().await;
    let ws = h.workspace("Phone Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(page.status, StatusCode::OK);
    let menu = account_menu(&page.body);
    assert!(
        menu.contains("action=\"/console/logout\""),
        "logout in menu"
    );
    assert!(
        menu.contains("action=\"/console/lang\""),
        "language in menu"
    );
    for lang in Lang::ALL {
        assert!(menu.contains(&format!("value=\"{}\"", lang.code())));
    }
    // A viewport meta so the phone layout applies.
    assert!(page.body.contains("name=\"viewport\""));
    // Signing out from that form works.
    let csrf = page.csrf();
    let resp = b.post("/console/logout", &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let again = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(again.status, StatusCode::SEE_OTHER);
    assert_eq!(again.location(), "/console/login");
}

/// Scenario "減少動態效果": the landing's stylesheet turns animation off
/// under `prefers-reduced-motion: reduce`, and the landing carries the
/// thread demo as static content.
#[tokio::test]
async fn acc_reduced_motion_disables_landing_animation() {
    let h = Harness::new().await;
    let landing = h.browser().get("/").await;
    assert_eq!(landing.status, StatusCode::OK);
    let links: Vec<String> = landing
        .body
        .split("rel=\"stylesheet\" href=\"")
        .skip(1)
        .map(|p| p.split('"').next().unwrap().to_owned())
        .collect();
    assert!(!links.is_empty());
    let mut css = String::new();
    for l in &links {
        css.push_str(&h.browser().get(l).await.body);
    }
    // Inline styles too.
    css.push_str(&landing.body);
    let idx = css
        .find("prefers-reduced-motion: reduce")
        .or_else(|| css.find("prefers-reduced-motion:reduce"))
        .expect("a prefers-reduced-motion rule");
    let block = &css[idx..(idx + 400).min(css.len())];
    assert!(
        block.contains("animation"),
        "rule disables animation: {block}"
    );
    // The demo thread is in the HTML (readable without animation).
    assert!(
        landing.body.contains("thread"),
        "landing has the thread demo"
    );
    assert!(!landing.body.contains("<script"));
}

// ----- 待核准的排程提案 (MODIFIED) ----------------------------------------------

async fn next_ev(
    rx: &mut tokio::sync::broadcast::Receiver<agents_scheduler::ProposalEvent>,
) -> agents_scheduler::ProposalEvent {
    tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("event in time")
        .expect("event")
}

/// Overview lists each pending proposal (requester, agent, summary,
/// expiry) with approve and a view link; the agent page shows it too.
#[tokio::test]
async fn acc_overview_lists_pending_proposals() {
    let h = Harness::new().await;
    let ws = h.workspace("Prop Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    make_agent(&h, ws, "scribe", "Scribe Agent", "claude-sonnet-5-5", false).await;
    let p = make_proposal(&h, ws, "scribe", "Collect standup notes every Tuesday").await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(page.status, StatusCode::OK);
    let body = &page.body;
    assert!(body.contains(ASKER), "requester");
    assert!(body.contains("Scribe Agent"), "agent");
    assert!(has(body, "Collect standup notes every Tuesday"), "summary");
    // Expires 24h after 2026-11-10 09:00 UTC.
    assert!(body.contains("2026-11-11 09:00"), "expiry");
    let approve = format!("/console/w/{ws}/agents/scribe/proposals/{}/approve", p.id);
    assert!(
        body.contains(&format!("action=\"{approve}\"")),
        "approve form"
    );
    assert!(body.contains("name=\"return\" value=\"overview\""));
    assert!(
        body.contains(&format!(
            "href=\"/console/w/{ws}/agents/scribe/schedules#proposals\""
        )),
        "view link"
    );
    // The agent page shows the agent's proposal.
    let agent_page = b
        .get(&format!("/console/w/{ws}/agents/scribe/schedules"))
        .await;
    assert!(agent_page.body.contains(&format!("action=\"{approve}\"")));
}

/// Scenarios "從總覽核准" and "在 console 核准".
#[tokio::test]
async fn acc_approve_from_overview() {
    let h = Harness::new().await;
    let ws = h.workspace("Approve Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    make_agent(&h, ws, "scribe", "Scribe Agent", "claude-sonnet-5-5", false).await;
    let p = make_proposal(&h, ws, "scribe", "Weekly digest please").await;
    let mut events = h.scheduler.proposal_events();
    let page = b.get(&format!("/console/w/{ws}")).await;
    let approve = format!("/console/w/{ws}/agents/scribe/proposals/{}/approve", p.id);
    assert!(page.body.contains(&approve));
    let resp = b
        .post(&approve, &page.csrf(), &[("return", "overview")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), format!("/console/w/{ws}"));

    let after = b.get(&format!("/console/w/{ws}")).await;
    assert!(has(&after.body, &tr.t("proposals-flash-approved")), "flash");
    assert!(!after.body.contains(&approve), "proposal gone from list");

    // Took effect like on the agent page.
    let stored = h.scheduler.service(ws).proposal(p.id).await.unwrap();
    assert_eq!(stored.status, ProposalStatus::Approved);
    assert_eq!(stored.decided_by.as_deref(), Some(OWNER));
    let schedules = h
        .store
        .tenant(ws)
        .list_schedules(akey(&h, ws, "scribe"))
        .await
        .unwrap();
    assert_eq!(schedules.len(), 1);
    // The Discord side gets the decision (thread reply, card update).
    let e = next_ev(&mut events).await;
    assert_eq!(e.tenant_id, ws);
    assert_eq!(e.proposal.id, p.id);
    assert_eq!(e.proposal.status, ProposalStatus::Approved);
    assert_eq!(e.source, DecisionSource::Console);
    assert_eq!(e.proposal.origin.thread_id.as_deref(), Some("thread-acc"));
}

/// D5: only the exact value `overview` returns to the overview; anything
/// else (including URLs) goes to the agent page.
#[tokio::test]
async fn acc_return_is_an_enum_not_a_url() {
    let h = Harness::new().await;
    let ws = h.workspace("Redirect Co", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    make_agent(&h, ws, "scribe", "Scribe Agent", "claude-sonnet-5-5", false).await;
    for value in [
        "https://evil.example/x",
        "//evil.example",
        "/console/workspaces",
        "OVERVIEW",
    ] {
        let p = make_proposal(&h, ws, "scribe", "Plan").await;
        let csrf = b.get(&format!("/console/w/{ws}")).await.csrf();
        let resp = b
            .post(
                &format!("/console/w/{ws}/agents/scribe/proposals/{}/approve", p.id),
                &csrf,
                &[("return", value)],
            )
            .await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{value}");
        let loc = resp.location();
        assert!(
            loc.starts_with(&format!("/console/w/{ws}/agents/scribe")),
            "{value} -> {loc}"
        );
    }
}

/// Scenario "其他 workspace 的提案": a real second tenant's proposal id.
#[tokio::test]
async fn acc_other_workspace_proposal_is_404() {
    let h = Harness::new().await;
    let ws = h.workspace("Home", OWNER).await;
    let theirs = h.workspace("Away", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    make_agent(&h, ws, "scribe", "Scribe Agent", "claude-sonnet-5-5", false).await;
    make_agent(
        &h,
        theirs,
        "scribe",
        "Away Scribe",
        "claude-sonnet-5-5",
        false,
    )
    .await;
    make_agent(&h, theirs, "solo", "Away Solo", "claude-sonnet-5-5", false).await;
    let p = make_proposal(&h, theirs, "scribe", "AWAY-SECRET-PROMPT").await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(!page.body.contains("AWAY-SECRET-PROMPT"));
    assert!(!page.body.contains("Away Scribe"));
    assert!(!page.body.contains(&p.id.to_string()));
    let csrf = page.csrf();
    for (path, ret) in [
        (
            format!("/console/w/{ws}/agents/scribe/proposals/{}/approve", p.id),
            "overview",
        ),
        (
            format!("/console/w/{ws}/agents/scribe/proposals/{}/approve", p.id),
            "",
        ),
        (
            format!("/console/w/{ws}/agents/scribe/proposals/{}/reject", p.id),
            "",
        ),
        (
            format!("/console/w/{ws}/agents/solo/proposals/{}/approve", p.id),
            "overview",
        ),
    ] {
        let resp = b.post(&path, &csrf, &[("return", ret)]).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{path}");
    }
    // Via the other workspace's URL: not a member, so not found either.
    let resp = b
        .post(
            &format!(
                "/console/w/{theirs}/agents/scribe/proposals/{}/approve",
                p.id
            ),
            &csrf,
            &[("return", "overview")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    let stored = h.scheduler.service(theirs).proposal(p.id).await.unwrap();
    assert_eq!(stored.status, ProposalStatus::Pending);
    assert!(
        h.store
            .tenant(theirs)
            .list_schedules(akey(&h, theirs, "scribe"))
            .await
            .unwrap()
            .is_empty()
    );
}
