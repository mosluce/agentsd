//! Acceptance (console-line-login): written by the blind tester.
//!
//! Black-box tests from `openspec/changes/console-line-login/specs/`:
//! web-console, user-accounts, tenant-management and security-audit-log.

#[allow(unused_imports)]
use super::*;

use std::net::IpAddr;
use std::time::Duration as StdDuration;

use agents_store::{IdentityKind, PersonId, SecurityEvent, SecurityEventFilter, SecurityEventKind};

use crate::edge::ClientIp;

const L1: &str = "U11111111111111111111111111111111";
const L2: &str = "U22222222222222222222222222222222";
/// A Discord id that never signed in anywhere.
const NEWBIE: &str = "100000000000000009";
const IP: &str = "198.51.100.23";

fn en() -> Tr {
    Tr::new(Lang::En)
}

fn ip() -> IpAddr {
    IP.parse().unwrap()
}

/// A browser whose requests come from `IP` (as the edge layer resolves it).
fn browser_from(h: &Harness) -> Browser {
    let addr = ip();
    let router = h.router.clone().layer(axum::middleware::from_fn(
        move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.extensions_mut().insert(ClientIp(addr));
            next.run(req).await
        },
    ));
    Browser {
        router,
        cookies: BTreeMap::new(),
        accept_language: None,
    }
}

async fn person(h: &Harness, kind: IdentityKind, ext: &str) -> Option<PersonId> {
    h.store
        .accounts()
        .person_by_identity(kind, ext)
        .await
        .unwrap()
}

/// A fresh browser signed in with LINE as `line_user`.
async fn line_signed_in(h: &Harness, line_user: &str, name: &str) -> Browser {
    let mut b = h.browser();
    let resp = b.login_line(h, line_user, name).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert!(b.session_cookie().is_some());
    b
}

/// The page a response leads to: follows one redirect, else the response.
async fn landed(b: &mut Browser, resp: Resp) -> Resp {
    if resp.status == StatusCode::SEE_OTHER || resp.status == StatusCode::FOUND {
        let loc = resp.location().to_owned();
        b.get(&loc).await
    } else {
        resp
    }
}

/// The `<li data-identity="kind">…</li>` block of the account page.
fn identity_item<'a>(body: &'a str, kind: &str) -> Option<&'a str> {
    let open = format!("data-identity=\"{kind}\"");
    let s = body.find(&open)?;
    let rest = &body[s..];
    let e = rest.find("</li>").unwrap_or(rest.len());
    Some(&rest[..e])
}

