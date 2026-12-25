//! Black-box acceptance tests (track F, round 2) for the workspace pages:
//! agent deletion cleanup, connectors and models, bot intent warning,
//! usage months and quota thresholds, language cookie fallback.
//!
//! Sources: web-console spec (管理 Agent / 刪除 Agent, 管理租戶設定, 查看用量,
//! 多語系介面), design D12 / D13, tasks 7.4–7.7.

mod acceptance_mt3_common;

use acceptance_mt3_common::*;
use agents_channel_discord::BotConnectionState;
use agents_core::{AgentId, ResourceLimits};
use agents_store::{AgentDefinition, NewSchedule};
use agents_web::console::{Lang, Tr};
use axum::http::StatusCode;
use chrono::{Duration, Utc};

fn en() -> Tr {
    Tr::new(Lang::En)
}

fn rec(key: agents_core::AgentKey, cost: u64) -> agents_store::UsageRecord {
    agents_store::UsageRecord {
        agent_key: key,
        conversation_id: None,
        run_id: agents_core::RunId::new(),
        provider: "anthropic".into(),
        model: MODEL_B.into(),
        input_tokens: 1,
        output_tokens: 1,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

// ===========================================================================
// 7.4 agents
// ===========================================================================

/// Spec 刪除 Agent: bindings, schedules, conversations and the working
/// directory are removed, usage is kept; a new agent reusing the ID starts
/// clean.
#[tokio::test]
async fn agent_delete_removes_everything_but_usage() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Writer", "writer").await;
    make_agent(&mut b, ws, "Keeper", "keeper").await;
    let spec = h.agent(ws, "writer").unwrap();
    let keeper = h.agent(ws, "keeper").unwrap();
    let t = h.store.tenant(ws);
    t.bind_channel("discord", "500000000000000001", spec.key, ALICE)
        .await
        .unwrap();
    t.bind_channel("discord", "500000000000000002", keeper.key, ALICE)
        .await
        .unwrap();
    t.create_schedule(
        spec.key,
        NewSchedule {
            cron: "0 9 * * *".into(),
            timezone: "UTC".into(),
            prompt: "daily".into(),
            channel_kind: "discord".into(),
            channel_key: "500000000000000001".into(),
            next_run_at: Utc::now() + Duration::hours(1),
            created_by: ALICE.into(),
        },
    )
    .await
    .unwrap();
    let conv = t
        .agent(spec.key)
        .await
        .unwrap()
        .create_conversation("discord", "500000000000000001")
        .await
        .unwrap();
    let _ = conv;
    t.record_usage(&rec(spec.key, 2_000_000)).await.unwrap();
    std::fs::create_dir_all(&spec.workspace_dir).unwrap();
    std::fs::write(spec.workspace_dir.join("notes.txt"), "private").unwrap();

    let p = format!("/console/w/{ws}/agents/writer/delete");
    let csrf = b.get(&p).await.csrf();
    let r = b.post(&p, &csrf, &[("confirm", "writer")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    assert!(h.agent(ws, "writer").is_none());
    assert!(
        t.list_channel_bindings(spec.key).await.unwrap().is_empty(),
        "bindings removed"
    );
    assert!(
        t.channel_binding("discord", "500000000000000001")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        t.list_schedules(spec.key).await.unwrap().is_empty(),
        "schedules removed"
    );
    assert!(t.agent(spec.key).await.is_err(), "agent data gone");
    assert!(!spec.workspace_dir.exists(), "working directory removed");
    // Others untouched.
    assert_eq!(t.list_channel_bindings(keeper.key).await.unwrap().len(), 1);
    assert!(h.agent(ws, "keeper").is_some());
    // Usage kept.
    let now = Utc::now();
    let sum = t
        .usage_summary(None, now - Duration::days(40), now + Duration::days(40))
        .await
        .unwrap();
    assert_eq!(sum.cost_micros, 2_000_000);

    // Recreating the ID gives a fresh agent.
    make_agent(&mut b, ws, "Writer Again", "writer").await;
    let again = h.agent(ws, "writer").unwrap();
    assert_ne!(again.key, spec.key);
    assert!(!again.workspace_dir.join("notes.txt").exists());
    assert!(
        t.agent(again.key)
            .await
            .unwrap()
            .active_conversation("discord", "500000000000000001")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        t.channel_binding("discord", "500000000000000001")
            .await
            .unwrap()
            .is_none()
    );
}

/// The Google Drive connector cannot be switched on when the platform has
/// no Google configuration, even with a crafted form.
#[tokio::test]
async fn gdrive_cannot_be_enabled_when_unconfigured() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let mut f = agent_form("Drive", "drive", MODEL_B);
    f.push(("connectors", "gdrive"));
    let r = b
        .submit(
            &format!("/console/w/{ws}/agents/new"),
            &format!("/console/w/{ws}/agents"),
            &f,
        )
        .await;
    if r.status == StatusCode::SEE_OTHER {
        let a = h.agent(ws, "drive").unwrap();
        assert!(!a.has_connector("gdrive"), "gdrive enabled without config");
    } else {
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(h.agent(ws, "drive").is_none());
    }
}

/// Saving an agent whose model left the catalog requires picking an
/// available one; a crafted unpriced model is refused on edit too.
#[tokio::test]
async fn unavailable_model_cannot_be_saved() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.directory
        .create(
            ws,
            AgentDefinition {
                slug: AgentId::new("legacy").unwrap(),
                name: "Legacy".into(),
                model: "claude-retired-1".into(),
                effort: Default::default(),
                network: Default::default(),
                instructions: String::new(),
                connectors: vec![],
                resources: None::<ResourceLimits>,
                disabled: false,
            },
        )
        .await
        .unwrap();
    let mut b = h.login(ALICE, "Alice").await;
    let edit = format!("/console/w/{ws}/agents/legacy");
    let page = b.get(&edit).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        !page.body.contains("value=\"claude-retired-1\""),
        "retired model is not offered in the dropdown"
    );
    // MODEL_A is in the catalog but needs the workspace's Anthropic key.
    for model in ["claude-retired-1", "gpt-free-lunch", MODEL_A] {
        let r = b
            .post(
                &edit,
                &page.csrf(),
                &agent_form("Legacy Renamed", "legacy", model),
            )
            .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{model}");
    }
    let a = h.agent(ws, "legacy").unwrap();
    assert_eq!(a.name, "Legacy");
    let r = b
        .post(
            &edit,
            &page.csrf(),
            &agent_form("Legacy Renamed", "legacy", MODEL_B),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(h.agent(ws, "legacy").unwrap().model, MODEL_B);
}

/// Multi-byte instructions are limited by characters, not bytes: 32,000
/// CJK characters are accepted.
#[tokio::test]
async fn instructions_limit_counts_characters() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let ok = "字".repeat(32_000);
    let over = "字".repeat(32_001);
    let mut f = agent_form("Han", "han", MODEL_B);
    f.retain(|(k, _)| *k != "instructions");
    let mut f_over = f.clone();
    f_over.push(("instructions", &over));
    let r = b
        .submit(
            &format!("/console/w/{ws}/agents/new"),
            &format!("/console/w/{ws}/agents"),
            &f_over,
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    f.push(("instructions", &ok));
    let r = b
        .submit(
            &format!("/console/w/{ws}/agents/new"),
            &format!("/console/w/{ws}/agents"),
            &f,
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        h.agent(ws, "han").unwrap().instructions.chars().count(),
        32_000
    );
}

/// Resource fields that are not numbers are validation errors (422), not
/// server errors, and nothing is created.
#[tokio::test]
async fn malformed_resource_values_are_422() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    for (field, value) in [
        ("cpus", "NaN"),
        ("cpus", "inf"),
        ("cpus", "0"),
        ("memory_mb", "lots"),
        ("memory_mb", "-5"),
        ("pids", "1e9"),
        ("pids", "0"),
    ] {
        let mut f = agent_form("R", "res", MODEL_B);
        f.push((field, value));
        let r = b
            .submit(
                &format!("/console/w/{ws}/agents/new"),
                &format!("/console/w/{ws}/agents"),
                &f,
            )
            .await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}={value}"
        );
    }
    assert!(h.agent(ws, "res").is_none());
}

