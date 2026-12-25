//! Black-box acceptance tests (track F, round 1) for i18n, secret hygiene
//! and the workspace pages: agents, bot, servers, usage, workspace
//! deletion, overview.
//!
//! Sources: web-console spec (多語系介面, 管理 Agent, 管理租戶設定, 查看用量),
//! tenant-management spec (登記租戶的 Discord bot, 刪除租戶), design D12 / D13,
//! tasks 7.4–7.7, 7.9.

mod acceptance_mt3_common;

use std::collections::BTreeSet;

use acceptance_mt3_common::*;
use agents_channel_discord::BotConnectionState;
use agents_core::{AgentId, ResourceLimits, TenantId};
use agents_store::AgentDefinition;
use agents_tenancy::TenantEvent;
use agents_web::console::{Clock, ConsoleEvent, Lang, Tr};
use axum::http::StatusCode;
use chrono::Duration;

fn en() -> Tr {
    Tr::new(Lang::En)
}

// ===========================================================================
// 7.7 i18n (web-console 多語系介面)
// ===========================================================================

async fn lang_for(h: &H, accept: Option<&str>) -> String {
    let mut b = h.browser();
    b.accept_language = accept.map(str::to_owned);
    let r = b.get("/console/login").await;
    assert_eq!(r.status, StatusCode::OK);
    r.html_lang()
}

/// Scenarios 依瀏覽器語言顯示 / 中文變體 / 不支援的語系, plus weights.
#[tokio::test]
async fn accept_language_negotiation() {
    let h = H::new().await;
    let cases: &[(Option<&str>, &str)] = &[
        (Some("ja-JP,ja;q=0.9,en;q=0.8"), "ja"),
        (Some("zh-CN"), "zh-Hant"),
        (Some("zh-TW"), "zh-Hant"),
        (Some("zh-Hans-CN,zh;q=0.9"), "zh-Hant"),
        (Some("zh"), "zh-Hant"),
        (Some("fr-FR,de"), "en"),
        (Some("fr-FR, de;q=0.5"), "en"),
        (None, "en"),
        // Highest weight wins, not header order.
        (Some("en;q=0.3, ja;q=0.9"), "ja"),
        (Some("fr, en;q=0.2, zh-TW;q=0.8"), "zh-Hant"),
        // q=0 means "not acceptable".
        (Some("ja;q=0, en"), "en"),
    ];
    for (accept, want) in cases {
        let got = lang_for(&h, *accept).await;
        assert!(
            got.eq_ignore_ascii_case(want),
            "Accept-Language {accept:?}: got {got}, want {want}"
        );
    }
}

/// Japanese pages actually use the Japanese copy.
#[tokio::test]
async fn japanese_browser_sees_japanese_copy() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    b.accept_language = Some("ja-JP,ja;q=0.9,en;q=0.8".into());
    let r = b.get(&format!("/console/w/{ws}/agents")).await;
    assert_eq!(r.html_lang(), "ja");
    let ja = Tr::new(Lang::Ja);
    assert!(shows(&r.body, &ja.t("nav-agents")));
    assert_ne!(ja.t("nav-usage"), en().t("nav-usage"));
    assert!(shows(&r.body, &ja.t("nav-usage")));
    assert!(!shows(&r.body, &en().t("nav-usage")));
}

/// Scenario 手動切換語系: a Japanese browser switches to English; the choice
/// wins over Accept-Language and persists (also after signing in).
#[tokio::test]
async fn manual_switch_wins_and_persists() {
    let h = H::new().await;
    let mut b = h.browser();
    b.accept_language = Some("ja-JP,ja;q=0.9".into());
    let page = b.get("/console/login").await;
    assert_eq!(page.html_lang(), "ja");
    let r = b
        .post(
            "/console/lang",
            &page.csrf(),
            &[("lang", "en"), ("next", "/console/login")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), "/console/login");
    let lang_cookie = r
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("lang="))
        .expect("language cookie");
    assert!(
        lang_cookie.contains("Max-Age="),
        "persistent: {lang_cookie}"
    );
    assert_eq!(b.get("/console/login").await.html_lang(), "en");
    // Later visit, still Japanese browser.
    let mut later = h.browser();
    later.accept_language = Some("ja".into());
    later.cookies = b.cookies.clone();
    assert_eq!(later.get("/console/login").await.html_lang(), "en");
    // After signing in too.
    let ws = h.ws("Acme", ALICE).await;
    let r = later.sign_in(&h, ALICE, "Alice").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        later.get(&format!("/console/w/{ws}")).await.html_lang(),
        "en"
    );
}

