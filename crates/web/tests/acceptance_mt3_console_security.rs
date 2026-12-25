//! Black-box acceptance tests (track F, round 1) for console sign-in,
//! sessions, the request guard (CSRF / Origin / POST-only), cross-tenant
//! isolation, owner vs admin permissions and invite codes.
//!
//! Sources: web-console spec (以 Discord 登入, Session 安全, 防止跨站請求),
//! tenant-management spec (以邀請碼建立租戶, 租戶成員與角色, 租戶之間的隔離,
//! 刪除租戶), design D7 / D13, tasks 7.1–7.3.

mod acceptance_mt3_common;

use acceptance_mt3_common::*;
use agents_core::{TenantId, TenantRole};
use agents_web::console::Clock;
use axum::http::{StatusCode, header};
use chrono::Duration;

// ===========================================================================
// 7.1 Discord OAuth sign-in
// ===========================================================================

/// The authorize redirect asks only for `identify` and carries a state.
#[tokio::test]
async fn authorize_redirect_requests_identify_only() {
    let h = H::new().await;
    let mut b = h.browser();
    let page = b.get("/console/login").await;
    let r = b.post("/console/auth/discord", &page.csrf(), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let u = url::Url::parse(&r.location()).unwrap();
    let q: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
    assert_eq!(q.get("scope").map(String::as_str), Some("identify"));
    assert_eq!(
        q.get("client_id").map(String::as_str),
        Some("acc-client-id")
    );
    assert!(q.get("state").is_some_and(|s| s.len() >= 32));
    assert!(!r.location().contains(CLIENT_SECRET));
}

/// First sign-in without any workspace lands on the invite-code page; a
/// member lands on their workspaces.
#[tokio::test]
async fn first_login_shows_invite_page_or_workspaces() {
    let h = H::new().await;
    let mut b = h.login(ALICE, "Alice").await;
    let home = b.get("/console").await;
    assert_eq!(home.status, StatusCode::SEE_OTHER);
    assert_eq!(home.location(), "/console/workspaces/new");

    let w1 = h.ws("First WS", BOB).await;
    let w2 = h.ws("Second WS", BOB).await;
    h.ws("Not Bobs", CAROL).await;
    let mut bob = h.login(BOB, "Bob").await;
    let home = bob.get("/console").await;
    let list = if home.status == StatusCode::SEE_OTHER {
        bob.get(&home.location()).await
    } else {
        home
    };
    assert_eq!(list.status, StatusCode::OK);
    assert!(list.body.contains(&w1.to_string()));
    assert!(list.body.contains(&w2.to_string()));
    assert!(list.body.contains("First WS"));
    assert!(
        !list.body.contains("Not Bobs"),
        "only own workspaces are listed"
    );
}

/// A callback with a valid state but without the browser's pre-session
/// cookie (e.g. a link sent to a victim) is rejected and the code is never
/// exchanged.
#[tokio::test]
async fn callback_without_pre_session_cookie_is_rejected() {
    let h = H::new().await;
    let mut attacker = h.browser();
    let state = attacker.begin_login().await;
    h.discord
        .codes
        .lock()
        .unwrap()
        .insert("acc-code-x".into(), (ALICE.into(), "Alice".into()));
    let mut victim = h.browser();
    let r = victim
        .get(&format!(
            "/console/auth/callback?code=acc-code-x&state={state}"
        ))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(victim.session().is_none());
    assert!(h.discord.token_calls.lock().unwrap().is_empty());
}

/// A forged state, an empty state and a state replayed after a successful
/// login are all rejected.
#[tokio::test]
async fn forged_empty_and_replayed_states_are_rejected() {
    let h = H::new().await;
    let mut b = h.browser();
    let state = b.begin_login().await;
    h.discord
        .codes
        .lock()
        .unwrap()
        .insert("acc-code-1".into(), (ALICE.into(), "Alice".into()));
    for q in [
        "code=acc-code-1&state=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned(),
        "code=acc-code-1&state=".to_owned(),
        "code=acc-code-1".to_owned(),
        format!("code=acc-code-1&state={}x", state),
    ] {
        let r = b.get(&format!("/console/auth/callback?{q}")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{q}");
        assert!(b.session().is_none(), "{q}");
    }
    assert!(h.discord.token_calls.lock().unwrap().is_empty());

    // The real state still works once (the failed attempts used other
    // values), then never again.
    let pre = b.cookies.get(PRE_COOKIE).cloned();
    let ok = b
        .get(&format!(
            "/console/auth/callback?code=acc-code-1&state={state}"
        ))
        .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER, "{}", ok.body);
    let mut replay = h.browser();
    if let Some(pre) = pre {
        replay.cookies.insert(PRE_COOKIE.into(), pre);
    }
    let r = replay
        .get(&format!(
            "/console/auth/callback?code=acc-code-1&state={state}"
        ))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(replay.session().is_none());
}

/// A state older than its lifetime is rejected.
#[tokio::test]
async fn stale_state_is_rejected() {
    let h = H::new().await;
    let mut b = h.browser();
    let state = b.begin_login().await;
    h.discord
        .codes
        .lock()
        .unwrap()
        .insert("acc-code-2".into(), (ALICE.into(), "Alice".into()));
    h.clock.advance(Duration::hours(2));
    let r = b
        .get(&format!(
            "/console/auth/callback?code=acc-code-2&state={state}"
        ))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(b.session().is_none());
}

/// Session cookie attributes: `__Host-` prefix, HttpOnly, Secure,
/// SameSite=Lax, Path=/, no Domain.
#[tokio::test]
async fn session_cookie_has_required_attributes() {
    let h = H::new().await;
    let mut b = h.browser();
    let r = b.sign_in(&h, ALICE, "Alice").await;
    let c = r
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("__Host-"))
        .filter(|c| c.starts_with(SESSION_COOKIE))
        .expect("session cookie set");
    for a in ["HttpOnly", "Secure", "SameSite=Lax", "Path=/"] {
        assert!(c.contains(a), "{c} lacks {a}");
    }
    assert!(!c.to_ascii_lowercase().contains("domain="), "{c}");
}

