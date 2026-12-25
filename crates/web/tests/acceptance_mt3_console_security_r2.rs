//! Black-box acceptance tests (track F, round 2) for console sign-in,
//! sessions, the request guard and cross-tenant isolation: angles round 1
//! did not cover (client-chosen session ids, cancelled sign-ins, non-POST
//! methods, uniform 404 bodies for foreign sub-resources, workspaces being
//! deleted, suspended workspaces, HTML injection, owner hand-over,
//! consecutive invite failures).
//!
//! Sources: web-console spec (以 Discord 登入, Session 安全, 防止跨站請求),
//! tenant-management spec (以邀請碼建立租戶, 租戶成員與角色, 租戶之間的隔離,
//! 營運者停權與恢復租戶, 刪除租戶), design D7 / D13, tasks 7.1–7.3.

mod acceptance_mt3_common;

use acceptance_mt3_common::*;
use agents_core::{TenantId, TenantRole};
use axum::body::Body;
use axum::http::{StatusCode, header};
use chrono::Duration;

// ===========================================================================
// 7.1 sign-in and sessions
// ===========================================================================

/// A session cookie value chosen by someone else (session fixation) is
/// never adopted: sign-in issues a fresh random id and the planted value
/// stays worthless.
#[tokio::test]
async fn planted_session_id_is_not_adopted() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let planted = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned();
    assert_eq!(planted.len(), 43);
    let mut b = h.browser();
    b.cookies.insert(SESSION_COOKIE.into(), planted.clone());
    let r = b.sign_in(&h, ALICE, "Alice").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let issued = b.session().expect("session cookie issued");
    assert_ne!(issued, planted, "server must not adopt a client-chosen id");
    assert!(issued.len() >= 32, "session id is long and random");

    // The planted value does not open the victim's workspace.
    let mut attacker = h.browser();
    attacker
        .cookies
        .insert(SESSION_COOKIE.into(), planted.clone());
    let r = attacker.get(&format!("/console/w/{ws}")).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(r.location().starts_with("/console/login"));
    // The real cookie does.
    assert_eq!(
        b.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );
}

/// Two sign-ins never share a session id, and signing in again after logout
/// yields a new id while the old one stays dead.
#[tokio::test]
async fn every_sign_in_gets_a_new_session_id() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let first = b.session().unwrap();
    let mut other = h.login(ALICE, "Alice").await;
    assert_ne!(other.session().unwrap(), first);

    let csrf = b.get(&format!("/console/w/{ws}")).await.csrf();
    let r = b.post("/console/logout", &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(b.session().is_none(), "logout clears the cookie");
    // Logging out one browser does not sign the user out elsewhere.
    assert_eq!(
        other.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );

    let r = b.sign_in(&h, ALICE, "Alice").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let again = b.session().unwrap();
    assert_ne!(again, first);
    let mut stale = h.browser();
    stale.cookies.insert(SESSION_COOKIE.into(), first);
    let r = stale.get(&format!("/console/w/{ws}")).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "old id stays invalid");
}

/// Cancelling in Discord (`error=access_denied`) creates no session and the
/// state cannot be reused afterwards with a code.
#[tokio::test]
async fn cancelled_sign_in_burns_the_state() {
    let h = H::new().await;
    let mut b = h.browser();
    let state = b.begin_login().await;
    let r = b
        .get(&format!(
            "/console/auth/callback?error=access_denied&state={state}"
        ))
        .await;
    assert!(
        r.status == StatusCode::SEE_OTHER || r.status.is_client_error(),
        "{}",
        r.status
    );
    assert!(b.session().is_none(), "no session after cancelling");
    let code = format!("acc-code-late-{}", rand_suffix());
    h.discord
        .codes
        .lock()
        .unwrap()
        .insert(code.clone(), (ALICE.into(), "Alice".into()));
    let r = b
        .get(&format!("/console/auth/callback?code={code}&state={state}"))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "state already used");
    assert!(b.session().is_none());
    assert!(
        h.discord.token_calls.lock().unwrap().is_empty(),
        "no token exchange for a burnt state"
    );
}