/// The language switch needs a valid CSRF token, ignores unknown values and
/// never redirects off-site.
#[tokio::test]
async fn language_switch_is_guarded() {
    let h = H::new().await;
    let mut b = h.browser();
    let page = b.get("/console/login").await;
    // No CSRF → no cookie.
    let r = b
        .post_with(
            "/console/lang",
            &[("lang", "ja"), ("next", "/console/login")],
            &[(axum::http::header::ORIGIN, ORIGIN)],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(!b.cookies.contains_key("lang"));
    // Unknown language → no cookie.
    let r = b
        .post(
            "/console/lang",
            &page.csrf(),
            &[("lang", "xx-evil"), ("next", "/console/login")],
        )
        .await;
    assert!(!b.cookies.contains_key("lang"), "{:?}", r.set_cookies());
    // Off-site next targets are not followed.
    for next in [
        "https://evil.example/",
        "//evil.example/console",
        "/\\evil.example",
        "javascript:alert(1)",
    ] {
        let r = b
            .post(
                "/console/lang",
                &page.csrf(),
                &[("lang", "ja"), ("next", next)],
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
        let loc = r.location();
        assert!(
            loc.starts_with('/') && !loc.starts_with("//"),
            "{next} → {loc}"
        );
        assert!(!loc.contains("evil"), "{next} → {loc}");
    }
}

/// Scenario 表單錯誤依語系顯示: duplicate agent ID in Traditional Chinese
/// (and Japanese).
#[tokio::test]
async fn form_errors_follow_language() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    assert_eq!(
        make_agent(&mut b, ws, "Writer", "writer").await.status,
        StatusCode::SEE_OTHER
    );
    for (accept, lang) in [("zh-TW", Lang::ZhHant), ("ja", Lang::Ja)] {
        b.accept_language = Some(accept.into());
        let r = make_agent(&mut b, ws, "Writer 2", "writer").await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
        let want = Tr::new(lang).t1("agents-error-slug-taken", "slug", "writer");
        assert!(shows(&r.body, &want), "{accept}: {want}");
        assert!(!shows(
            &r.body,
            &en().t1("agents-error-slug-taken", "slug", "writer")
        ));
    }
}

fn ftl_keys(src: &str) -> BTreeSet<String> {
    src.lines()
        .filter(|l| !l.starts_with(' ') && !l.starts_with('#') && !l.starts_with('\t'))
        .filter_map(|l| l.split_once('=').map(|(k, _)| k.trim().to_owned()))
        .filter(|k| !k.is_empty() && !k.contains(' ') && !k.starts_with('['))
        .collect()
}

fn read(rel: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// The three locales have identical key sets and match the approved UX
/// copy deck.
#[test]
fn locales_have_identical_keys_and_match_ux_deck() {
    let en = ftl_keys(&read("locales/en/console.ftl"));
    assert!(en.len() > 400, "en has {} keys", en.len());
    for lang in ["zh-Hant", "ja"] {
        let k = ftl_keys(&read(&format!("locales/{lang}/console.ftl")));
        let missing: Vec<_> = en.difference(&k).collect();
        let extra: Vec<_> = k.difference(&en).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{lang}: missing {missing:?} extra {extra:?}"
        );
    }
    for lang in ["en", "zh-Hant", "ja"] {
        let ours = ftl_keys(&read(&format!("locales/{lang}/console.ftl")));
        let deck = ftl_keys(&read(&format!(
            "../../docs/console-ux/locales/{lang}/console.ftl"
        )));
        assert_eq!(ours, deck, "{lang} differs from docs/console-ux");
    }
}

/// Every message key literally referenced by templates or console code
/// exists in English (and so in all locales).
#[test]
fn referenced_keys_exist() {
    let en = ftl_keys(&read("locales/en/console.ftl"));
    let mut sources = Vec::new();
    for dir in ["templates/console", "src/console", "src/console/chat"] {
        let d = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(dir);
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if !p.is_file() {
                continue;
            }
            let src = std::fs::read_to_string(&p).unwrap();
            // Unit tests inside the module may use made-up keys on purpose.
            let src = match src.find("#[cfg(test)]") {
                Some(i) => src[..i].to_owned(),
                None => src,
            };
            sources.push((p.display().to_string(), src));
        }
    }
    let callers = [
        ".t(\"",
        ".t1(\"",
        ".t2(\"",
        ".t3(\"",
        ".n(\"",
        ".n2(\"",
        "Message::new(\"",
    ];
    let mut missing = BTreeSet::new();
    let mut seen = 0;
    for (file, src) in &sources {
        if file.ends_with("tests.rs") {
            continue;
        }
        for c in callers {
            let mut rest = src.as_str();
            while let Some(i) = rest.find(c) {
                rest = &rest[i + c.len()..];
                let key: String = rest
                    .chars()
                    .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
                    .collect();
                if rest[key.len()..].starts_with('"') && !key.is_empty() {
                    seen += 1;
                    if !en.contains(&key) {
                        missing.insert(format!("{key} ({file})"));
                    }
                }
            }
        }
    }
    assert!(seen > 100, "only {seen} references found");
    assert!(missing.is_empty(), "missing keys: {missing:?}");
}