/// Made-up session cookies and the pre-session cookie used as a session are
/// treated as signed out.
#[tokio::test]
async fn forged_session_cookies_are_not_accepted() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.browser();
    b.get("/console/login").await;
    let pre = b.cookies.get(PRE_COOKIE).cloned().expect("pre cookie");
    for value in [
        pre.as_str(),
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "x",
    ] {
        let mut f = h.browser();
        f.cookies.insert(SESSION_COOKIE.into(), value.into());
        let r = f.get(&format!("/console/w/{ws}")).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{value}");
        assert!(r.location().starts_with("/console/login"), "{value}");
    }
}

/// After logout the old cookie neither reads nor writes, and the database
/// row is gone.
#[tokio::test]
async fn logout_kills_the_session_for_reads_and_writes() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let old_cookie = b.session().unwrap();
    let csrf = b.get(&format!("/console/w/{ws}/settings")).await.csrf();
    let r = b.post("/console/logout", &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(b.session().is_none(), "logout clears the cookie");

    let mut thief = h.browser();
    thief.cookies.insert(SESSION_COOKIE.into(), old_cookie);
    let r = thief.get(&format!("/console/w/{ws}")).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(r.location().starts_with("/console/login"));
    // A write with the old cookie and its CSRF token changes nothing.
    let r = thief
        .post(
            &format!("/console/w/{ws}/settings"),
            &csrf,
            &[("name", "Stolen")],
        )
        .await;
    assert_ne!(r.status, StatusCode::OK);
    assert_eq!(
        h.store.tenant(ws).info().await.unwrap().unwrap().name,
        "Acme"
    );
}

/// Logout is POST-only: a GET (e.g. an <img> on another site) does not
/// sign the user out.
#[tokio::test]
async fn logout_by_get_does_nothing() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let _ = b.get("/console/logout").await;
    assert!(b.session().is_some());
    assert_eq!(
        b.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );
}

/// Idle timeout 12 h: activity keeps the session alive; 12 h of silence ends
/// it.
#[tokio::test]
async fn idle_expiry_after_twelve_hours() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}");
    h.clock.advance(Duration::hours(11) + Duration::minutes(50));
    assert_eq!(b.get(&p).await.status, StatusCode::OK);
    h.clock.advance(Duration::hours(11) + Duration::minutes(50));
    assert_eq!(b.get(&p).await.status, StatusCode::OK);
    h.clock.advance(Duration::hours(12) + Duration::minutes(1));
    let r = b.get(&p).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(r.location().starts_with("/console/login"));
}

/// Absolute expiry 7 days, even with continuous activity.
#[tokio::test]
async fn absolute_expiry_after_seven_days() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}");
    // 6 days 23 h of activity every 6 hours.
    for _ in 0..27 {
        h.clock.advance(Duration::hours(6));
        assert_eq!(b.get(&p).await.status, StatusCode::OK);
    }
    h.clock.advance(Duration::hours(6)); // 7 d 0 h
    let r = b.get(&p).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(r.location().starts_with("/console/login"));
}

// ===========================================================================
// 7.2 request guard
// ===========================================================================