// ===========================================================================
// 7.5 bot
// ===========================================================================

/// A bot registered without the Message Content intent shows the
/// intent_missing status and the warning on the bot page and overview,
/// even before the gateway reports anything.
#[tokio::test]
async fn bot_without_intent_shows_warning() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/bot");
    let token = bot_token("In70");
    h.fake_bot(&token, "310000000000000070", "deaf-bot", false);
    let r = b.submit(&p, &p, &[("token", &token)]).await;
    assert!(
        r.status == StatusCode::SEE_OTHER || r.status == StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        r.status
    );
    h.set_bot_state(ws, BotConnectionState::Connecting, &[]);
    let page = b.get(&p).await;
    assert!(
        shows(&page.body, &en().t("bot-status-intent")),
        "intent_missing status on the bot page"
    );
    assert!(!page.body.contains(&token));
    let ov = b.get(&format!("/console/w/{ws}")).await;
    assert!(
        shows(&ov.body, &en().t("alert-intent-missing-title")),
        "intent warning on the overview"
    );
}

/// An empty or obviously malformed token is refused without calling
/// Discord and without echoing it.
#[tokio::test]
async fn blank_or_malformed_token_is_refused() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/bot");
    for t in [
        "",
        "   ",
        "short",
        "has spaces in the middle of it padded out",
    ] {
        let r = b.submit(&p, &p, &[("token", t)]).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{t:?}");
        if t.trim().len() > 4 {
            assert!(!r.body.contains(t.trim()), "token echoed");
        }
    }
    assert!(h.store.tenant(ws).bot().await.unwrap().is_none());
}