async fn all_events(h: &Harness) -> Vec<SecurityEvent> {
    h.store
        .security_events()
        .query(&SecurityEventFilter {
            limit: Some(10_000),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap()
}

/// Waits until an event of `kind` is stored (writes run in the
/// background); returns all events of that kind.
async fn wait_kind(h: &Harness, kind: SecurityEventKind) -> Vec<SecurityEvent> {
    for _ in 0..200 {
        if all_events(h).await.iter().any(|e| e.kind == kind) {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    all_events(h)
        .await
        .into_iter()
        .filter(|e| e.kind == kind)
        .collect()
}

fn columns(e: &SecurityEvent) -> String {
    format!(
        "{} {:?} {:?} {:?} {:?} {:?}",
        e.kind.as_str(),
        e.tenant.map(|t| t.to_string()),
        e.actor_user_id,
        e.subject,
        e.client_ip.map(|i| i.to_string()),
        e.detail
    )
}

/// The `hero-note` paragraphs of the landing page.
fn hero_notes(body: &str) -> Vec<&str> {
    body.match_indices("<p class=\"hero-note\">")
        .map(|(i, m)| {
            let rest = &body[i + m.len()..];
            &rest[..rest.find("</p>").unwrap()]
        })
        .collect()
}

async fn landing(h: &Harness, lang: Lang) -> String {
    let mut b = h.browser();
    b.cookies.insert("lang".into(), lang.code().into());
    let r = b.get("/").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r.body
}

/// Starts a LINE sign-in on `b`; returns the LINE authorize redirect.
async fn start_line(b: &mut Browser) -> Resp {
    let page = b.get("/console/login").await;
    assert_eq!(page.status, StatusCode::OK);
    let resp = b.post("/console/auth/line", &page.csrf(), &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    resp
}

fn assert_rejected_restart(resp: &Resp) {
    assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{}", resp.body);
    assert!(
        has(&resp.body, &en().t("auth-error-state")),
        "asks to start again: {}",
        resp.body
    );
}

// ===== web-console: 以 Discord 或 LINE 登入 =====================================

// Scenario: 以 LINE 首次登入
#[tokio::test]
async fn web_first_line_sign_in_enters_the_line_account_and_asks_for_invite() {
    let h = Harness::with_line_login(true).await;
    let mut b = h.browser();
    let redirect = start_line(&mut b).await;
    // Minimal permission, one-time state and nonce, our channel.
    let url = url::Url::parse(redirect.location()).unwrap();
    assert_eq!(url.host_str(), Some("access.line.me"), "{url}");
    let q: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(q["client_id"], LINE_CHANNEL_ID);
    let scopes: BTreeSet<&str> = q["scope"].split(' ').collect();
    assert!(scopes.contains("openid"), "{scopes:?}");
    assert!(!scopes.contains("email"), "no email scope: {scopes:?}");
    assert!(q.get("state").is_some_and(|s| !s.is_empty()));
    assert!(q.get("nonce").is_some_and(|s| !s.is_empty()));

    let state = Browser::redirect_state(&redirect);
    h.line_will_return(L1, "Fang");
    let resp = b
        .get(&format!(
            "/console/auth/line/callback?code=c0de&state={state}"
        ))
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert!(b.session_cookie().is_some());
    assert!(person(&h, IdentityKind::Line, L1).await.is_some());
    let home = b.get("/console").await;
    assert_eq!(home.location(), "/console/workspaces/new");
    let page = b.get("/console/workspaces/new").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Fang"), "{}", page.body);
}

// Scenario: 平台未設定 LINE Login
#[tokio::test]
async fn web_without_line_login_only_discord_is_offered() {
    let h = Harness::new().await;
    let mut b = h.browser();
    let page = b.get("/console/login").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("data-login=\"discord\""));
    assert!(!page.body.contains("data-login=\"line\""));
    assert!(!page.body.contains("/console/auth/line"));
    // Posting to the LINE start anyway does not go to LINE.
    let resp = b.post("/console/auth/line", &page.csrf(), &[]).await;
    assert!(
        !resp.location().contains("line.me"),
        "{:?} {}",
        resp.status,
        resp.location()
    );
}

// Scenario: 偽造的回呼 (Discord: unknown, used, other browser's state)
#[tokio::test]
async fn web_forged_discord_callback_is_rejected() {
    let h = Harness::with_line_login(true).await;
    // Unknown state.
    let mut b = h.browser();
    b.start_login().await;
    h.discord
        .users
        .lock()
        .unwrap()
        .insert("cf".into(), (OWNER.into(), "Mei".into()));
    let resp = b
        .get("/console/auth/callback?code=cf&state=forgedforgedforgedforgedforgedforgedforgedf")
        .await;
    assert_rejected_restart(&resp);
    assert!(b.session_cookie().is_none());

    // Used state.
    let mut b = h.browser();
    let (_, state) = b.start_login().await;
    h.discord
        .users
        .lock()
        .unwrap()
        .insert("cu".into(), (OWNER.into(), "Mei".into()));
    let ok = b
        .get(&format!("/console/auth/callback?code=cu&state={state}"))
        .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    let mut again = h.browser();
    again.get("/console/login").await;
    let resp = again
        .get(&format!("/console/auth/callback?code=cu&state={state}"))
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(again.session_cookie().is_none());

    // Another browser's state.
    let mut victim = h.browser();
    let (_, state) = victim.start_login().await;
    h.discord
        .users
        .lock()
        .unwrap()
        .insert("co".into(), (OWNER.into(), "Mei".into()));
    let mut other = h.browser();
    other.get("/console/login").await;
    let resp = other
        .get(&format!("/console/auth/callback?code=co&state={state}"))
        .await;
    assert_rejected_restart(&resp);
    assert!(other.session_cookie().is_none());
}

// Scenario: 偽造的回呼 (LINE: unknown, used, other browser's state)
#[tokio::test]
async fn web_forged_line_callback_is_rejected() {
    let h = Harness::with_line_login(true).await;
    // Unknown state.
    let mut b = h.browser();
    start_line(&mut b).await;
    h.line_will_return(L1, "Fang");
    let resp = b
        .get("/console/auth/line/callback?code=c0de&state=forgedforgedforgedforgedforgedforgedforgedf")
        .await;
    assert_rejected_restart(&resp);
    assert!(b.session_cookie().is_none());
    assert!(person(&h, IdentityKind::Line, L1).await.is_none());

    // Used state: replayed from a browser carrying no session.
    let mut b = h.browser();
    let redirect = start_line(&mut b).await;
    let state = Browser::redirect_state(&redirect);
    h.line_will_return(L1, "Fang");
    let ok = b
        .get(&format!(
            "/console/auth/line/callback?code=c0de&state={state}"
        ))
        .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER, "{}", ok.body);
    let mut replay = b.clone();
    replay.cookies.remove(security::SESSION_COOKIE);
    let resp = replay
        .get(&format!(
            "/console/auth/line/callback?code=c0de&state={state}"
        ))
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{}", resp.body);
    assert!(replay.session_cookie().is_none());

    // Another browser's state.
    let mut victim = h.browser();
    let redirect = start_line(&mut victim).await;
    let state = Browser::redirect_state(&redirect);
    let mut other = h.browser();
    other.get("/console/login").await;
    h.line_will_return(L2, "Ken");
    let resp = other
        .get(&format!(
            "/console/auth/line/callback?code=c0de&state={state}"
        ))
        .await;
    assert_rejected_restart(&resp);
    assert!(other.session_cookie().is_none());
    assert!(person(&h, IdentityKind::Line, L2).await.is_none());
}

// Scenario: ID token 的 nonce 不符
#[tokio::test]
async fn web_line_id_token_with_wrong_nonce_is_rejected() {
    let h = Harness::with_line_login(true).await;
    let mut b = h.browser();
    let redirect = start_line(&mut b).await;
    let state = Browser::redirect_state(&redirect);
    h.line_will_return(L1, "Fang");
    h.line_mock.as_ref().unwrap().0.lock().unwrap().nonce =
        Some("not-the-nonce-of-this-sign-in".into());
    let resp = b
        .get(&format!(
            "/console/auth/line/callback?code=c0de&state={state}"
        ))
        .await;
    assert_ne!(resp.status, StatusCode::SEE_OTHER, "{}", resp.location());
    assert!(!resp.status.is_success(), "{:?}", resp.status);
    assert!(b.session_cookie().is_none());
    assert!(person(&h, IdentityKind::Line, L1).await.is_none());
    assert!(
        b.get("/console")
            .await
            .location()
            .starts_with("/console/login")
    );
}

// ===== web-console: 首頁說明登入方式 ==========================================

fn assert_discord_only_notes(body: &str, lang: Lang) {
    let notes = hero_notes(body);
    assert!(
        notes.len() >= 2,
        "{lang:?}: hero and final notes: {notes:?}"
    );
    let expected = esc(&Tr::new(lang).t("landing-signin-note"));
    for n in &notes {
        assert_eq!(n.trim(), expected, "{lang:?}");
        assert!(n.contains("Discord"), "{lang:?}: {n}");
        assert!(!n.contains("LINE"), "{lang:?}: {n}");
    }
}

// Scenario: 登入說明
#[tokio::test]
async fn landing_signin_note_without_line_login() {
    let h = Harness::with_platform(false, false, false, false).await;
    for lang in Lang::ALL {
        assert_discord_only_notes(&landing(&h, lang).await, lang);
    }
}

// Scenario: 啟用 LINE 時登入說明不變
#[tokio::test]
async fn landing_signin_note_with_line_but_no_line_login() {
    let h = Harness::with_platform(false, false, false, true).await;
    for lang in Lang::ALL {
        assert_discord_only_notes(&landing(&h, lang).await, lang);
    }
    // LINE Login configured but the shared OA off: still Discord only.
    let h = Harness::with_line_login(false).await;
    for lang in Lang::ALL {
        assert_discord_only_notes(&landing(&h, lang).await, lang);
    }
}

// Scenario: 設定 LINE Login 時的登入說明
#[tokio::test]
async fn landing_signin_note_with_line_login() {
    let h = Harness::with_line_login(true).await;
    for lang in Lang::ALL {
        let body = landing(&h, lang).await;
        let notes = hero_notes(&body);
        assert!(notes.len() >= 2, "{lang:?}: {notes:?}");
        let invite_only = Tr::new(lang).t("landing-signin-note");
        for n in &notes {
            assert!(n.contains("LINE"), "{lang:?}: {n}");
            assert!(n.contains("Discord"), "{lang:?}: {n}");
            assert_ne!(n.trim(), esc(&invite_only), "{lang:?}");
        }
        // Still invite-only (same opening sentence as the Discord-only note).
        let first = invite_only.split(['.', '。']).next().unwrap().to_owned();
        for n in &notes {
            assert!(n.contains(&esc(&first)), "{lang:?}: {n} / {first}");
        }
    }
}

// ===== user-accounts: 帳號與身分 =============================================

// Scenario: 同一人兩種身分
#[tokio::test]
async fn accounts_same_person_with_two_identities() {
    let h = Harness::with_line_login(true).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut d = h.signed_in(OWNER, "Mei").await;
    let resp = d.bind(&h, "line", L1, "Mei LINE").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);

    let mut l = line_signed_in(&h, L1, "Mei LINE").await;
    assert_eq!(
        person(&h, IdentityKind::Line, L1).await,
        person(&h, IdentityKind::Discord, OWNER).await
    );
    for b in [&mut d, &mut l] {
        assert_eq!(
            b.get("/console").await.location(),
            format!("/console/w/{ws}")
        );
        let members = b.get(&format!("/console/w/{ws}/members")).await;
        assert_eq!(members.status, StatusCode::OK);
        // Owner permissions on both.
        assert!(has(&members.body, &en().t("members-add-title")));
        let workspaces = b.get("/console/workspaces").await;
        assert!(workspaces.body.contains("Acme"));
    }
}

// Scenario: 身分不能屬於兩個帳號
#[tokio::test]
async fn accounts_identity_cannot_belong_to_two_accounts() {
    let h = Harness::with_line_login(true).await;
    let _p_browser = line_signed_in(&h, L1, "Fang").await;
    let p = person(&h, IdentityKind::Line, L1).await.unwrap();

    let mut q = h.signed_in(OWNER, "Mei").await;
    let resp = q.bind(&h, "line", L1, "Fang").await;
    let page = landed(&mut q, resp).await;
    assert!(
        has(&page.body, &en().t("account-error-owned-line")),
        "{}",
        page.body
    );
    assert_eq!(person(&h, IdentityKind::Line, L1).await, Some(p));
    let account = q.get("/console/account").await;
    assert!(!account.body.contains("data-identity=\"line\""));
}

// ===== user-accounts: 以身分登入時找到或建立帳號 ================================

// Scenario: 只用 LINE 的人第一次登入
#[tokio::test]
async fn accounts_line_only_first_sign_in_creates_line_only_account() {
    let h = Harness::with_line_login(true).await;
    let mut b = line_signed_in(&h, L1, "Fang").await;
    let p = person(&h, IdentityKind::Line, L1)
        .await
        .expect("account created");
    assert_eq!(
        b.get("/console").await.location(),
        "/console/workspaces/new"
    );
    let account = b.get("/console/account").await;
    assert_eq!(account.status, StatusCode::OK);
    assert!(account.body.contains("data-identity=\"line\""));
    assert!(!account.body.contains("data-identity=\"discord\""));
    // No memberships.
    assert!(
        h.store
            .operator()
            .dm_workspace(p.as_str())
            .await
            .unwrap()
            .is_none()
    );
}

// Scenario: 同一人先後用兩種方式登入
#[tokio::test]
async fn accounts_line_then_new_discord_are_separate_accounts() {
    let h = Harness::with_line_login(true).await;
    let mut lb = line_signed_in(&h, L1, "Fang").await;
    let p = person(&h, IdentityKind::Line, L1).await.unwrap();
    let ws = h.workspace("Fang Shop", p.as_str()).await;
    assert_eq!(
        lb.get("/console").await.location(),
        format!("/console/w/{ws}")
    );

    // Same display name on Discord: never merged automatically.
    let mut db = h.signed_in(NEWBIE, "Fang").await;
    let q = person(&h, IdentityKind::Discord, NEWBIE).await.unwrap();
    assert_ne!(p, q);
    assert_eq!(
        db.get("/console").await.location(),
        "/console/workspaces/new"
    );
    let resp = db.get(&format!("/console/w/{ws}")).await;
    assert_ne!(resp.status, StatusCode::OK);
    assert!(
        !db.get("/console/workspaces")
            .await
            .body
            .contains("Fang Shop")
    );
    // P is unchanged: still LINE only, still in its workspace.
    let account = lb.get("/console/account").await;
    assert!(!account.body.contains("data-identity=\"discord\""));
    assert_eq!(
        lb.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );
}

// ===== user-accounts: 在帳號頁綁定另一種身分 ====================================

// Scenario: 綁定 LINE
#[tokio::test]
async fn accounts_bind_line_shows_name_and_date() {
    let h = Harness::with_line_login(true).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let before = b.get("/console/account").await;
    assert!(before.body.contains("data-bind=\"line\""));
    assert!(
        !before.body.contains("data-bind=\"discord\""),
        "already has Discord"
    );

    let resp = b.bind(&h, "line", L1, "Mei on LINE").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(
        person(&h, IdentityKind::Line, L1).await,
        person(&h, IdentityKind::Discord, OWNER).await
    );
    let page = b.get("/console/account").await;
    let item = identity_item(&page.body, "line").expect("LINE identity listed");
    assert!(item.contains("Mei on LINE"), "{item}");
    let bound_prefix = en().t1("account-bound-at", "date", "§");
    let bound_prefix = esc(bound_prefix.split('§').next().unwrap());
    assert!(item.contains(&bound_prefix), "{item}");
    assert!(item.contains("2026"), "binding date: {item}");
    // Nothing more to bind.
    assert!(!page.body.contains("data-bind="));
}

// Requirement detail: no LINE binding without LINE Login; no second
// identity of a kind already bound.
#[tokio::test]
async fn accounts_bind_offers_only_missing_configured_kinds() {
    let h = Harness::new().await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let page = b.get("/console/account").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("data-bind=\"line\""));
    let resp = b
        .post("/console/account/bind/line", &page.csrf(), &[])
        .await;
    assert!(!resp.location().contains("line.me"), "{}", resp.location());

    let h = Harness::with_line_login(true).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    // Forcing the flow anyway: refused before any provider redirect, and a
    // second Discord identity is never bound.
    let page = b.get("/console/account").await;
    let resp = b
        .post("/console/account/bind/discord", &page.csrf(), &[])
        .await;
    assert_eq!(resp.location(), "/console/account", "no provider redirect");
    let page = landed(&mut b, resp).await;
    assert!(
        has(&page.body, &en().t("account-error-kind-taken")),
        "{}",
        page.body
    );
    assert!(person(&h, IdentityKind::Discord, NEWBIE).await.is_none());
    assert_eq!(
        person(&h, IdentityKind::Discord, OWNER).await,
        Some(PersonId::from_stored(OWNER))
    );
}

// Scenario: 身分已屬於另一個帳號
#[tokio::test]
async fn accounts_bind_identity_owned_by_another_account_is_refused() {
    let h = Harness::with_line_login(true).await;
    let q_ws = h.workspace("Q Co", OTHER).await;
    let _q = h.signed_in(OTHER, "Quinn").await;
    let q = person(&h, IdentityKind::Discord, OTHER).await.unwrap();

    let mut p_browser = line_signed_in(&h, L1, "Pat").await;
    let p = person(&h, IdentityKind::Line, L1).await.unwrap();
    let resp = p_browser.bind(&h, "discord", OTHER, "Quinn").await;
    let page = landed(&mut p_browser, resp).await;
    assert!(
        has(&page.body, &en().t("account-error-owned-discord")),
        "{}",
        page.body
    );
    // Neither account changed.
    assert_eq!(
        person(&h, IdentityKind::Discord, OTHER).await,
        Some(q.clone())
    );
    assert_eq!(person(&h, IdentityKind::Line, L1).await, Some(p.clone()));
    assert_ne!(p, q);
    let account = p_browser.get("/console/account").await;
    assert!(!account.body.contains("data-identity=\"discord\""));
    assert_ne!(
        p_browser.get(&format!("/console/w/{q_ws}")).await.status,
        StatusCode::OK
    );
    let mut q_again = h.signed_in(OTHER, "Quinn").await;
    assert_eq!(
        q_again.get("/console").await.location(),
        format!("/console/w/{q_ws}")
    );
}

// Scenario: 偽造的綁定回呼
#[tokio::test]
async fn accounts_forged_bind_callback_is_refused() {
    let h = Harness::with_line_login(true).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    // Unknown state.
    let page = b.get("/console/account").await;
    let resp = b
        .post("/console/account/bind/line", &page.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    h.line_will_return(L1, "Mei");
    let resp = b
        .get("/console/auth/line/callback?code=c0de&state=forgedforgedforgedforgedforgedforgedforgedf")
        .await;
    assert_ne!(
        resp.location(),
        "/console/account",
        "not a success redirect"
    );
    assert!(person(&h, IdentityKind::Line, L1).await.is_none());

    // State of another session.
    let mut other = h.signed_in(ADMIN, "Ken").await;
    let page = other.get("/console/account").await;
    let resp = other
        .post("/console/account/bind/line", &page.csrf(), &[])
        .await;
    let state = Browser::redirect_state(&resp);
    h.line_will_return(L1, "Mei");
    let _ = b
        .get(&format!(
            "/console/auth/line/callback?code=c0de&state={state}"
        ))
        .await;
    assert!(person(&h, IdentityKind::Line, L1).await.is_none());

    // Used state: a successful binding, then the same callback again.
    let page = b.get("/console/account").await;
    let resp = b
        .post("/console/account/bind/line", &page.csrf(), &[])
        .await;
    let state = Browser::redirect_state(&resp);
    h.line_will_return(L1, "Mei");
    let ok = b
        .get(&format!(
            "/console/auth/line/callback?code=c0de&state={state}"
        ))
        .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    let owner = person(&h, IdentityKind::Discord, OWNER).await;
    assert_eq!(person(&h, IdentityKind::Line, L1).await, owner);
    h.line_will_return(L2, "Ken");
    let _ = other
        .get(&format!(
            "/console/auth/line/callback?code=c0de&state={state}"
        ))
        .await;
    assert!(person(&h, IdentityKind::Line, L2).await.is_none());
    assert!(
        !other
            .get("/console/account")
            .await
            .body
            .contains("data-identity=\"line\"")
    );
}

// ===== user-accounts: 解除綁定身分 ==============================================

// Scenario: 解除 LINE 身分 (console side: the LINE user is no longer
// bound to any account; the session stays valid)
#[tokio::test]
async fn accounts_unbind_line() {
    let h = Harness::with_line_login(true).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    b.bind(&h, "line", L1, "Mei LINE").await;
    assert!(person(&h, IdentityKind::Line, L1).await.is_some());

    let page = b.get("/console/account").await;
    let resp = b
        .post("/console/account/unbind", &page.csrf(), &[("kind", "line")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert!(person(&h, IdentityKind::Line, L1).await.is_none());
    let page = b.get("/console/account").await;
    assert_eq!(page.status, StatusCode::OK, "session still valid");
    assert!(!page.body.contains("data-identity=\"line\""));
    assert!(has(&page.body, &en().t("account-flash-unbound-line")));
    assert_eq!(
        b.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );

    // Signing in with that LINE user now creates a separate new account.
    let mut l = line_signed_in(&h, L1, "Mei LINE").await;
    assert_ne!(
        person(&h, IdentityKind::Line, L1).await,
        person(&h, IdentityKind::Discord, OWNER).await
    );
    assert_eq!(
        l.get("/console").await.location(),
        "/console/workspaces/new"
    );
}

// Scenario: 不能解除最後一個身分
#[tokio::test]
async fn accounts_cannot_unbind_last_identity() {
    let h = Harness::with_line_login(true).await;
    let mut b = line_signed_in(&h, L1, "Fang").await;
    let page = b.get("/console/account").await;
    assert!(has(&page.body, &en().t("account-unbind-last-note")));
    assert!(!page.body.contains("action=\"/console/account/unbind\""));
    let resp = b
        .post("/console/account/unbind", &page.csrf(), &[("kind", "line")])
        .await;
    let page = landed(&mut b, resp).await;
    assert!(
        has(&page.body, &en().t("account-error-last")),
        "{}",
        page.body
    );
    assert!(person(&h, IdentityKind::Line, L1).await.is_some());
    let page = b.get("/console/account").await;
    assert!(page.body.contains("data-identity=\"line\""));
}

// ===== user-accounts: 帳號層級的私訊工作區 ======================================

// Scenario: 在 console 選一次，兩邊都生效 (console side: one setting per
// account, the same whichever identity signed in)
#[tokio::test]
async fn accounts_dm_workspace_is_one_setting_for_both_identities() {
    let h = Harness::with_line_login(true).await;
    h.set_shared_bot(Some(BotConnectionState::Connected), 0, 90);
    let _a = h.workspace("Alpha", OWNER).await;
    let bws = h.workspace("Beta", OWNER).await;
    let mut d = h.signed_in(OWNER, "Mei").await;
    d.bind(&h, "line", L1, "Mei LINE").await;
    let p = person(&h, IdentityKind::Discord, OWNER).await.unwrap();

    let mut l = line_signed_in(&h, L1, "Mei LINE").await;
    let page = l.get("/console/workspaces").await;
    assert!(
        page.body.contains(&format!("<option value=\"{bws}\"")),
        "{}",
        page.body
    );
    let b_str = bws.to_string();
    let resp = l
        .post(
            "/console/workspaces/dm",
            &page.csrf(),
            &[("workspace", &b_str)],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.store.operator().dm_workspace(p.as_str()).await.unwrap(),
        Some(bws)
    );
    for b in [&mut d, &mut l] {
        let account = b.get("/console/account").await;
        assert!(
            has(
                &account.body,
                &en().t1("account-dm-current", "name", "Beta")
            ),
            "{}",
            account.body
        );
        let page = b.get("/console/workspaces").await;
        assert!(
            page.body
                .contains(&format!("<option value=\"{bws}\" selected"))
        );
    }
}

// ===== tenant-management: 租戶成員與角色 =======================================

// Scenario: 新增 admin
#[tokio::test]
async fn members_owner_adds_admin_by_discord_id() {
    let h = Harness::with_line_login(true).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let path = format!("/console/w/{ws}/members");
    let csrf = owner.get(&path).await.csrf();
    let resp = owner.post(&path, &csrf, &[("user_id", ADMIN)]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);

    let mut admin = h.signed_in(ADMIN, "Ken").await;
    assert_eq!(
        admin.get("/console").await.location(),
        format!("/console/w/{ws}")
    );
    assert_eq!(
        admin.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );
    let page = admin.get(&path).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(&page.body, &en().t("members-admin-readonly")));
}

// Scenario: 只用 LINE 的 owner 新增 admin
#[tokio::test]
async fn members_line_only_owner_adds_never_seen_discord_user() {
    let h = Harness::with_line_login(true).await;
    let mut owner = line_signed_in(&h, L1, "Fang").await;
    let p = person(&h, IdentityKind::Line, L1).await.unwrap();
    let ws = h.workspace("Fang Shop", p.as_str()).await;
    let path = format!("/console/w/{ws}/members");
    let csrf = owner.get(&path).await.csrf();
    assert!(person(&h, IdentityKind::Discord, NEWBIE).await.is_none());
    let resp = owner.post(&path, &csrf, &[("user_id", NEWBIE)]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);

    let q = person(&h, IdentityKind::Discord, NEWBIE)
        .await
        .expect("an account bound to that Discord id");
    assert_ne!(q, p);
    let m = h
        .store
        .tenant(ws)
        .member(q.as_str())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m.role, TenantRole::Admin);

    // The member list shows each member's identity kinds.
    let page = owner.get(&path).await;
    assert!(page.body.contains("data-member-line"), "LINE owner marked");
    assert!(page.body.contains(NEWBIE), "Discord id of the new admin");
    assert!(page.body.contains("Fang"));

    // First Discord sign-in enters that account and sees the workspace.
    let mut admin = h.signed_in(NEWBIE, "Newbie").await;
    assert_eq!(person(&h, IdentityKind::Discord, NEWBIE).await, Some(q));
    assert_eq!(
        admin.get("/console").await.location(),
        format!("/console/w/{ws}")
    );
    assert_eq!(
        admin.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );
}

// Scenario: 移除最後一個 owner
#[tokio::test]
async fn members_last_owner_cannot_leave_or_step_down() {
    let h = Harness::with_line_login(true).await;
    let mut owner = line_signed_in(&h, L1, "Fang").await;
    let p = person(&h, IdentityKind::Line, L1).await.unwrap();
    let ws = h.workspace("Fang Shop", p.as_str()).await;
    let path = format!("/console/w/{ws}/members");
    let csrf = owner.get(&path).await.csrf();
    let msg = en().t("members-error-last-owner");
    let me = p.as_str();
    let resp = owner
        .post(&format!("{path}/{me}/role"), &csrf, &[("role", "admin")])
        .await;
    assert_eq!(
        resp.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        resp.body
    );
    assert!(has(&resp.body, &msg));
    let resp = owner.post(&format!("{path}/{me}/remove"), &csrf, &[]).await;
    assert_eq!(
        resp.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        resp.body
    );
    assert!(has(&resp.body, &msg));
    let m = h.store.tenant(ws).member(me).await.unwrap().unwrap();
    assert_eq!(m.role, TenantRole::Owner);
}

// Scenario: admin 管理成員
#[tokio::test]
async fn members_admin_cannot_manage_members() {
    let h = Harness::with_line_login(true).await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let mut admin = h.signed_in(ADMIN, "Ken").await;
    admin.bind(&h, "line", L1, "Ken LINE").await;
    // Also through the admin's LINE sign-in.
    let mut admin_line = line_signed_in(&h, L1, "Ken LINE").await;
    let path = format!("/console/w/{ws}/members");
    for b in [&mut admin, &mut admin_line] {
        let csrf = b.get(&path).await.csrf();
        for (p, fields) in [
            (path.clone(), vec![("user_id", OTHER)]),
            (format!("{path}/{OWNER}/remove"), vec![]),
            (format!("{path}/{OWNER}/role"), vec![("role", "admin")]),
        ] {
            let resp = b.post(&p, &csrf, &fields).await;
            assert_eq!(resp.status, StatusCode::FORBIDDEN, "{p}");
        }
    }
    let members = h.store.tenant(ws).members().await.unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(
        h.store
            .tenant(ws)
            .member(OWNER)
            .await
            .unwrap()
            .unwrap()
            .role,
        TenantRole::Owner
    );
}

// ===== security-audit-log =====================================================

// Scenario: 登入失敗
#[tokio::test]
async fn audit_login_failure_records_ip_kind_and_reason() {
    let h = Harness::with_line_login(true).await;
    let mut b = browser_from(&h);
    b.start_login().await;
    let resp = b
        .get("/console/auth/callback?code=x&state=forgedforgedforgedforgedforgedforgedforgedf")
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    let events = wait_kind(&h, SecurityEventKind::LoginFailed).await;
    assert_eq!(events.len(), 1, "{events:#?}");
    let e = &events[0];
    assert_eq!(e.client_ip, Some(ip()));
    assert_eq!(e.detail.identity_kind, Some(IdentityKind::Discord));
    assert!(e.detail.login_failure.is_some(), "{e:#?}");

    let mut b = browser_from(&h);
    start_line(&mut b).await;
    let resp = b
        .get("/console/auth/line/callback?code=c0de&state=forgedforgedforgedforgedforgedforgedforgedf")
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    let mut events = vec![];
    for _ in 0..100 {
        events = wait_kind(&h, SecurityEventKind::LoginFailed).await;
        if events.len() >= 2 {
            break;
        }
    }
    let line: Vec<_> = events
        .iter()
        .filter(|e| e.detail.identity_kind == Some(IdentityKind::Line))
        .collect();
    assert_eq!(line.len(), 1, "{events:#?}");
    assert_eq!(line[0].client_ip, Some(ip()));
    assert!(line[0].detail.login_failure.is_some());
}

// Scenario: 以 LINE 登入
#[tokio::test]
async fn audit_line_sign_in_records_account_kind_and_ip() {
    let h = Harness::with_line_login(true).await;
    let mut b = browser_from(&h);
    let resp = b.login_line(&h, L1, "Fang").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let p = person(&h, IdentityKind::Line, L1).await.unwrap();
    let events = wait_kind(&h, SecurityEventKind::LoginSucceeded).await;
    assert_eq!(events.len(), 1, "{events:#?}");
    let e = &events[0];
    assert_eq!(e.actor_user_id.as_deref(), Some(p.as_str()));
    assert_eq!(e.detail.identity_kind, Some(IdentityKind::Line));
    assert_eq!(e.client_ip, Some(ip()));
}

// Scenario: 綁定被拒絕
#[tokio::test]
async fn audit_bind_refused_records_p_kind_ip_without_q() {
    let h = Harness::with_line_login(true).await;
    // Q: a LINE-first account that later bound Discord id OTHER.
    let mut qb = line_signed_in(&h, L2, "Quinn").await;
    let resp = qb.bind(&h, "discord", OTHER, "Quinn").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let q = person(&h, IdentityKind::Discord, OTHER).await.unwrap();
    assert_eq!(person(&h, IdentityKind::Line, L2).await, Some(q.clone()));

    // P: LINE only, tries to bind Q's Discord.
    let mut pb = browser_from(&h);
    let resp = pb.login_line(&h, L1, "Pat").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let p = person(&h, IdentityKind::Line, L1).await.unwrap();
    pb.bind(&h, "discord", OTHER, "Quinn").await;
    assert_eq!(
        person(&h, IdentityKind::Discord, OTHER).await,
        Some(q.clone())
    );

    let events = wait_kind(&h, SecurityEventKind::IdentityBindRefused).await;
    assert_eq!(events.len(), 1, "{events:#?}");
    let e = &events[0];
    assert_eq!(e.actor_user_id.as_deref(), Some(p.as_str()));
    assert_eq!(e.detail.identity_kind, Some(IdentityKind::Discord));
    assert_eq!(e.client_ip, Some(ip()));
    let cols = columns(e);
    assert!(!cols.contains(q.as_str()), "no Q account id: {cols}");
    assert!(!cols.contains(L2), "no Q LINE id: {cols}");
    assert!(!cols.contains("Quinn"), "no Q name: {cols}");
}