// ===========================================================================
// Secrets never leak (responses, logs, database)
// ===========================================================================

/// Runs sign-in, invite redemption, bot registration (bad then good), page
/// views and logout; returns the secrets involved.
struct Secrets {
    session: String,
    pre: String,
    csrf: String,
    codes: Vec<String>,
    invite: String,
    bot_tokens: Vec<String>,
}

async fn busy_session(h: &H, b: &mut B) -> Secrets {
    let page = b.get("/console/login").await;
    let pre = b.cookies.get(PRE_COOKIE).cloned().unwrap();
    let r = b.post("/console/auth/discord", &page.csrf(), &[]).await;
    let state = url::Url::parse(&r.location())
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let code = format!("acc-code-secret-{}", rand_suffix());
    h.discord
        .codes
        .lock()
        .unwrap()
        .insert(code.clone(), (ALICE.into(), "Alice".into()));
    let r = b
        .get(&format!("/console/auth/callback?code={code}&state={state}"))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let session = b.session().unwrap();

    // A failed exchange too (unknown code).
    let mut other = h.browser();
    let st = other.begin_login().await;
    let bad_code = format!("acc-code-unknown-{}", rand_suffix());
    let r = other
        .get(&format!(
            "/console/auth/callback?code={bad_code}&state={st}"
        ))
        .await;
    assert!(r.status.is_server_error() || r.status.is_client_error());
    b.bodies.lock().unwrap().extend(other.all_bodies());

    let inv = h.store.operator().create_invite(None).await.unwrap();
    let invite = inv.code.expose().to_owned();
    // A wrong code that resembles the real one, then the real one.
    let near = format!("{invite}X");
    let r = b
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", &near), ("name", "W")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let r = b
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", &invite), ("name", "W")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let ws = h.store.operator().tenants_of_user(ALICE).await.unwrap()[0]
        .tenant
        .id;

    let bad = bot_token("Bad1");
    let good = bot_token("Gd77");
    let good2 = bot_token("Gd88");
    h.fake_bot(&good, "310000000000000077", "secret-bot", true);
    h.fake_bot(&good2, "310000000000000088", "secret-bot-2", false);
    let bot = format!("/console/w/{ws}/bot");
    let csrf = b.get(&bot).await.csrf();
    for t in [&bad, &good, &good2] {
        let _ = b.post(&bot, &csrf, &[("token", t)]).await;
    }
    for p in [
        "",
        "/setup",
        "/bot",
        "/bot/remove",
        "/servers",
        "/settings",
        "/members",
        "/usage",
    ] {
        let _ = b.get(&format!("/console/w/{ws}{p}")).await;
    }
    let _ = b.post(&format!("{bot}/recheck"), &csrf, &[]).await;
    let _ = b.post("/console/logout", &csrf, &[]).await;
    Secrets {
        session,
        pre,
        csrf,
        codes: vec![code, bad_code],
        invite,
        bot_tokens: vec![bad, good, good2],
    }
}

fn secret_list(s: &Secrets) -> Vec<(String, String)> {
    let mut v = vec![
        ("session id".to_owned(), s.session.clone()),
        ("client secret".to_owned(), CLIENT_SECRET.to_owned()),
        ("invite code".to_owned(), s.invite.clone()),
    ];
    for c in &s.codes {
        v.push(("oauth code".into(), c.clone()));
        v.push(("access token".into(), access_token_for(c)));
        v.push(("refresh token".into(), format!("acc-refresh-{c}")));
    }
    for t in &s.bot_tokens {
        v.push(("bot token".into(), t.clone()));
        v.push(("bot token prefix".into(), t[..40].to_owned()));
    }
    v
}

#[tokio::test]
async fn no_secret_in_responses_or_logs() {
    let logs = Logs::default();
    let _g = logs.install();
    let h = H::new().await;
    let mut b = h.browser();
    let s = busy_session(&h, &mut b).await;
    let bodies = b.all_bodies();
    assert!(bodies.len() > 15);
    let log = logs.text();
    assert!(!log.is_empty(), "logs were captured");
    let mut leaks = Vec::new();
    for (what, secret) in secret_list(&s) {
        for body in &bodies {
            if let Some(i) = body.find(&secret) {
                let start = body[..i].char_indices().rev().nth(80).map_or(0, |(j, _)| j);
                leaks.push(format!(
                    "{what} in a response body: …{}…",
                    &body[start..(i + secret.len()).min(body.len())]
                ));
                break;
            }
        }
        if log.contains(&secret) {
            leaks.push(format!("{what} in the log"));
        }
    }
    for (what, secret) in [("CSRF token", &s.csrf), ("pre-session cookie", &s.pre)] {
        if log.contains(secret.as_str()) {
            leaks.push(format!("{what} in the log"));
        }
    }
    // The pre-session cookie never appears in a page either.
    if bodies.iter().any(|b| b.contains(&s.pre)) {
        leaks.push("pre-session cookie in a page".into());
    }
    assert!(leaks.is_empty(), "secrets leaked:\n{}", leaks.join("\n"));
}