/// Replacing the bot token keeps showing only the new token's last 4 and
/// emits BotChanged again.
#[tokio::test]
async fn replacing_the_token_shows_only_the_new_mask() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/bot");
    let t1 = bot_token("Aa11");
    let t2 = bot_token("Zz99");
    h.fake_bot(&t1, "310000000000000071", "bot-one", true);
    h.fake_bot(&t2, "310000000000000072", "bot-two", true);
    assert_eq!(
        b.submit(&p, &p, &[("token", &t1)]).await.status,
        StatusCode::SEE_OTHER
    );
    let n = h.events().len();
    assert_eq!(
        b.submit(&p, &p, &[("token", &t2)]).await.status,
        StatusCode::SEE_OTHER
    );
    assert!(h.events().len() > n, "replacement emits an event");
    let page = b.get(&p).await;
    assert!(page.body.contains("Zz99"));
    assert!(page.body.contains("bot-two"));
    assert!(!page.body.contains("Aa11"), "old mask gone");
    assert!(!page.body.contains(&t2));
}

// ===========================================================================
// 7.6 usage
// ===========================================================================

/// Past months show the month total only (no quota, no remaining amount);
/// numbers come from this workspace only.
#[tokio::test]
async fn past_month_shows_total_only() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let other = h.ws("Rival", CAROL).await;
    let mut b = h.login(ALICE, "Alice").await;
    let mut c = h.login(CAROL, "Carol").await;
    make_agent(&mut b, ws, "Alpha", "alpha").await;
    make_agent(&mut c, other, "Rival Agent", "rival").await;
    let ka = h.agent(ws, "alpha").unwrap().key;
    let kr = h.agent(other, "rival").unwrap().key;
    h.store
        .tenant(ws)
        .record_usage(&rec(ka, 7_250_000))
        .await
        .unwrap();
    h.store
        .tenant(other)
        .record_usage(&rec(kr, 66_660_000))
        .await
        .unwrap();
    h.store
        .operator()
        .set_monthly_quota(ws, Some(40_000_000))
        .await
        .unwrap();
    // billing-accounts: anchor the paying account on the 1st so cycles
    // follow UTC months.
    let account = h.store.operator().payer_account(ws).await.unwrap().unwrap();
    assert!(
        h.store
            .billing()
            .set_anchor(account, 1, Utc::now())
            .await
            .unwrap()
    );
    // Move the console a month ahead: the recorded usage is now last month.
    let now = Utc::now();
    let past = now.format("%Y-%m").to_string();
    h.clock
        .set(agents_store::usage::next_month_start(now) + Duration::days(2));
    // The old session idled out during the jump; sign in again.
    let mut b = h.login(ALICE, "Alice").await;

    let cur = b.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(cur.status, StatusCode::OK);
    assert!(cur.body.contains("$40.00"), "current month shows the quota");
    assert!(
        !cur.body.contains("$7.25"),
        "last month's cost not in this month"
    );

    // Periods are the account's cycles, named by their start date.
    let past_key = h
        .store
        .billing()
        .cycles(account, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.starts_at)
        .find(|s| s.format("%Y-%m").to_string() == past)
        .unwrap()
        .format("%Y-%m-%d")
        .to_string();
    let r = b.get(&format!("/console/w/{ws}/usage?month={past}")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("$7.25"), "past month total");
    assert!(
        shows(
            &r.body,
            &en().t2("usage-month-total", "month", &past_key, "amount", "$7.25")
        ),
        "month total line"
    );
    assert!(!r.body.contains("$40.00"), "no quota for past months");
    assert!(!r.body.contains("$32.75"), "no remaining for past months");
    for leak in ["$66.66", "Rival Agent"] {
        assert!(!r.body.contains(leak), "{leak}");
    }
}