/// A callback with a valid state but no code is rejected and burns the
/// state too.
#[tokio::test]
async fn callback_without_code_burns_the_state() {
    let h = H::new().await;
    let mut b = h.browser();
    let state = b.begin_login().await;
    let r = b
        .get(&format!("/console/auth/callback?state={state}"))
        .await;
    assert!(r.status.is_client_error(), "{}", r.status);
    assert!(b.session().is_none());
    let code = format!("acc-code-x-{}", rand_suffix());
    h.discord
        .codes
        .lock()
        .unwrap()
        .insert(code.clone(), (ALICE.into(), "Alice".into()));
    let r = b
        .get(&format!("/console/auth/callback?code={code}&state={state}"))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(b.session().is_none());
}

/// The token exchange sends the same redirect URI the authorize request
/// used (Discord rejects mismatches) and authenticates with the client
/// secret only in the back channel.
#[tokio::test]
async fn token_exchange_matches_authorize_request() {
    let h = H::new().await;
    let mut b = h.browser();
    let page = b.get("/console/login").await;
    let r = b.post("/console/auth/discord", &page.csrf(), &[]).await;
    let loc = url::Url::parse(&r.location()).unwrap();
    assert!(
        !r.location().contains(CLIENT_SECRET),
        "secret in the front channel"
    );
    let q: std::collections::HashMap<String, String> = loc.query_pairs().into_owned().collect();
    let redirect = q.get("redirect_uri").cloned().expect("redirect_uri");
    assert_eq!(redirect, format!("{ORIGIN}/console/auth/callback"));
    assert_eq!(q.get("response_type").map(String::as_str), Some("code"));
    let state = q.get("state").cloned().unwrap();
    let code = format!("acc-code-r-{}", rand_suffix());
    h.discord
        .codes
        .lock()
        .unwrap()
        .insert(code.clone(), (ALICE.into(), "Alice".into()));
    let r = b
        .get(&format!("/console/auth/callback?code={code}&state={state}"))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let calls = h.discord.token_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let form: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(calls[0].as_bytes())
            .into_owned()
            .collect();
    assert_eq!(form.get("redirect_uri"), Some(&redirect));
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(form.get("code"), Some(&code));
}

// ===========================================================================
// 7.2 request guard
// ===========================================================================

/// State changes only via POST: PUT / PATCH / DELETE with a valid token and
/// origin change nothing.
#[tokio::test]
async fn other_methods_never_change_state() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Writer", "writer").await;
    let base = format!("/console/w/{ws}");
    let csrf = b.get(&base).await.csrf();
    let attempts: Vec<(String, Vec<(&str, &str)>)> = vec![
        (
            format!("{base}/agents/writer/delete"),
            vec![("confirm", "writer")],
        ),
        (
            format!("{base}/agents/writer"),
            agent_form("Hijacked", "writer", MODEL_B),
        ),
        (format!("{base}/agents/writer/disable"), vec![]),
        (format!("{base}/settings"), vec![("name", "Hijacked")]),
        (format!("{base}/members/{BOB}/remove"), vec![]),
        (format!("{base}/delete"), vec![("confirm_name", "Acme")]),
        ("/console/logout".to_owned(), vec![]),
    ];
    for method in ["PUT", "PATCH", "DELETE"] {
        for (path, fields) in &attempts {
            let mut all = vec![("csrf", csrf.as_str())];
            all.extend_from_slice(fields);
            let body = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&all)
                .finish();
            let req = b
                .req(method, path)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::ORIGIN, ORIGIN)
                .body(Body::from(body))
                .unwrap();
            let r = b.send(req).await;
            assert!(
                !r.status.is_success() && !r.status.is_redirection(),
                "{method} {path}: {}",
                r.status
            );
        }
    }
    let a = h.agent(ws, "writer").expect("agent kept");
    assert_eq!(a.name, "Writer");
    assert!(!a.disabled);
    let t = h.store.tenant(ws);
    assert_eq!(t.info().await.unwrap().unwrap().name, "Acme");
    assert!(t.member(BOB).await.unwrap().is_some());
    assert!(b.session().is_some());
    assert_eq!(b.get(&base).await.status, StatusCode::OK, "still signed in");
}