/// A sign-in rejected for its state (e.g. a callback link opened in another
/// browser) must not echo the still-unused OAuth code or the state into the
/// page (e.g. in the language switcher's return path).
#[tokio::test]
async fn rejected_callback_page_does_not_echo_code_or_state() {
    let h = H::new().await;
    let mut a = h.browser();
    let state = a.begin_login().await;
    let code = format!("acc-code-unused-{}", rand_suffix());
    h.discord
        .codes
        .lock()
        .unwrap()
        .insert(code.clone(), (ALICE.into(), "Alice".into()));
    let mut other = h.browser();
    other.get("/console/login").await;
    let r = other
        .get(&format!("/console/auth/callback?code={code}&state={state}"))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(
        !r.body.contains(&code),
        "unused OAuth code echoed into the page"
    );
    assert!(!r.body.contains(&state), "OAuth state echoed into the page");
}

/// The database file holds none of: session id, OAuth code / tokens, client
/// secret, invite code, bot token.
#[tokio::test]
async fn no_plaintext_secret_in_database_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("agents.db");
    let h = H::with(Opts {
        db_file: Some(&db),
        support_url: None,
    })
    .await;
    let mut b = h.browser();
    let s = busy_session(&h, &mut b).await;
    let mut bytes = Vec::new();
    for e in std::fs::read_dir(dir.path()).unwrap() {
        bytes.extend(std::fs::read(e.unwrap().path()).unwrap());
    }
    assert!(bytes.len() > 4096);
    let hay = String::from_utf8_lossy(&bytes);
    for (what, secret) in secret_list(&s) {
        assert!(!hay.contains(&secret), "{what} stored in plaintext");
    }
}

// ===========================================================================
// 7.4 agents
// ===========================================================================

#[tokio::test]
async fn model_dropdown_offers_only_the_platform_model_without_keys() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let r = b.get(&format!("/console/w/{ws}/agents/new")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains(&format!("value=\"{MODEL_B}\"")));
    assert!(!r.body.contains(&format!("value=\"{MODEL_A}\"")));
    assert!(!r.body.contains("claude-haiku"));
    // Submitting a model outside the list is refused.
    let r = b
        .submit(
            &format!("/console/w/{ws}/agents/new"),
            &format!("/console/w/{ws}/agents"),
            &agent_form("X", "xagent", "claude-haiku-4-5"),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(h.agent(ws, "xagent").is_none());
}

#[tokio::test]
async fn agent_field_validation() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let newp = format!("/console/w/{ws}/agents/new");
    let post = format!("/console/w/{ws}/agents");
    let max = "x".repeat(32_000);
    let over = "x".repeat(32_001);
    let mk = |slug: &'static str, extra: Vec<(&'static str, String)>| {
        let mut f: Vec<(&str, String)> = agent_form("Name", slug, MODEL_B)
            .into_iter()
            .map(|(k, v)| (k, v.to_owned()))
            .collect();
        for (k, v) in extra {
            f.retain(|(kk, _)| *kk != k);
            f.push((k, v));
        }
        f
    };
    let bad: Vec<(&str, Vec<(&str, String)>)> = vec![
        (
            "instructions 32,001",
            mk("a1", vec![("instructions", over.clone())]),
        ),
        ("cpus over max", mk("a2", vec![("cpus", "4".into())])),
        (
            "memory over max",
            mk("a3", vec![("memory_mb", "4096".into())]),
        ),
        ("pids over max", mk("a4", vec![("pids", "100000".into())])),
        ("cpus negative", mk("a5", vec![("cpus", "-1".into())])),
        (
            "slug with spaces",
            mk("a6", vec![("slug", "has space".into())]),
        ),
        (
            "slug uppercase/slash",
            mk("a7", vec![("slug", "../etc".into())]),
        ),
        ("empty name", mk("a8", vec![("name", "".into())])),
    ];
    for (what, fields) in &bad {
        let f: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let r = b.submit(&newp, &post, &f).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{what}");
    }
    assert!(
        h.directory.list(ws).is_empty(),
        "no invalid agent was created"
    );
    // Boundaries are accepted.
    let ok = mk(
        "edge",
        vec![
            ("instructions", max.clone()),
            ("cpus", "2".into()),
            ("memory_mb", "2048".into()),
            ("pids", "512".into()),
        ],
    );
    let f: Vec<(&str, &str)> = ok.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let r = b.submit(&newp, &post, &f).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let a = h.agent(ws, "edge").unwrap();
    assert_eq!(a.instructions.chars().count(), 32_000);
    assert_eq!(a.resources.memory_mb, 2048);
}