/// Bad or out-of-range `month` values never fail the page or reveal data.
#[tokio::test]
async fn invalid_month_values_are_handled() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    for m in [
        "1999-01",
        "2999-12",
        "2026-00",
        "2026-13",
        "garbage",
        "2026-1",
        "%00",
        "9999999999-01",
    ] {
        let r = b.get(&format!("/console/w/{ws}/usage?month={m}")).await;
        assert_eq!(r.status, StatusCode::OK, "month={m}");
    }
}

/// Quota thresholds at HTTP level: 79 % no warning, 80 % warning, exactly
/// 100 % exhausted (spec 額度: 剛好等於額度 counts as reached).
#[tokio::test]
async fn quota_thresholds_on_usage_page() {
    for (spent, want_warning, want_exhausted) in [
        (7_900_000u64, false, false),
        (8_000_000, true, false),
        (10_000_000, false, true),
    ] {
        let h = H::new().await;
        let ws = h.ws("Acme", ALICE).await;
        let mut b = h.login(ALICE, "Alice").await;
        make_agent(&mut b, ws, "A", "a").await;
        let k = h.agent(ws, "a").unwrap().key;
        h.store
            .operator()
            .set_monthly_quota(ws, Some(10_000_000))
            .await
            .unwrap();
        h.store
            .tenant(ws)
            .record_usage(&rec(k, spent))
            .await
            .unwrap();
        h.clock.set(Utc::now());
        let r = b.get(&format!("/console/w/{ws}/usage")).await;
        assert_eq!(r.status, StatusCode::OK);
        let pct = spent * 100 / 10_000_000;
        let warning = shows(
            &r.body,
            &en().n("alert-quota-warning-title", "percent", pct),
        );
        let exhausted = shows(&r.body, &en().t("alert-quota-exhausted-title"));
        assert_eq!(warning, want_warning, "spent {spent}: warning");
        assert_eq!(exhausted, want_exhausted, "spent {spent}: exhausted");
    }
}

// ===========================================================================
// 7.7 language selection
// ===========================================================================

/// An unsupported `lang` cookie value is ignored: Accept-Language decides.
#[tokio::test]
async fn unsupported_lang_cookie_falls_back() {
    let h = H::new().await;
    for (cookie, accept, want) in [
        ("fr", Some("ja"), "ja"),
        ("<script>", Some("zh-TW"), "zh-Hant"),
        ("", None, "en"),
        ("ja", Some("zh-TW"), "ja"),
        ("zh-Hant", Some("ja"), "zh-Hant"),
    ] {
        let mut b = h.browser();
        if !cookie.is_empty() {
            b.cookies.insert("lang".into(), cookie.into());
        }
        b.accept_language = accept.map(str::to_owned);
        let r = b.get("/console/login").await;
        assert_eq!(r.status, StatusCode::OK);
        assert!(
            r.html_lang().eq_ignore_ascii_case(want),
            "cookie {cookie:?} accept {accept:?}: {}",
            r.html_lang()
        );
        assert!(!r.body.contains("<script>\""), "cookie value reflected");
    }
}