/// Origin values that must not pass: other sites, scheme / port changes,
/// look-alike hosts, `null`. Origin decides even when Referer looks right.
#[tokio::test]
async fn foreign_origins_are_rejected_without_change() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let path = format!("/console/w/{ws}/settings");
    let csrf = b.get(&path).await.csrf();
    let referer = format!("{ORIGIN}/console/w/{ws}/settings");
    for origin in [
        "https://evil.example",
        "http://console.test",
        "https://console.test:8443",
        "https://console.test.evil.example",
        "https://evilconsole.test",
        "null",
    ] {
        let r = b
            .post_with(
                &path,
                &[("csrf", &csrf), ("name", "Pwned")],
                &[(header::ORIGIN, origin), (header::REFERER, &referer)],
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "origin {origin}");
    }
    // Referer-only requests from look-alike origins.
    for referer in [
        "https://console.test.evil.example/console",
        "https://console.test@evil.example/console",
        "http://console.test/console",
        "https://evil.example/?https://console.test/",
    ] {
        let r = b
            .post_with(
                &path,
                &[("csrf", &csrf), ("name", "Pwned")],
                &[(header::REFERER, referer)],
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "referer {referer}");
    }
    assert_eq!(
        h.store.tenant(ws).info().await.unwrap().unwrap().name,
        "Acme"
    );
}

/// CSRF tokens: missing, wrong, from another session of the same user, the
/// pre-sign-in token, or passed in the query string instead of the form —
/// all rejected with no change.
#[tokio::test]
async fn csrf_tokens_are_bound_to_the_session() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.browser();
    let login_page = b.get("/console/login").await;
    let pre_csrf = login_page.csrf();
    let r = b.sign_in(&h, ALICE, "Alice").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let path = format!("/console/w/{ws}/members");
    let good = b.get(&path).await.csrf();
    assert_ne!(good, pre_csrf);

    // Same user, second browser → its own token.
    let mut b2 = h.login(ALICE, "Alice").await;
    let other_session_token = b2.get(&path).await.csrf();
    assert_ne!(other_session_token, good, "CSRF tokens are per session");

    let members = || async { h.store.tenant(ws).members().await.unwrap().len() };
    let bad_tokens: Vec<Option<String>> = vec![
        None,
        Some(String::new()),
        Some("A".repeat(good.len())),
        Some(other_session_token.clone()),
        Some(pre_csrf.clone()),
        Some(format!("{good}x")),
        Some(good[..good.len() - 1].to_owned()),
    ];
    for t in &bad_tokens {
        let mut fields = vec![("user_id", BOB)];
        if let Some(t) = t {
            fields.push(("csrf", t.as_str()));
        }
        let r = b
            .post_with(&path, &fields, &[(header::ORIGIN, ORIGIN)])
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "token {t:?}");
    }
    // Token in the query string only.
    let r = b
        .post_with(
            &format!("{path}?csrf={good}"),
            &[("user_id", BOB)],
            &[(header::ORIGIN, ORIGIN)],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(members().await, 1, "no rejected request added a member");

    let r = b.post(&path, &good, &[("user_id", BOB)]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(members().await, 2);
}

/// JSON / multipart / text bodies cannot smuggle a state change past the
/// form CSRF check.
#[tokio::test]
async fn non_form_bodies_are_rejected() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let path = format!("/console/w/{ws}/settings");
    let csrf = b.get(&path).await.csrf();
    for (ct, body) in [
        (
            "application/json",
            format!("{{\"csrf\":\"{csrf}\",\"name\":\"X\"}}"),
        ),
        ("text/plain", format!("csrf={csrf}&name=X")),
    ] {
        let req = b
            .req("POST", &path)
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, ct)
            .body(axum::body::Body::from(body))
            .unwrap();
        let r = b.send(req).await;
        assert!(r.status.is_client_error(), "{ct}: {}", r.status);
    }
    assert_eq!(
        h.store.tenant(ws).info().await.unwrap().unwrap().name,
        "Acme"
    );
}