/// A crafted effort value outside low / medium / high is a validation
/// error, not silently replaced (spec 管理 Agent: 儲存時 MUST 驗證欄位).
#[tokio::test]
async fn unknown_effort_value_is_rejected() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let mut f = agent_form("Name", "effortless", MODEL_B);
    f.retain(|(k, _)| *k != "effort");
    f.push(("effort", "ludicrous"));
    let r = b
        .submit(
            &format!("/console/w/{ws}/agents/new"),
            &format!("/console/w/{ws}/agents"),
            &f,
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(h.agent(ws, "effortless").is_none());
}

/// Changes reach the shared directory immediately (no restart) and emit
/// AgentChanged.
#[tokio::test]
async fn agent_changes_are_live_and_emit_events() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    // An Anthropic key lets members move agents to other Claude models.
    h.add_key(ws, agents_store::KeyProvider::Anthropic, false)
        .await;
    let mut b = h.login(ALICE, "Alice").await;
    let r = make_agent(&mut b, ws, "Writer", "writer").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let a = h.agent(ws, "writer").expect("visible to the next lookup");
    assert_eq!(a.model, MODEL_B);
    let changed = |h: &H| {
        h.events()
            .iter()
            .filter(|e| matches!(e, ConsoleEvent::Tenant(TenantEvent::AgentChanged { .. })))
            .count()
    };
    assert_eq!(changed(&h), 1);
    let list = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(list.body.contains("Writer"));

    let edit = format!("/console/w/{ws}/agents/writer");
    let mut f = agent_form("Writer Pro", "writer", MODEL_A);
    f.retain(|(k, _)| *k != "instructions");
    f.push(("instructions", "Be thorough."));
    let r = b.submit(&edit, &edit, &f).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let a = h.agent(ws, "writer").unwrap();
    assert_eq!((a.name.as_str(), a.model.as_str()), ("Writer Pro", MODEL_A));
    assert_eq!(a.instructions, "Be thorough.");
    assert_eq!(changed(&h), 2);

    let r = b.submit(&edit, &format!("{edit}/disable"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(h.agent(ws, "writer").unwrap().disabled);
    let r = b.submit(&edit, &format!("{edit}/enable"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(!h.agent(ws, "writer").unwrap().disabled);
    assert_eq!(changed(&h), 4);
}

/// Spec Agent id 在租戶內重複 (English).
#[tokio::test]
async fn duplicate_agent_id_is_refused() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Writer", "writer").await;
    let r = make_agent(&mut b, ws, "Other", "writer").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(shows(
        &r.body,
        &en().t1("agents-error-slug-taken", "slug", "writer")
    ));
    assert_eq!(h.agent(ws, "writer").unwrap().name, "Writer");
    // Renaming another agent onto a taken id is refused too.
    make_agent(&mut b, ws, "Second", "second").await;
    let edit = format!("/console/w/{ws}/agents/second");
    let r = b
        .submit(&edit, &edit, &agent_form("Second", "writer", MODEL_B))
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(h.directory.list(ws).len(), 2);
}

/// D13: deletion uses a confirmation page and requires typing the agent ID.
#[tokio::test]
async fn agent_delete_requires_typed_id() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Writer", "writer").await;
    let key = h.agent(ws, "writer").unwrap().key;
    let p = format!("/console/w/{ws}/agents/writer/delete");
    let page = b.get(&p).await;
    assert_eq!(page.status, StatusCode::OK);
    for wrong in ["", "Writer", "writer2", " other "] {
        let r = b.post(&p, &page.csrf(), &[("confirm", wrong)]).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{wrong:?}");
        assert!(h.agent(ws, "writer").is_some());
    }
    let r = b.post(&p, &page.csrf(), &[("confirm", "writer")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(h.agent(ws, "writer").is_none());
    assert!(
        h.store
            .tenant(ws)
            .agent_record(key)
            .await
            .unwrap()
            .is_none()
    );
}

/// Agents whose model left the catalog run on the platform model: nothing
/// to fix, so they are not marked (platform-fixed-model D5).
#[tokio::test]
async fn agent_with_unavailable_model_runs_on_the_platform_model() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.directory
        .create(
            ws,
            AgentDefinition {
                slug: AgentId::new("legacy").unwrap(),
                name: "Legacy Bot".into(),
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
    let r = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(r.body.contains("Legacy Bot"));
    assert!(!shows(&r.body, &en().t("agents-status-key-invalid")));
    assert!(r.body.contains(MODEL_B), "the row shows the platform model");
    assert!(!r.body.contains("claude-retired-1"));
}

// ===========================================================================
// 7.5 bot, servers, deletion
// ===========================================================================

/// Spec 查看 bot 狀態 / 登記有效的 token: name, masked token (last 4), each
/// status; the token never appears.
#[tokio::test]
async fn bot_page_shows_status_and_masked_token() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let mut b = h.login(BOB, "Bob").await; // admins manage the bot too
    let p = format!("/console/w/{ws}/bot");
    let r = b.get(&p).await;
    assert!(shows(&r.body, &en().t("bot-status-none")));
    let token = bot_token("Wx4y");
    h.fake_bot(&token, "310000000000000005", "acme-bot", true);
    let r = b.submit(&p, &p, &[("token", &token)]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        h.events()
            .contains(&ConsoleEvent::Tenant(TenantEvent::BotChanged {
                tenant_id: ws
            }))
    );
    for (state, key) in [
        (BotConnectionState::Connected, "bot-status-connected"),
        (BotConnectionState::Connecting, "bot-status-connecting"),
        (BotConnectionState::Invalid, "bot-status-invalid"),
        (BotConnectionState::IntentMissing, "bot-status-intent"),
    ] {
        h.set_bot_state(ws, state, &[]);
        let r = b.get(&p).await;
        assert!(shows(&r.body, &en().t(key)), "{key}");
        assert!(r.body.contains("acme-bot"));
        assert!(r.body.contains("Wx4y"), "last 4 shown");
        assert!(!r.body.contains(&token));
        assert!(!r.body.contains(&token[..20]));
    }
    // Invite link per D13.
    assert!(b.get(&p).await.body.contains("permissions=309237746752"));
    let r = b.get(&p).await;
    assert!(r.body.contains("applications.commands"));
}

/// Spec 無效的 token: rejected, the existing bot is untouched.
#[tokio::test]
async fn invalid_token_keeps_existing_bot() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/bot");
    let good = bot_token("Ok11");
    h.fake_bot(&good, "310000000000000006", "keeper", true);
    assert_eq!(
        b.submit(&p, &p, &[("token", &good)]).await.status,
        StatusCode::SEE_OTHER
    );
    let bad = bot_token("No22");
    let r = b.submit(&p, &p, &[("token", &bad)]).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(shows(&r.body, &en().t("bot-error-token-invalid")));
    assert!(!r.body.contains(&bad), "token not refilled");
    let info = h.store.tenant(ws).bot().await.unwrap().unwrap();
    assert!(format!("{info:?}").contains("keeper"));
}

/// Spec bot 已屬於其他租戶: refused without naming the other workspace.
#[tokio::test]
async fn bot_of_another_workspace_is_refused_anonymously() {
    let h = H::new().await;
    let theirs = h.ws("Rival Studio", CAROL).await;
    let mine = h.ws("Acme", ALICE).await;
    let token = bot_token("Sh33");
    h.fake_bot(&token, "310000000000000007", "shared-bot", true);
    let mut carol = h.login(CAROL, "Carol").await;
    let p = format!("/console/w/{theirs}/bot");
    assert_eq!(
        carol.submit(&p, &p, &[("token", &token)]).await.status,
        StatusCode::SEE_OTHER
    );
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{mine}/bot");
    let r = b.submit(&p, &p, &[("token", &token)]).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(shows(&r.body, &en().t("bot-error-token-taken")));
    assert!(!r.body.contains("Rival Studio"));
    assert!(!r.body.contains(&theirs.to_string()));
    assert!(h.store.tenant(mine).bot().await.unwrap().is_none());
}

/// Removing the bot needs a confirmation POST and emits BotChanged.
#[tokio::test]
async fn bot_remove() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/bot");
    let t = bot_token("Rm44");
    h.fake_bot(&t, "310000000000000008", "gone-bot", true);
    b.submit(&p, &p, &[("token", &t)]).await;
    let page = b.get(&format!("{p}/remove")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        h.store.tenant(ws).bot().await.unwrap().is_some(),
        "GET changes nothing"
    );
    let n = h.events().len();
    let r = b.post(&format!("{p}/remove"), &page.csrf(), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(h.store.tenant(ws).bot().await.unwrap().is_none());
    assert!(
        h.events()[n..].contains(&ConsoleEvent::Tenant(TenantEvent::BotChanged {
            tenant_id: ws
        }))
    );
}

/// Servers: allow list up to 20, bot presence from the guild set.
#[tokio::test]
async fn servers_limit_and_presence() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/servers");
    h.set_bot_state(
        ws,
        BotConnectionState::Connected,
        &[
            ("400000000000000001", "Present Guild"),
            ("499999999999999999", "Stray Guild"),
        ],
    );
    let csrf = b.get(&p).await.csrf();
    for i in 1..=20u64 {
        let id = format!("{}", 400000000000000000u64 + i);
        let r = b.post(&p, &csrf, &[("guild_id", &id)]).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "#{i}");
    }
    let r = b
        .post(&p, &csrf, &[("guild_id", "400000000000000099")])
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "21st server");
    assert_eq!(h.store.tenant(ws).guilds().await.unwrap().len(), 20);
    let page = b.get(&p).await;
    assert!(page.body.contains("Present Guild"));
    assert!(shows(&page.body, &en().t("servers-bot-present")));
    assert!(shows(&page.body, &en().t("servers-bot-missing-badge")));
    assert!(
        page.body.contains("Stray Guild"),
        "bot-present but not allowed"
    );
    assert!(shows(&page.body, &en().t("servers-unallowed-title")));
}