/// Every 404 a member can provoke — a foreign workspace, a nonexistent one,
/// and foreign or missing agents, servers and members inside their own
/// workspace — has the same status and the same body.
#[tokio::test]
async fn foreign_sub_resources_get_the_same_404_body() {
    let h = H::new().await;
    let mine = h.ws("Mine Inc", ALICE).await;
    let theirs = h.ws("Hidden Corp", CAROL).await;
    h.add_admin(theirs, DAVE).await;
    h.store
        .tenant(theirs)
        .allow_guild("300000000000000077")
        .await
        .unwrap();
    let mut carol = h.login(CAROL, "Carol").await;
    make_agent(&mut carol, theirs, "Secret Agent", "secretagent").await;

    let mut b = h.login(ALICE, "Alice").await;
    let base = format!("/console/w/{mine}");
    let paths = [
        format!("/console/w/{theirs}"),
        format!("/console/w/{theirs}/agents/secretagent"),
        format!("/console/w/{}", TenantId::random()),
        format!("{base}/agents/secretagent"),
        format!("{base}/agents/nosuchagent"),
        format!("{base}/agents/secretagent/delete"),
        format!("{base}/servers/300000000000000077/remove"),
        format!("{base}/servers/300000000000000078/remove"),
        format!("{base}/members/{DAVE}/remove"),
        format!("{base}/members/{CAROL}/remove"),
        format!("{base}/members/200000000000000099/remove"),
    ];
    let mut bodies = Vec::new();
    for p in &paths {
        let r = b.get(p).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{p}");
        for leak in ["Hidden Corp", "Secret Agent", "Carol"] {
            assert!(!r.body.contains(leak), "{p} leaks {leak}");
        }
        bodies.push((p.clone(), r.body));
    }
    let first = &bodies[0].1;
    for (p, body) in &bodies[1..] {
        assert_eq!(
            body, first,
            "404 body of {p} differs from a foreign workspace"
        );
    }
}

/// Deleting an agent of another workspace through one's own workspace URL
/// (with that agent's ID) is a 404 and leaves it alone.
#[tokio::test]
async fn foreign_agent_cannot_be_changed_through_own_workspace() {
    let h = H::new().await;
    let mine = h.ws("Mine", ALICE).await;
    let theirs = h.ws("Theirs", CAROL).await;
    let mut carol = h.login(CAROL, "Carol").await;
    make_agent(&mut carol, theirs, "Theirs Only", "theirsonly").await;
    let mut b = h.login(ALICE, "Alice").await;
    let base = format!("/console/w/{mine}");
    let csrf = b.get(&base).await.csrf();
    for (p, f) in [
        (
            format!("{base}/agents/theirsonly/delete"),
            vec![("confirm", "theirsonly")],
        ),
        (format!("{base}/agents/theirsonly/disable"), vec![]),
        (
            format!("{base}/agents/theirsonly"),
            agent_form("Pwned", "theirsonly", MODEL_B),
        ),
    ] {
        let r = b.post(&p, &csrf, &f).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{p}");
    }
    let a = h.agent(theirs, "theirsonly").expect("kept");
    assert_eq!(a.name, "Theirs Only");
    assert!(!a.disabled);
    assert!(h.agent(mine, "theirsonly").is_none());
}