/// Every state-changing workspace endpoint refuses a cross-site request
/// (valid session, no CSRF token) and nothing changes.
#[tokio::test]
async fn every_mutation_endpoint_requires_csrf() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    h.store
        .tenant(ws)
        .allow_guild("300000000000000001")
        .await
        .unwrap();
    let mut b = h.login(ALICE, "Alice").await;
    assert_eq!(
        make_agent(&mut b, ws, "Writer", "writer").await.status,
        StatusCode::SEE_OTHER
    );
    let base = format!("/console/w/{ws}");
    let token = bot_token("Lk3z");
    h.fake_bot(&token, "310000000000000001", "evil-bot", true);
    let attempts: Vec<(String, Vec<(&str, &str)>)> = vec![
        (format!("{base}/settings"), vec![("name", "X")]),
        (format!("{base}/members"), vec![("user_id", CAROL)]),
        (
            format!("{base}/members/{BOB}/role"),
            vec![("role", "owner")],
        ),
        (format!("{base}/members/{BOB}/remove"), vec![]),
        (
            format!("{base}/agents"),
            agent_form("New", "newone", MODEL_B),
        ),
        (
            format!("{base}/agents/writer"),
            agent_form("Renamed", "writer", MODEL_B),
        ),
        (format!("{base}/agents/writer/disable"), vec![]),
        (
            format!("{base}/agents/writer/delete"),
            vec![("confirm", "writer")],
        ),
        (format!("{base}/bot"), vec![("token", token.as_str())]),
        (
            format!("{base}/servers"),
            vec![("guild_id", "300000000000000002")],
        ),
        (format!("{base}/servers/300000000000000001/remove"), vec![]),
        (
            format!("{base}/roles"),
            vec![
                ("guild_id", "300000000000000001"),
                ("role_id", "320000000000000001"),
            ],
        ),
        (format!("{base}/delete"), vec![("confirm_name", "Acme")]),
    ];
    for (path, fields) in &attempts {
        let r = b
            .post_with(path, fields, &[(header::ORIGIN, "https://evil.example")])
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{path} (evil origin)");
        let r = b.post_with(path, fields, &[(header::ORIGIN, ORIGIN)]).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{path} (no token)");
    }
    let t = h.store.tenant(ws);
    assert_eq!(t.info().await.unwrap().unwrap().name, "Acme");
    assert_eq!(t.members().await.unwrap().len(), 2);
    assert_eq!(
        t.member(BOB).await.unwrap().unwrap().role,
        TenantRole::Admin
    );
    let a = h.agent(ws, "writer").expect("agent kept");
    assert_eq!(a.name, "Writer");
    assert!(!a.disabled);
    assert!(h.agent(ws, "newone").is_none());
    assert!(t.bot().await.unwrap().is_none());
    assert_eq!(
        t.guilds().await.unwrap(),
        vec!["300000000000000001".to_owned()]
    );
    assert!(t.admin_roles().await.unwrap().is_empty());
    assert!(h.store.operator().tenant(ws).await.unwrap().is_some());
}

/// GET on action URLs never changes state.
#[tokio::test]
async fn get_on_action_urls_changes_nothing() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Writer", "writer").await;
    let base = format!("/console/w/{ws}");
    for p in [
        format!("{base}/agents/writer/disable"),
        format!("{base}/agents/writer/delete?confirm=writer"),
        format!("{base}/members/{BOB}/remove"),
        format!("{base}/members/{BOB}/role?role=owner"),
        format!("{base}/delete?confirm_name=Acme"),
        format!("{base}/settings?name=Changed"),
    ] {
        let r = b.get(&p).await;
        assert_ne!(r.status, StatusCode::SEE_OTHER, "{p}");
    }
    assert!(!h.agent(ws, "writer").unwrap().disabled);
    let t = h.store.tenant(ws);
    assert_eq!(
        t.member(BOB).await.unwrap().unwrap().role,
        TenantRole::Admin
    );
    assert_eq!(t.info().await.unwrap().unwrap().name, "Acme");
}