/// Switching to each supported language sets a cookie that the next page
/// honours, signed in, overriding the browser preference.
#[tokio::test]
async fn switch_to_each_language_signed_in() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    b.accept_language = Some("fr-FR".into());
    let page = format!("/console/w/{ws}/agents");
    for (code, lang) in [
        ("ja", Lang::Ja),
        ("zh-Hant", Lang::ZhHant),
        ("en", Lang::En),
    ] {
        let csrf = b.get(&page).await.csrf();
        let r = b
            .post("/console/lang", &csrf, &[("lang", code), ("next", &page)])
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
        assert_eq!(r.location(), page);
        let r = b.get(&page).await;
        assert!(r.html_lang().eq_ignore_ascii_case(code), "{code}");
        assert!(shows(&r.body, &Tr::new(lang).t("nav-agents")), "{code}");
    }
}

/// Editing a disabled agent keeps it disabled; changing its ID keeps its
/// identity (key, directory) and the old ID stops resolving.
#[tokio::test]
async fn edit_keeps_state_and_identity() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Writer", "writer").await;
    let before = h.agent(ws, "writer").unwrap();
    let edit = format!("/console/w/{ws}/agents/writer");
    let r = b.submit(&edit, &format!("{edit}/disable"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = b
        .submit(&edit, &edit, &agent_form("Author", "author", MODEL_B))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(h.agent(ws, "writer").is_none());
    let after = h.agent(ws, "author").expect("new ID resolves");
    assert_eq!(after.key, before.key);
    assert_eq!(after.workspace_dir, before.workspace_dir);
    assert!(after.disabled, "editing must not re-enable");
    assert_eq!(b.get(&edit).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        b.get(&format!("/console/w/{ws}/agents/author"))
            .await
            .status,
        StatusCode::OK
    );
}

/// The overview flags enabled agents that run with an invalid workspace
/// key; disabled ones, and agents on the platform model, do not raise the
/// banner (platform-fixed-model D5).
#[tokio::test]
async fn overview_flags_invalid_key_agents() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let def = |slug: &str, model: &str, disabled: bool| AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: model.into(),
        effort: Default::default(),
        network: Default::default(),
        instructions: String::new(),
        connectors: vec![],
        resources: None::<ResourceLimits>,
        disabled,
    };
    h.add_key(ws, agents_store::KeyProvider::OpenAi, true).await;
    h.directory
        .create(ws, def("sleepy", "gpt-6.1-sol", true))
        .await
        .unwrap();
    h.directory
        .create(ws, def("retired", "claude-retired-1", false))
        .await
        .unwrap();
    let mut b = h.login(ALICE, "Alice").await;
    let title = en().n("alert-key-invalid-title", "count", 1u64);
    let r = b.get(&format!("/console/w/{ws}")).await;
    assert!(
        !shows(&r.body, &title),
        "disabled or platform agent raised the banner"
    );
    h.directory
        .create(ws, def("broken", "gpt-6.1-sol", false))
        .await
        .unwrap();
    let r = b.get(&format!("/console/w/{ws}")).await;
    assert!(shows(&r.body, &title), "banner for the enabled agent");
    assert!(r.body.contains(&format!("/console/w/{ws}/agents/broken")));
}

/// Re-checking without a registered bot is handled (no server error) and
/// registers nothing.
#[tokio::test]
async fn recheck_without_bot_is_harmless() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/bot");
    let r = b.submit(&p, &format!("{p}/recheck"), &[]).await;
    assert!(!r.status.is_server_error(), "{}", r.status);
    assert!(h.store.tenant(ws).bot().await.unwrap().is_none());
}

/// Allowing and removing a server notify the runtime (the bot re-registers
/// its commands).
#[tokio::test]
async fn server_changes_emit_events() {
    use agents_web::console::ConsoleEvent;
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/servers");
    let csrf = b.get(&p).await.csrf();
    let r = b
        .post(&p, &csrf, &[("guild_id", "400000000000000041")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(h.events().contains(&ConsoleEvent::GuildsChanged(ws)));
    let n = h.events().len();
    let rp = format!("{p}/400000000000000041/remove");
    let page = b.get(&rp).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(h.events().len(), n, "confirmation page changes nothing");
    let r = b.post(&rp, &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(h.events()[n..].contains(&ConsoleEvent::GuildsChanged(ws)));
    assert!(h.store.tenant(ws).guilds().await.unwrap().is_empty());
}