/// An admin role can only be added for a server allowed in *this*
/// workspace, and roles of other workspaces cannot be removed through it.
#[tokio::test]
async fn admin_roles_stay_inside_the_workspace() {
    let h = H::new().await;
    let mine = h.ws("Mine", ALICE).await;
    let theirs = h.ws("Theirs", CAROL).await;
    let g = "300000000000000055";
    let t = h.store.tenant(theirs);
    t.allow_guild(g).await.unwrap();
    t.add_admin_role(g, "320000000000000055").await.unwrap();
    let mut b = h.login(ALICE, "Alice").await;
    let base = format!("/console/w/{mine}");
    let csrf = b.get(&format!("{base}/servers")).await.csrf();
    let r = b
        .post(
            &format!("{base}/roles"),
            &csrf,
            &[("guild_id", g), ("role_id", "320000000000000056")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(h.store.tenant(mine).admin_roles().await.unwrap().is_empty());
    let r = b
        .post(
            &format!("{base}/roles/320000000000000055/remove"),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(t.admin_roles().await.unwrap().len(), 1);
}

/// A workspace being deleted is gone for its members: 404 like a foreign
/// one, and not offered in the picker.
#[tokio::test]
async fn workspace_being_deleted_is_hidden() {
    let h = H::new().await;
    let ws = h.ws("Vanishing Ltd", ALICE).await;
    let keep = h.ws("Staying Ltd", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    assert_eq!(
        b.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );
    h.store.operator().mark_deleting(ws).await.unwrap();
    let r = b.get(&format!("/console/w/{ws}/agents")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let foreign = b.get(&format!("/console/w/{}", TenantId::random())).await;
    assert_eq!(r.body, foreign.body);
    let csrf = b.get(&format!("/console/w/{keep}")).await.csrf();
    let r = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &agent_form("Late", "late", MODEL_B),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(h.agent(ws, "late").is_none());
    let picker = b.get("/console/workspaces").await;
    assert!(picker.body.contains("Staying Ltd"));
    assert!(!picker.body.contains("Vanishing Ltd"));
    let other = b.get(&format!("/console/w/{keep}")).await;
    assert!(
        !other.body.contains("Vanishing Ltd"),
        "not in the workspace switcher"
    );
}

/// After the owner deletes a workspace, another member's live session gets
/// the 404 page there at once and keeps working elsewhere.
#[tokio::test]
async fn deleted_workspace_locks_out_other_members() {
    let h = H::new().await;
    let ws = h.ws("Gone Co", ALICE).await;
    let bobs = h.ws("Bob Co", BOB).await;
    h.add_admin(ws, BOB).await;
    let mut bob = h.login(BOB, "Bob").await;
    assert_eq!(
        bob.get(&format!("/console/w/{ws}/agents")).await.status,
        StatusCode::OK
    );
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/delete");
    let csrf = b.get(&p).await.csrf();
    let r = b.post(&p, &csrf, &[("confirm_name", "Gone Co")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        bob.get(&format!("/console/w/{ws}/agents")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        bob.get(&format!("/console/w/{bobs}")).await.status,
        StatusCode::OK
    );
    assert!(
        !bob.get("/console/workspaces")
            .await
            .body
            .contains("Gone Co")
    );
}

/// Suspended workspaces refuse every write with 409 and change nothing
/// (operator 停權: the tenant becomes read-only for its members).
#[tokio::test]
async fn suspended_workspace_refuses_all_writes() {
    let h = H::with(Opts {
        db_file: None,
        support_url: Some("https://support.example/suspended"),
    })
    .await;
    let ws = h.ws("Paused Co", ALICE).await;
    h.add_admin(ws, BOB).await;
    h.store
        .tenant(ws)
        .allow_guild("300000000000000031")
        .await
        .unwrap();
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Writer", "writer").await;
    let token = bot_token("Su55");
    h.fake_bot(&token, "310000000000000031", "paused-bot", true);
    let bot = format!("/console/w/{ws}/bot");
    b.submit(&bot, &bot, &[("token", &token)]).await;
    let base = format!("/console/w/{ws}");
    let csrf = b.get(&base).await.csrf();
    h.store.operator().suspend(ws).await.unwrap();

    let page = b.get(&base).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("https://support.example/suspended"),
        "support link on the suspension page"
    );
    let attempts: Vec<(String, Vec<(&str, &str)>)> = vec![
        (format!("{base}/settings"), vec![("name", "Renamed")]),
        (format!("{base}/members"), vec![("user_id", CAROL)]),
        (format!("{base}/members/{BOB}/remove"), vec![]),
        (
            format!("{base}/agents/writer/delete"),
            vec![("confirm", "writer")],
        ),
        (format!("{base}/agents/writer/disable"), vec![]),
        (format!("{base}/bot/remove"), vec![]),
        (
            format!("{base}/servers"),
            vec![("guild_id", "300000000000000032")],
        ),
        (format!("{base}/servers/300000000000000031/remove"), vec![]),
        (
            format!("{base}/delete"),
            vec![("confirm_name", "Paused Co")],
        ),
    ];
    for (p, f) in &attempts {
        let r = b.post(p, &csrf, f).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{p}");
    }
    let t = h.store.tenant(ws);
    assert_eq!(t.info().await.unwrap().unwrap().name, "Paused Co");
    assert_eq!(t.members().await.unwrap().len(), 2);
    assert!(t.bot().await.unwrap().is_some());
    assert_eq!(t.guilds().await.unwrap().len(), 1);
    let a = h.agent(ws, "writer").expect("agent kept");
    assert!(!a.disabled);
    assert!(h.store.operator().tenant(ws).await.unwrap().is_some());
}

/// Clickjacking and caching: console pages cannot be framed and pages with
/// CSRF tokens are not stored by caches.
#[tokio::test]
async fn pages_cannot_be_framed_or_cached() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    for p in [
        format!("/console/w/{ws}/settings"),
        format!("/console/w/{ws}/delete"),
        "/console/login".to_owned(),
    ] {
        let r = b.get(&p).await;
        let xfo = r
            .headers
            .get(header::X_FRAME_OPTIONS)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let csp = r
            .headers
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            xfo.eq_ignore_ascii_case("DENY") || csp.contains("frame-ancestors 'none'"),
            "{p} can be framed"
        );
        let cc = r
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if p != "/console/login" {
            assert!(cc.contains("no-store"), "{p}: Cache-Control {cc:?}");
        }
    }
}

// ===========================================================================
// HTML injection
// ===========================================================================

/// User-controlled text (Discord display name, workspace name, agent name,
/// query strings) is escaped everywhere it appears, flash messages
/// included.
#[tokio::test]
async fn user_text_is_html_escaped() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let evil_user = "<script>alert('user')</script>";
    let evil_ws = "<img src=x onerror=alert(1)>";
    let evil_agent = "\"><svg onload=alert(2)>";
    let mut b = h.login(ALICE, evil_user).await;
    let base = format!("/console/w/{ws}");
    let r = b
        .submit(
            &format!("{base}/settings"),
            &format!("{base}/settings"),
            &[("name", evil_ws)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = make_agent(&mut b, ws, evil_agent, "evil").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let mut pages = Vec::new();
    // The page right after the redirect carries the flash with the name.
    pages.push(b.get(&r.location()).await);
    for p in [
        base.clone(),
        format!("{base}/agents"),
        format!("{base}/agents/evil"),
        format!("{base}/members"),
        format!("{base}/settings"),
        "/console/workspaces".to_owned(),
        format!("{base}/usage?month=%22%3E%3Cscript%3Ealert(3)%3C/script%3E"),
    ] {
        pages.push(b.get(&p).await);
    }
    // A 422 re-render keeps the typed value — escaped.
    let r = b
        .submit(
            &format!("{base}/agents/new"),
            &format!("{base}/agents"),
            &agent_form(evil_agent, "evil", MODEL_B),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    pages.push(r);
    for (i, r) in pages.iter().enumerate() {
        for raw in [
            "<script>alert('user')",
            "<script>alert(3)",
            "<img src=x",
            "<svg onload",
        ] {
            assert!(!r.body.contains(raw), "page #{i} contains raw {raw:?}");
        }
    }
    assert!(
        pages.iter().any(|r| r.body.contains(&esc(evil_ws))),
        "workspace name shown (escaped)"
    );
}

// ===========================================================================
// 7.3 members and invites
// ===========================================================================

/// An owner can hand over: promote an admin to owner, then leave. The
/// leaver loses access at once; the new owner manages members.
#[tokio::test]
async fn owner_can_hand_over_and_leave() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let mut alice = h.login(ALICE, "Alice").await;
    let base = format!("/console/w/{ws}");
    let csrf = alice.get(&format!("{base}/members")).await.csrf();
    let r = alice
        .post(
            &format!("{base}/members/{BOB}/role"),
            &csrf,
            &[("role", "owner")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // billing-accounts: Alice pays, so she cannot leave yet ...
    let r = alice
        .post(&format!("{base}/members/{ALICE}/remove"), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    // ... until Bob takes over paying in the settings (confirmation needed).
    let mut bob = h.login(BOB, "Bob").await;
    let bob_csrf = bob.get(&format!("{base}/settings")).await.csrf();
    let r = bob
        .post(&format!("{base}/settings/payer"), &bob_csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    let r = bob
        .post(
            &format!("{base}/settings/payer"),
            &bob_csrf,
            &[("confirm", "yes")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = alice
        .post(&format!("{base}/members/{ALICE}/remove"), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        alice.get(&base).await.status,
        StatusCode::NOT_FOUND,
        "the leaver lost access"
    );
    let t = h.store.tenant(ws);
    assert!(t.member(ALICE).await.unwrap().is_none());
    assert_eq!(
        t.member(BOB).await.unwrap().unwrap().role,
        TenantRole::Owner
    );
    // The remaining sole owner cannot leave or demote themselves.
    let mut bob = h.login(BOB, "Bob").await;
    let csrf = bob.get(&format!("{base}/members")).await.csrf();
    let r = bob
        .post(&format!("{base}/members/{BOB}/remove"), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let r = bob
        .post(
            &format!("{base}/members/{BOB}/role"),
            &csrf,
            &[("role", "admin")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        t.member(BOB).await.unwrap().unwrap().role,
        TenantRole::Owner
    );
}

/// The add-member form validates Discord IDs and refuses existing members;
/// a padded valid ID is accepted as admin.
#[tokio::test]
async fn add_member_validation() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_admin(ws, BOB).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/members");
    let csrf = b.get(&p).await.csrf();
    for bad in [
        "",
        "abc",
        "12345",
        "2000000000000000011234567",
        "-1",
        BOB,
        ALICE,
    ] {
        let r = b.post(&p, &csrf, &[("user_id", bad)]).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad:?}");
    }
    assert_eq!(h.store.tenant(ws).members().await.unwrap().len(), 2);
    let padded = format!("  {CAROL}  ");
    let r = b.post(&p, &csrf, &[("user_id", &padded)]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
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

/// The lockout counts *consecutive* failures (D13): a successful redemption
/// resets the counter.
#[tokio::test]
async fn invite_failures_reset_after_success() {
    let h = H::new().await;
    let inv1 = h.store.operator().create_invite(None).await.unwrap();
    let inv2 = h.store.operator().create_invite(None).await.unwrap();
    let mut b = h.login(ALICE, "Alice").await;
    let fail = |b: &mut B| {
        let mut b = b.clone();
        async move {
            let r = b
                .submit(
                    "/console/workspaces/new",
                    "/console/workspaces",
                    &[("code", "definitely-wrong"), ("name", "X")],
                )
                .await;
            assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
        }
    };
    for _ in 0..4 {
        fail(&mut b).await;
    }
    let r = b
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", inv1.code.expose()), ("name", "First")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    for _ in 0..4 {
        fail(&mut b).await;
    }
    let r = b
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", inv2.code.expose()), ("name", "Second")],
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::SEE_OTHER,
        "4 failures after a success must not lock: {}",
        r.body
    );
    assert_eq!(
        h.store
            .operator()
            .tenants_of_user(ALICE)
            .await
            .unwrap()
            .len(),
        2
    );
}

/// The lockout message appears on the fifth consecutive failure and a
/// valid code is refused while locked; the lock is per Discord user.
#[tokio::test]
async fn fifth_failure_locks_only_that_user() {
    let h = H::new().await;
    let inv = h.store.operator().create_invite(None).await.unwrap();
    let mut alice = h.login(ALICE, "Alice").await;
    for _ in 0..5 {
        alice
            .submit(
                "/console/workspaces/new",
                "/console/workspaces",
                &[("code", "nope-nope"), ("name", "X")],
            )
            .await;
    }
    let r = alice
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", inv.code.expose()), ("name", "Mine")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    // Another user is not affected.
    let mut bob = h.login(BOB, "Bob").await;
    let r = bob
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", inv.code.expose()), ("name", "Bobs")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    h.clock.advance(Duration::minutes(16));
    assert!(
        h.store
            .operator()
            .tenants_of_user(ALICE)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Two callbacks racing with the same state (e.g. a double-clicked or
/// intercepted link) yield at most one session.
#[tokio::test]
async fn racing_callbacks_with_one_state_yield_one_session() {
    let h = H::new().await;
    let mut b = h.browser();
    let state = b.begin_login().await;
    let code1 = format!("acc-code-race1-{}", rand_suffix());
    let code2 = format!("acc-code-race2-{}", rand_suffix());
    for c in [&code1, &code2] {
        h.discord
            .codes
            .lock()
            .unwrap()
            .insert(c.clone(), (ALICE.into(), "Alice".into()));
    }
    let mut b1 = b.clone();
    let mut b2 = b.clone();
    let u1 = format!("/console/auth/callback?code={code1}&state={state}");
    let u2 = format!("/console/auth/callback?code={code2}&state={state}");
    let (r1, r2) = tokio::join!(b1.get(&u1), b2.get(&u2));
    let ok = [&r1, &r2]
        .iter()
        .filter(|r| r.status == StatusCode::SEE_OTHER && r.location() == "/console")
        .count();
    assert_eq!(ok, 1, "{} / {}", r1.status, r2.status);
}

/// An oversized form body is refused before any handler runs.
#[tokio::test]
async fn oversized_form_changes_nothing() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let huge = "x".repeat(3 * 1024 * 1024);
    let mut f = agent_form("Big", "big", MODEL_B);
    f.retain(|(k, _)| *k != "instructions");
    f.push(("instructions", &huge));
    let r = b
        .submit(
            &format!("/console/w/{ws}/agents/new"),
            &format!("/console/w/{ws}/agents"),
            &f,
        )
        .await;
    assert!(r.status.is_client_error(), "{}", r.status);
    assert!(h.agent(ws, "big").is_none());
}

/// Encoded traversal or odd IDs in resource paths are plain 404s.
#[tokio::test]
async fn odd_resource_ids_are_404() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Writer", "writer").await;
    let base = format!("/console/w/{ws}");
    for p in [
        format!("{base}/agents/..%2F..%2Fetc"),
        format!("{base}/agents/WRITER"),
        format!("{base}/agents/writer%00"),
        format!("{base}/servers/abc/remove"),
        format!("{base}/members/..%2Fadmin/remove"),
        "/console/w/not-a-uuid/agents".to_owned(),
        "/console/w/%2e%2e/agents".to_owned(),
    ] {
        let r = b.get(&p).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{p}");
    }
}