/// A successful POST answers 303 and the result message shows exactly once.
#[tokio::test]
async fn post_redirects_with_one_time_flash() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/settings");
    let r = b.submit(&p, &p, &[("name", "Acme Two")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let flash =
        agents_web::console::Tr::new(agents_web::console::Lang::En).t("settings-flash-saved");
    let first = b.get(&r.location()).await;
    assert!(shows(&first.body, &flash));
    let second = b.get(&r.location()).await;
    assert!(!shows(&second.body, &flash), "flash is one-time");
}

/// Validation errors re-render with 422.
#[tokio::test]
async fn validation_errors_are_422() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/settings");
    let r = b.submit(&p, &p, &[("name", "   ")]).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let r = b
        .submit(
            &p,
            &format!("/console/w/{ws}/members"),
            &[("user_id", "abc")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ===========================================================================
// Cross-tenant isolation (tenant-management: console 中存取其他租戶的資源)
// ===========================================================================

const WS_GET_PATHS: &[&str] = &[
    "",
    "/setup",
    "/agents",
    "/agents/new",
    "/agents/assistant",
    "/agents/assistant/delete",
    "/bot",
    "/bot/remove",
    "/servers",
    "/usage",
    "/usage?month=2026-10",
    "/members",
    "/settings",
    "/delete",
];

/// Every page of a workspace the user is not a member of answers 404 with
/// exactly the same body as a workspace that does not exist, and shows none
/// of its data.
#[tokio::test]
async fn foreign_workspace_pages_are_identical_404s() {
    let h = H::new().await;
    let mine = h.ws("Mine Inc", ALICE).await;
    let theirs = h.ws("Hidden Corp", CAROL).await;
    let mut carol = h.login(CAROL, "Carol").await;
    make_agent(&mut carol, theirs, "Hidden Agent", "assistant").await;
    let mut b = h.login(ALICE, "Alice").await;
    assert_eq!(
        b.get(&format!("/console/w/{mine}")).await.status,
        StatusCode::OK
    );
    let ghost = TenantId::random();
    for suffix in WS_GET_PATHS {
        let foreign = b.get(&format!("/console/w/{theirs}{suffix}")).await;
        let missing = b.get(&format!("/console/w/{ghost}{suffix}")).await;
        assert_eq!(foreign.status, StatusCode::NOT_FOUND, "{suffix}");
        assert_eq!(missing.status, StatusCode::NOT_FOUND, "{suffix}");
        assert_eq!(
            foreign.body.replace(&theirs.to_string(), "ID"),
            missing.body.replace(&ghost.to_string(), "ID"),
            "{suffix}: foreign and missing 404s differ"
        );
        assert!(!foreign.body.contains("Hidden Corp"), "{suffix}");
        assert!(!foreign.body.contains("Hidden Agent"), "{suffix}");
    }
}

/// POSTs into a foreign workspace (with the attacker's own valid CSRF
/// token) are 404 and change nothing there.
#[tokio::test]
async fn foreign_workspace_writes_are_404_and_change_nothing() {
    let h = H::new().await;
    let mine = h.ws("Mine Inc", ALICE).await;
    let theirs = h.ws("Hidden Corp", CAROL).await;
    h.store
        .tenant(theirs)
        .allow_guild("300000000000000009")
        .await
        .unwrap();
    let mut carol = h.login(CAROL, "Carol").await;
    make_agent(&mut carol, theirs, "Hidden Agent", "assistant").await;
    let mut b = h.login(ALICE, "Alice").await;
    let csrf = b.get(&format!("/console/w/{mine}")).await.csrf();
    let events_before = h.events().len();
    let token = bot_token("Qq8w");
    h.fake_bot(&token, "310000000000000002", "intruder", true);
    let base = format!("/console/w/{theirs}");
    let attempts: Vec<(String, Vec<(&str, &str)>)> = vec![
        (format!("{base}/settings"), vec![("name", "Owned")]),
        (format!("{base}/members"), vec![("user_id", ALICE)]),
        (
            format!("{base}/members/{CAROL}/role"),
            vec![("role", "admin")],
        ),
        (format!("{base}/members/{CAROL}/remove"), vec![]),
        (
            format!("{base}/agents"),
            agent_form("Planted", "planted", MODEL_B),
        ),
        (
            format!("{base}/agents/assistant"),
            agent_form("Hijacked", "assistant", MODEL_A),
        ),
        (format!("{base}/agents/assistant/disable"), vec![]),
        (
            format!("{base}/agents/assistant/delete"),
            vec![("confirm", "assistant")],
        ),
        (format!("{base}/bot"), vec![("token", token.as_str())]),
        (format!("{base}/bot/remove"), vec![]),
        (
            format!("{base}/servers"),
            vec![("guild_id", "300000000000000010")],
        ),
        (format!("{base}/servers/300000000000000009/remove"), vec![]),
        (
            format!("{base}/delete"),
            vec![("confirm_name", "Hidden Corp")],
        ),
    ];
    for (p, f) in &attempts {
        let r = b.post(p, &csrf, f).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{p}");
        assert!(!r.body.contains("Hidden Corp"), "{p}");
    }
    let t = h.store.tenant(theirs);
    assert_eq!(t.info().await.unwrap().unwrap().name, "Hidden Corp");
    assert_eq!(t.members().await.unwrap().len(), 1);
    assert!(t.member(ALICE).await.unwrap().is_none());
    let a = h.agent(theirs, "assistant").unwrap();
    assert_eq!(a.name, "Hidden Agent");
    assert!(!a.disabled);
    assert!(h.agent(theirs, "planted").is_none());
    assert!(t.bot().await.unwrap().is_none());
    assert_eq!(
        t.guilds().await.unwrap(),
        vec!["300000000000000009".to_owned()]
    );
    assert!(
        h.events()[events_before..]
            .iter()
            .all(|e| e.tenant_id() != theirs)
    );
}

/// Targeting another workspace's member or server through one's own
/// workspace URL does not reach the other workspace.
#[tokio::test]
async fn own_url_with_foreign_ids_does_not_reach_other_tenant() {
    let h = H::new().await;
    let mine = h.ws("Mine Inc", ALICE).await;
    let theirs = h.ws("Hidden Corp", CAROL).await;
    h.add_admin(theirs, DAVE).await;
    h.store
        .tenant(theirs)
        .allow_guild("300000000000000009")
        .await
        .unwrap();
    let mut b = h.login(ALICE, "Alice").await;
    let base = format!("/console/w/{mine}");
    let csrf = b.get(&base).await.csrf();
    for (p, f) in [
        (format!("{base}/members/{CAROL}/remove"), vec![]),
        (format!("{base}/members/{DAVE}/remove"), vec![]),
        (
            format!("{base}/members/{DAVE}/role"),
            vec![("role", "owner")],
        ),
        (format!("{base}/servers/300000000000000009/remove"), vec![]),
    ] {
        let r = b.post(&p, &csrf, &f).await;
        assert!(
            r.status == StatusCode::NOT_FOUND || r.status.is_client_error(),
            "{p}: {}",
            r.status
        );
    }
    let t = h.store.tenant(theirs);
    assert!(t.member(CAROL).await.unwrap().is_some());
    assert_eq!(
        t.member(DAVE).await.unwrap().unwrap().role,
        TenantRole::Admin
    );
    assert_eq!(t.guilds().await.unwrap().len(), 1);
    // And no foreign user was pulled into my workspace.
    assert!(h.store.tenant(mine).member(DAVE).await.unwrap().is_none());
}

/// Same agent ID in two workspaces: each sees and changes only its own.
#[tokio::test]
async fn same_agent_id_in_two_workspaces_stays_separate() {
    let h = H::new().await;
    let a_ws = h.ws("A", ALICE).await;
    let b_ws = h.ws("B", CAROL).await;
    let mut alice = h.login(ALICE, "Alice").await;
    let mut carol = h.login(CAROL, "Carol").await;
    assert_eq!(
        make_agent(&mut alice, a_ws, "Alice Helper", "assistant")
            .await
            .status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        make_agent(&mut carol, b_ws, "Carol Helper", "assistant")
            .await
            .status,
        StatusCode::SEE_OTHER,
        "same id allowed in another workspace"
    );
    let r = alice
        .submit(
            &format!("/console/w/{a_ws}/agents/assistant"),
            &format!("/console/w/{a_ws}/agents/assistant/disable"),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(h.agent(a_ws, "assistant").unwrap().disabled);
    assert!(!h.agent(b_ws, "assistant").unwrap().disabled);
    let list = alice.get(&format!("/console/w/{a_ws}/agents")).await;
    assert!(list.body.contains("Alice Helper"));
    assert!(!list.body.contains("Carol Helper"));
    assert_ne!(
        h.agent(a_ws, "assistant").unwrap().workspace_dir,
        h.agent(b_ws, "assistant").unwrap().workspace_dir
    );
}

/// A removed member loses access with the session they already hold, for
/// reads and writes.
#[tokio::test]
async fn removed_member_is_locked_out_immediately() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let mut bob = h.login(BOB, "Bob").await;
    let settings = bob.get(&format!("/console/w/{ws}/agents/new")).await;
    assert_eq!(settings.status, StatusCode::OK);
    let bob_csrf = settings.csrf();

    let mut alice = h.login(ALICE, "Alice").await;
    let r = alice
        .submit(
            &format!("/console/w/{ws}/members/{BOB}/remove"),
            &format!("/console/w/{ws}/members/{BOB}/remove"),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(h.store.tenant(ws).member(BOB).await.unwrap().is_none());

    for p in ["", "/agents", "/usage", "/bot"] {
        assert_eq!(
            bob.get(&format!("/console/w/{ws}{p}")).await.status,
            StatusCode::NOT_FOUND,
            "{p}"
        );
    }
    let r = bob
        .post(
            &format!("/console/w/{ws}/agents"),
            &bob_csrf,
            &agent_form("Revenge", "revenge", MODEL_B),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(h.agent(ws, "revenge").is_none());
}

/// A demotion (owner → admin) takes effect on the next request.
#[tokio::test]
async fn demoted_owner_loses_owner_rights_immediately() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.store
        .tenant(ws)
        .add_member(BOB, TenantRole::Owner)
        .await
        .unwrap();
    let mut bob = h.login(BOB, "Bob").await;
    let csrf = bob.get(&format!("/console/w/{ws}/settings")).await.csrf();
    h.store
        .tenant(ws)
        .set_member_role(BOB, TenantRole::Admin)
        .await
        .unwrap();
    let r = bob
        .post(
            &format!("/console/w/{ws}/settings"),
            &csrf,
            &[("name", "Bob's")],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = bob
        .post(
            &format!("/console/w/{ws}/delete"),
            &csrf,
            &[("confirm_name", "Acme")],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(
        h.store.tenant(ws).info().await.unwrap().unwrap().name,
        "Acme"
    );
}

// ===========================================================================
// 7.3 roles and members
// ===========================================================================

/// Spec 新增 admin: owner adds by Discord user id; the user enters as admin
/// on next sign-in.
#[tokio::test]
async fn owner_adds_member_as_admin() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut alice = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/members");
    let r = alice.submit(&p, &p, &[("user_id", BOB)]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.store.tenant(ws).member(BOB).await.unwrap().unwrap().role,
        TenantRole::Admin,
        "new members start as admin"
    );
    // Trying to add directly as owner still yields admin (or is refused).
    let r = alice
        .submit(&p, &p, &[("user_id", CAROL), ("role", "owner")])
        .await;
    if r.status == StatusCode::SEE_OTHER {
        assert_eq!(
            h.store
                .tenant(ws)
                .member(CAROL)
                .await
                .unwrap()
                .unwrap()
                .role,
            TenantRole::Admin
        );
    }
    let mut bob = h.login(BOB, "Bob").await;
    assert_eq!(
        bob.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );
    assert_eq!(
        bob.get(&format!("/console/w/{ws}/agents")).await.status,
        StatusCode::OK
    );
}

/// Spec admin 管理成員: an admin can neither add, remove nor promote, and
/// cannot leave on their own (D13).
#[tokio::test]
async fn admin_cannot_manage_members_or_leave() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let mut bob = h.login(BOB, "Bob").await;
    let p = format!("/console/w/{ws}/members");
    let page = bob.get(&p).await;
    assert_eq!(
        page.status,
        StatusCode::OK,
        "admins see the members page read-only"
    );
    assert!(
        !page.body.contains(&format!("action=\"{p}\"")),
        "no add form for admins"
    );
    let csrf = page.csrf();
    for (path, f) in [
        (p.clone(), vec![("user_id", CAROL)]),
        (format!("{p}/{BOB}/role"), vec![("role", "owner")]),
        (format!("{p}/{ALICE}/role"), vec![("role", "admin")]),
        (format!("{p}/{ALICE}/remove"), vec![]),
        (format!("{p}/{BOB}/remove"), vec![]),
    ] {
        let r = bob.post(&path, &csrf, &f).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
    }
    let t = h.store.tenant(ws);
    assert_eq!(t.members().await.unwrap().len(), 2);
    assert_eq!(
        t.member(BOB).await.unwrap().unwrap().role,
        TenantRole::Admin
    );
    assert_eq!(
        t.member(ALICE).await.unwrap().unwrap().role,
        TenantRole::Owner
    );
}

/// Spec 移除最後一個 owner.
#[tokio::test]
async fn sole_owner_cannot_remove_or_demote_self() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let mut alice = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/members");
    let csrf = alice.get(&p).await.csrf();
    let r = alice
        .post(&format!("{p}/{ALICE}/role"), &csrf, &[("role", "admin")])
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let msg =
        agents_web::console::Tr::new(agents_web::console::Lang::En).t("members-error-last-owner");
    assert!(shows(&r.body, &msg));
    let r = alice.post(&format!("{p}/{ALICE}/remove"), &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        h.store
            .tenant(ws)
            .member(ALICE)
            .await
            .unwrap()
            .unwrap()
            .role,
        TenantRole::Owner
    );
    // With a second owner, stepping down works.
    let r = alice
        .post(&format!("{p}/{BOB}/role"), &csrf, &[("role", "owner")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    // billing-accounts: Alice pays; Bob takes over paying before she steps
    // down.
    h.store
        .billing()
        .take_over_payment(ws, &agents_store::PersonId::from_stored(BOB))
        .await
        .unwrap()
        .unwrap();
    let r = alice
        .post(&format!("{p}/{ALICE}/role"), &csrf, &[("role", "admin")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.store
            .tenant(ws)
            .member(ALICE)
            .await
            .unwrap()
            .unwrap()
            .role,
        TenantRole::Admin
    );
}

/// Invalid role values are refused.
#[tokio::test]
async fn unknown_role_value_is_refused() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let mut alice = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/members");
    let csrf = alice.get(&p).await.csrf();
    for role in ["superuser", "OWNER ", ""] {
        let r = alice
            .post(&format!("{p}/{BOB}/role"), &csrf, &[("role", role)])
            .await;
        assert!(r.status.is_client_error(), "{role:?}: {}", r.status);
    }
    assert_eq!(
        h.store.tenant(ws).member(BOB).await.unwrap().unwrap().role,
        TenantRole::Admin
    );
}

/// Owner can rename; admin cannot (D13).
#[tokio::test]
async fn only_owner_renames_workspace() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let p = format!("/console/w/{ws}/settings");
    let mut bob = h.login(BOB, "Bob").await;
    let r = bob.submit(&p, &p, &[("name", "Bobland")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let mut alice = h.login(ALICE, "Alice").await;
    let r = alice.submit(&p, &p, &[("name", "Acme Renamed")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.store.tenant(ws).info().await.unwrap().unwrap().name,
        "Acme Renamed"
    );
}

// ===========================================================================
// 7.3 invite codes
// ===========================================================================

/// Spec 使用有效邀請碼.
#[tokio::test]
async fn valid_invite_creates_workspace_with_caller_as_owner() {
    let h = H::new().await;
    let inv = h.store.operator().create_invite(None).await.unwrap();
    let mut b = h.login(ALICE, "Alice").await;
    let r = b
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", inv.code.expose()), ("name", "Fresh Co")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let m = h.store.operator().tenants_of_user(ALICE).await.unwrap();
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].role, TenantRole::Owner);
    assert_eq!(m[0].tenant.name, "Fresh Co");
    assert!(r.location().contains(&m[0].tenant.id.to_string()));
    let invites = h.store.operator().list_invites().await.unwrap();
    assert!(invites[0].used_at.is_some(), "invite marked used");
    assert!(!b.get(&r.location()).await.body.contains(inv.code.expose()));
}

/// Spec 邀請碼已用過或過期: refused, no tenant info leaked, code not echoed.
#[tokio::test]
async fn used_or_expired_invites_are_refused_without_leaks() {
    let h = H::new().await;
    let used = h.store.operator().create_invite(None).await.unwrap();
    let mut carol = h.login(CAROL, "Carol").await;
    let r = carol
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", used.code.expose()), ("name", "Carol Secret Co")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let expired = h
        .store
        .operator()
        .create_invite(Some(h.clock.now() - Duration::minutes(5)))
        .await
        .unwrap();
    let mut b = h.login(ALICE, "Alice").await;
    let tr = agents_web::console::Tr::new(agents_web::console::Lang::En);
    for code in [used.code.expose(), expired.code.expose()] {
        let r = b
            .submit(
                "/console/workspaces/new",
                "/console/workspaces",
                &[("code", code), ("name", "Mine")],
            )
            .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(shows(&r.body, &tr.t("workspaces-error-code-invalid")));
        assert!(!r.body.contains("Carol Secret Co"));
        assert!(!r.body.contains(code), "code echoed back");
    }
    assert!(
        h.store
            .operator()
            .tenants_of_user(ALICE)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(h.store.operator().list_tenants().await.unwrap().len(), 1);
}

/// D13: five wrong codes lock the Discord user for 15 minutes — even from a
/// new session — while other users are unaffected.
#[tokio::test]
async fn invite_lockout_is_per_user_and_survives_relogin() {
    let h = H::new().await;
    let inv = h.store.operator().create_invite(None).await.unwrap();
    let mut b = h.login(ALICE, "Alice").await;
    for _ in 0..5 {
        let r = b
            .submit(
                "/console/workspaces/new",
                "/console/workspaces",
                &[("code", "not-a-real-code"), ("name", "Mine")],
            )
            .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    // New browser, new session, same Discord user.
    let mut b2 = h.login(ALICE, "Alice").await;
    let r = b2
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", inv.code.expose()), ("name", "Mine")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "locked out");
    assert!(
        h.store.operator().list_invites().await.unwrap()[0]
            .used_at
            .is_none()
    );
    h.clock.advance(Duration::minutes(14));
    let r = b2
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", inv.code.expose()), ("name", "Mine")],
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "still locked at 14 min"
    );
    h.clock.advance(Duration::minutes(2));
    let r = b2
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", inv.code.expose()), ("name", "Mine")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
}

/// An invite code works only once even when two users race for it.
#[tokio::test]
async fn invite_code_is_single_use_across_users() {
    let h = H::new().await;
    let inv = h.store.operator().create_invite(None).await.unwrap();
    let mut a = h.login(ALICE, "Alice").await;
    let mut c = h.login(CAROL, "Carol").await;
    let ca = a.get("/console/workspaces/new").await.csrf();
    let cc = c.get("/console/workspaces/new").await.csrf();
    let r1 = a
        .post(
            "/console/workspaces",
            &ca,
            &[("code", inv.code.expose()), ("name", "A")],
        )
        .await;
    let r2 = c
        .post(
            "/console/workspaces",
            &cc,
            &[("code", inv.code.expose()), ("name", "C")],
        )
        .await;
    assert_eq!(r1.status, StatusCode::SEE_OTHER);
    assert_eq!(r2.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(h.store.operator().list_tenants().await.unwrap().len(), 1);
}

/// Unauthenticated access to workspace and workspace-creation pages goes to
/// sign-in; an unauthenticated POST creates nothing.
#[tokio::test]
async fn signed_out_users_cannot_create_or_view() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let inv = h.store.operator().create_invite(None).await.unwrap();
    let mut anon = h.browser();
    for p in [format!("/console/w/{ws}"), "/console/workspaces".to_owned()] {
        let r = anon.get(&p).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{p}");
        assert!(r.location().starts_with("/console/login"), "{p}");
    }
    let login = anon.get("/console/login").await;
    let r = anon
        .post(
            "/console/workspaces",
            &login.csrf(),
            &[("code", inv.code.expose()), ("name", "Anon")],
        )
        .await;
    assert_ne!(r.status, StatusCode::OK);
    assert_eq!(h.store.operator().list_tenants().await.unwrap().len(), 1);
    assert!(
        h.store.operator().list_invites().await.unwrap()[0]
            .used_at
            .is_none()
    );
}