/// Spec admin 嘗試刪除: refused, workspace intact, no event.
#[tokio::test]
async fn admin_cannot_delete_workspace() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let mut b = h.login(BOB, "Bob").await;
    let p = format!("/console/w/{ws}/delete");
    let csrf = b.get(&format!("/console/w/{ws}/settings")).await.csrf();
    let r = b.post(&p, &csrf, &[("confirm_name", "Acme")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(h.store.operator().tenant(ws).await.unwrap().is_some());
    assert!(
        !h.events()
            .iter()
            .any(|e| matches!(e, ConsoleEvent::Tenant(TenantEvent::Deleted { .. })))
    );
}

/// Spec owner 刪除租戶: typed name, data and directories removed, usage kept,
/// Deleted emitted; other workspaces untouched.
#[tokio::test]
async fn owner_deletes_workspace() {
    let h = H::new().await;
    let ws = h.ws("Doomed Co", ALICE).await;
    let keep = h.ws("Keeper", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Writer", "writer").await;
    make_agent(&mut b, keep, "Stay", "stay").await;
    let key = h.agent(ws, "writer").unwrap().key;
    let dir = h.agent(ws, "writer").unwrap().workspace_dir;
    assert!(dir.exists());
    h.store
        .tenant(ws)
        .record_usage(&agents_store::UsageRecord {
            agent_key: key,
            conversation_id: None,
            run_id: agents_core::RunId::new(),
            provider: "anthropic".into(),
            model: MODEL_B.into(),
            input_tokens: 10,
            output_tokens: 10,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            cost_micros: 1_230_000,
        })
        .await
        .unwrap();
    let t = bot_token("Dl55");
    h.fake_bot(&t, "310000000000000009", "doomed-bot", true);
    let bp = format!("/console/w/{ws}/bot");
    b.submit(&bp, &bp, &[("token", &t)]).await;

    let p = format!("/console/w/{ws}/delete");
    let page = b.get(&p).await;
    assert_eq!(page.status, StatusCode::OK);
    for wrong in ["", "doomed co", "Doomed", "Keeper"] {
        let r = b.post(&p, &page.csrf(), &[("confirm_name", wrong)]).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{wrong:?}");
    }
    assert!(h.store.operator().tenant(ws).await.unwrap().is_some());
    let r = b
        .post(&p, &page.csrf(), &[("confirm_name", "Doomed Co")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(h.store.operator().tenant(ws).await.unwrap().is_none());
    assert!(h.store.tenant(ws).bot().await.unwrap().is_none());
    assert!(h.store.tenant(ws).members().await.unwrap().is_empty());
    assert!(h.directory.list(ws).is_empty());
    assert!(!dir.exists(), "workspace directory removed");
    assert!(
        h.events()
            .contains(&ConsoleEvent::Tenant(TenantEvent::Deleted {
                tenant_id: ws
            }))
    );
    let now = h.clock.now();
    let usage = h
        .store
        .operator()
        .usage_summary(ws, None, now - Duration::days(40), now + Duration::days(40))
        .await
        .unwrap();
    assert_eq!(usage.cost_micros, 1_230_000, "usage kept for the operator");
    assert!(h.agent(keep, "stay").is_some());
    assert_eq!(
        b.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::NOT_FOUND
    );
}

// ===========================================================================
// 7.6 usage
// ===========================================================================

fn rec(key: agents_core::AgentKey, cost: u64, input: u64) -> agents_store::UsageRecord {
    agents_store::UsageRecord {
        agent_key: key,
        conversation_id: None,
        run_id: agents_core::RunId::new(),
        provider: "anthropic".into(),
        model: MODEL_B.into(),
        input_tokens: input,
        output_tokens: 5,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

#[tokio::test]
async fn usage_page_matches_store_and_hides_other_tenants() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let other = h.ws("Rival", CAROL).await;
    let mut b = h.login(ALICE, "Alice").await;
    let mut c = h.login(CAROL, "Carol").await;
    make_agent(&mut b, ws, "Alpha Agent", "alpha").await;
    make_agent(&mut c, other, "Rival Agent", "rival").await;
    let ka = h.agent(ws, "alpha").unwrap().key;
    let kr = h.agent(other, "rival").unwrap().key;
    h.store
        .tenant(ws)
        .record_usage(&rec(ka, 12_340_000, 111))
        .await
        .unwrap();
    h.store
        .tenant(ws)
        .record_usage(&rec(ka, 660_000, 222))
        .await
        .unwrap();
    h.store
        .tenant(other)
        .record_usage(&rec(kr, 77_770_000, 98_765))
        .await
        .unwrap();
    h.clock.set(chrono::Utc::now());
    h.store
        .operator()
        .set_monthly_quota(ws, Some(15_000_000))
        .await
        .unwrap();

    let r = b.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(r.status, StatusCode::OK);
    let now = h.clock.now();
    let sum = h
        .store
        .tenant(ws)
        .usage_summary(
            None,
            agents_store::usage::month_start(now),
            agents_store::usage::next_month_start(now),
        )
        .await
        .unwrap();
    assert_eq!(sum.cost_micros, 13_000_000);
    assert!(r.body.contains("$13.00"), "total equals store aggregate");
    assert!(r.body.contains("Alpha Agent") || r.body.contains("alpha"));
    // Quota 15.00, used 13.00 → 86 % → warning; 2.00 remaining.
    assert!(r.body.contains("$2.00"), "remaining");
    assert!(r.body.contains("$15.00"), "quota");
    assert!(shows(
        &r.body,
        &en().n("alert-quota-warning-title", "percent", 86)
    ));
    for leak in ["Rival Agent", "$77.77", "98,765", "98765"] {
        assert!(!r.body.contains(leak), "{leak} from another workspace");
    }
}

/// Usage of a deleted agent still shows by its slug snapshot.
#[tokio::test]
async fn usage_keeps_deleted_agent_slug() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Temp", "tempagent").await;
    let k = h.agent(ws, "tempagent").unwrap().key;
    h.store
        .tenant(ws)
        .record_usage(&rec(k, 4_560_000, 1))
        .await
        .unwrap();
    h.clock.set(chrono::Utc::now());
    let p = format!("/console/w/{ws}/agents/tempagent/delete");
    let csrf = b.get(&p).await.csrf();
    assert_eq!(
        b.post(&p, &csrf, &[("confirm", "tempagent")]).await.status,
        StatusCode::SEE_OTHER
    );
    let r = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(r.body.contains("tempagent"), "slug snapshot shown");
    assert!(r.body.contains("$4.56"));
}

// ===========================================================================
// Overview, suspension, docs
// ===========================================================================

/// The overview has the setup checklist; quota exhaustion shows a banner
/// with the support link.
#[tokio::test]
async fn overview_checklist_and_exhausted_banner() {
    let h = H::with(Opts {
        db_file: None,
        support_url: Some("https://support.example/help"),
    })
    .await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let r = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(
        r.body.contains(&format!("/console/w/{ws}/setup")),
        "checklist links to setup"
    );
    make_agent(&mut b, ws, "A", "a").await;
    let k = h.agent(ws, "a").unwrap().key;
    h.clock.set(chrono::Utc::now());
    h.store
        .operator()
        .set_monthly_quota(ws, Some(1_000_000))
        .await
        .unwrap();
    h.store
        .tenant(ws)
        .record_usage(&rec(k, 1_500_000, 1))
        .await
        .unwrap();
    let r = b.get(&format!("/console/w/{ws}")).await;
    assert!(shows(&r.body, &en().t("alert-quota-exhausted-title")));
    assert!(r.body.contains("https://support.example/help"));
}

/// Suspended workspaces only show the suspension notice; writes are refused.
#[tokio::test]
async fn suspended_workspace_is_read_only_notice() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    h.store.operator().suspend(ws).await.unwrap();
    let r = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(shows(&r.body, &en().t("suspended-title")));
    let r = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &agent_form("S", "sus", MODEL_B),
        )
        .await;
    assert!(r.status.is_client_error());
    assert!(h.agent(ws, "sus").is_none());
}

/// 7.9: docs/console.md exists, covers the topics and is linked from the
/// README.
#[test]
fn console_docs_exist_and_are_linked() {
    let doc = read("../../docs/console.md");
    for topic in ["OAuth", "CSRF", "Origin", "session", "workspace"] {
        assert!(doc.contains(topic), "docs/console.md lacks {topic}");
    }
    assert!(read("../../README.md").contains("docs/console.md"));
}

/// Unused import guard for TenantId in this file.
#[allow(dead_code)]
fn _unused(_: TenantId) {}
