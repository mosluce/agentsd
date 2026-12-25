//! Acceptance (console-totp-2fa): the scenarios of
//! `openspec/changes/console-totp-2fa/specs/` — console-two-factor,
//! web-console ("已啟用 2FA 的帳號") and security-audit-log — through the
//! console's HTTP interface with a mock Discord / LINE and a manual clock.

#[allow(unused_imports)]
use super::*;

use std::time::Duration as StdDuration;

use agents_store::mfa::totp;
use agents_store::{PersonId, SecurityEvent, SecurityEventFilter, SecurityEventKind};

const L1: &str = "U11111111111111111111111111111111";

/// A harness that records security events.
async fn harness() -> Harness {
    Harness::build_with(
        None,
        false,
        false,
        agents_core::config::RateLimitsConfig::default(),
        true,
    )
    .await
}

/// Waits for background security-event writes, then returns them all.
async fn events(h: &Harness) -> Vec<SecurityEvent> {
    tokio::time::sleep(StdDuration::from_millis(150)).await;
    h.store
        .security_events()
        .query(&SecurityEventFilter {
            limit: Some(10_000),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap()
}

async fn count(h: &Harness, kind: SecurityEventKind) -> usize {
    events(h).await.iter().filter(|e| e.kind == kind).count()
}

fn mfa_cookie(b: &Browser) -> Option<String> {
    b.cookies.get(security::MFA_COOKIE).cloned()
}

/// The text between `marker` and the next `<`.
fn text_after<'a>(body: &'a str, marker: &str) -> Option<&'a str> {
    let start = body.find(marker)? + marker.len();
    let rest = &body[start..];
    Some(&rest[..rest.find('<').unwrap_or(rest.len())])
}

fn recovery_codes(body: &str) -> Vec<String> {
    body.split("data-recovery-code>")
        .skip(1)
        .map(|s| s[..s.find('<').unwrap()].to_owned())
        .collect()
}

/// The TOTP code of `secret` at the harness clock.
fn code_now(h: &Harness, secret: &SecretString) -> String {
    totp::code_at(secret, totp::step_of(h.clock.now())).unwrap()
}

/// Moves the clock to the next 30-second step (a fresh TOTP code).
fn next_step(h: &Harness) {
    h.clock.advance(Duration::seconds(30));
}

/// Turns 2FA on through the account page of signed-in `b`; returns the
/// secret shown during setup and the recovery codes.
async fn enable(h: &Harness, b: &mut Browser) -> (SecretString, Vec<String>) {
    let page = b.get("/console/account").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("data-mfa-state=\"off\""));
    let resp = b
        .post("/console/account/2fa/setup", &page.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), "/console/account#mfa");
    let page = b.get("/console/account").await;
    assert!(page.body.contains("data-mfa-state=\"pending\""));
    let qr = &page.body[page.body.find("data-mfa-qr").expect("QR code shown")..];
    assert!(
        qr[..qr.find("</div>").unwrap()].contains("<svg"),
        "QR code shown"
    );
    let secret = text_after(&page.body, "data-mfa-secret>")
        .unwrap()
        .replace(' ', "");
    let secret = SecretString::new(secret);
    let resp = b
        .post(
            "/console/account/2fa/enable",
            &page.csrf(),
            &[("code", &code_now(h, &secret))],
        )
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let codes = recovery_codes(&resp.body);
    assert_eq!(codes.len(), 10, "{}", resp.body);
    (secret, codes)
}

/// A fresh browser that passed Discord OAuth as `user`; must land on the
/// second step.
async fn pending(h: &Harness, user: &str) -> Browser {
    let mut b = h.browser();
    let resp = b.login(h, user, "Mei").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), "/console/2fa");
    assert!(b.session_cookie().is_none(), "no session before the code");
    assert!(mfa_cookie(&b).is_some());
    b
}

/// Submits `code` at the second step.
async fn second_step(b: &mut Browser, code: &str) -> Resp {
    let page = b.get("/console/2fa").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    b.post("/console/2fa", &page.csrf(), &[("code", code)])
        .await
}

// ----- console-two-factor: 帳號自選啟用兩步驟驗證 ------------------------------

/// 完成啟用 / 復原碼無法再查看 / 啟用後無法再查看 secret / 啟用後舊 session 失效.
#[tokio::test]
async fn enabling_shows_codes_once_and_signs_out_other_sessions() {
    let h = harness().await;
    let mut a = h.signed_in(OWNER, "Mei").await;
    let mut other = h.signed_in(OWNER, "Mei").await;
    let before = a.session_cookie().unwrap();
    let page = a.get("/console/account").await;
    let resp = a
        .post("/console/account/2fa/setup", &page.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let page = a.get("/console/account").await;
    let secret = SecretString::new(
        text_after(&page.body, "data-mfa-secret>")
            .unwrap()
            .replace(' ', ""),
    );
    // The setup page is never cached.
    assert_eq!(page.headers[header::CACHE_CONTROL], "no-store");
    let resp = a
        .post(
            "/console/account/2fa/enable",
            &page.csrf(),
            &[("code", &code_now(&h, &secret))],
        )
        .await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(recovery_codes(&resp.body).len(), 10);
    // This browser got a new session id and stays signed in.
    let after = a.session_cookie().unwrap();
    assert_ne!(before, after);
    let page = a.get("/console/account").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("data-mfa-state=\"on\""));
    assert!(page.body.contains("data-codes-left=\"10\""));
    assert!(!page.body.contains("data-recovery-code"));
    assert!(!page.body.contains("data-mfa-secret"));
    assert!(!page.body.contains("data-mfa-qr"));
    assert!(!page.body.contains(secret.expose()));
    // The other browser is signed out.
    let resp = other.get("/console/account").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(resp.location().starts_with("/console/login"));
    assert_eq!(count(&h, SecurityEventKind::MfaEnabled).await, 1);
}

/// 確認碼錯誤.
#[tokio::test]
async fn a_wrong_confirmation_code_keeps_the_setup() {
    let h = harness().await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let page = b.get("/console/account").await;
    b.post("/console/account/2fa/setup", &page.csrf(), &[])
        .await;
    let page = b.get("/console/account").await;
    let secret = text_after(&page.body, "data-mfa-secret>")
        .unwrap()
        .to_owned();
    let resp = b
        .post(
            "/console/account/2fa/enable",
            &page.csrf(),
            &[("code", "000000")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let page = b.get("/console/account").await;
    assert!(has(&page.body, &Tr::new(Lang::En).t("mfa-error-wrong")));
    assert!(page.body.contains("data-mfa-state=\"pending\""));
    assert_eq!(
        text_after(&page.body, "data-mfa-secret>").unwrap(),
        secret,
        "the same secret, to retry"
    );
}

/// 放棄啟用 / 未啟用的帳號.
#[tokio::test]
async fn an_abandoned_setup_or_no_2fa_signs_in_without_a_second_step() {
    let h = harness().await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let page = b.get("/console/account").await;
    b.post("/console/account/2fa/setup", &page.csrf(), &[])
        .await;

    let mut fresh = h.browser();
    let resp = fresh.login(&h, OWNER, "Mei").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), "/console");
    assert!(fresh.session_cookie().is_some());
    assert!(mfa_cookie(&fresh).is_none());

    h.clock.advance(Duration::minutes(15));
    let page = fresh.get("/console/account").await;
    assert!(page.body.contains("data-mfa-state=\"off\""), "setup lapsed");
}

// ----- console-two-factor: 登入時的第二步 + web-console -------------------------

/// 以 LINE 登入並通過第二步 / web-console「已啟用 2FA 的帳號」.
#[tokio::test]
async fn line_sign_in_with_2fa_needs_the_code_and_reaches_the_same_workspaces() {
    let h = Harness::with_line_login(false).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let resp = b.bind(&h, "line", L1, "Mei LINE").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let ws = h.workspace("Acme", OWNER).await;
    let (secret, _) = enable(&h, &mut b).await;
    next_step(&h);

    let mut line = h.browser();
    let resp = line.login_line(&h, L1, "Mei LINE").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), "/console/2fa");
    assert!(line.session_cookie().is_none());
    let page = line.get("/console/2fa").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("data-mfa-challenge"));
    let resp = line
        .post(
            "/console/2fa",
            &page.csrf(),
            &[("code", &code_now(&h, &secret))],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), "/console");
    assert!(line.session_cookie().is_some());
    assert!(mfa_cookie(&line).is_none(), "challenge cookie cleared");
    let page = line.get(&format!("/console/w/{ws}/")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(has(&page.body, "Acme"));

    let all = events(&h).await;
    let issued: Vec<_> = all
        .iter()
        .filter(|e| e.kind == SecurityEventKind::MfaChallengeIssued)
        .collect();
    assert_eq!(issued.len(), 1);
    assert_eq!(issued[0].actor_user_id.as_deref(), Some(OWNER));
    assert_eq!(
        issued[0].detail.identity_kind,
        Some(agents_store::IdentityKind::Line)
    );
    // Two sign-ins succeeded: the Discord one before 2FA and this one.
    assert_eq!(
        all.iter()
            .filter(|e| e.kind == SecurityEventKind::LoginSucceeded)
            .count(),
        2
    );
}

/// 只通過 OAuth: nothing but the second step is reachable.
#[tokio::test]
async fn oauth_alone_reaches_nothing() {
    let h = harness().await;
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let ws = h.workspace("Secret Workspace", OWNER).await;
    enable(&h, &mut owner).await;

    let mut thief = pending(&h, OWNER).await;
    for path in [
        format!("/console/w/{ws}/"),
        format!("/console/w/{ws}/members"),
        "/console".to_owned(),
        "/console/account".to_owned(),
        "/console/workspaces".to_owned(),
    ] {
        let resp = thief.get(&path).await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(resp.location(), "/console/2fa", "{path}");
        assert!(!has(&resp.body, "Secret Workspace"), "{path}");
    }
    // A state change with the challenge's CSRF token is refused too.
    let page = thief.get("/console/2fa").await;
    let resp = thief
        .post(
            "/console/workspaces",
            &page.csrf(),
            &[("code", "x"), ("name", "Hijack")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), "/console/2fa");
    let resp = thief
        .post(
            "/console/account/2fa/disable",
            &page.csrf(),
            &[("code", "x")],
        )
        .await;
    assert_eq!(resp.location(), "/console/2fa");
    assert!(
        h.store
            .mfa()
            .is_enabled(&PersonId::from_stored(OWNER))
            .await
            .unwrap()
    );
    // The second step page itself shows no account data.
    assert!(!has(&page.body, "Secret Workspace"));
    assert!(!page.body.contains("/console/account"));
}

/// 待驗證狀態過期.
#[tokio::test]
async fn the_second_step_expires_after_five_minutes() {
    let h = harness().await;
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let (secret, _) = enable(&h, &mut owner).await;
    next_step(&h);
    let mut b = pending(&h, OWNER).await;
    let page = b.get("/console/2fa").await;
    h.clock.advance(Duration::minutes(5));
    let resp = b
        .post(
            "/console/2fa",
            &page.csrf(),
            &[("code", &code_now(&h, &secret))],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(
        resp.location().starts_with("/console/login"),
        "{}",
        resp.location()
    );
    assert!(b.session_cookie().is_none());
    assert!(mfa_cookie(&b).is_none(), "expired challenge cookie cleared");
    let resp = b.get("/console/2fa").await;
    assert!(resp.location().starts_with("/console/login"));
}

/// 同一個 code 使用兩次.
#[tokio::test]
async fn a_code_is_accepted_only_once() {
    let h = harness().await;
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let (secret, _) = enable(&h, &mut owner).await;
    next_step(&h);
    let code = code_now(&h, &secret);
    let mut first = pending(&h, OWNER).await;
    let resp = second_step(&mut first, &code).await;
    assert_eq!(resp.location(), "/console");
    h.clock.advance(Duration::seconds(10));
    let mut second = pending(&h, OWNER).await;
    let resp = second_step(&mut second, &code).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &Tr::new(Lang::En).t("mfa-error-wrong")));
    assert!(second.session_cookie().is_none());
}

/// 驗證失敗鎖定: 連續猜錯 / 重新登入不能繞過鎖定.
#[tokio::test]
async fn five_wrong_codes_lock_and_a_new_oauth_does_not_help() {
    let h = harness().await;
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let (secret, _) = enable(&h, &mut owner).await;
    next_step(&h);
    let mut b = pending(&h, OWNER).await;
    for i in 1..=5 {
        let resp = second_step(&mut b, "000000").await;
        assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY, "attempt {i}");
        if i == 5 {
            assert!(has(&resp.body, "15 minutes"), "{}", resp.body);
        }
    }
    let resp = second_step(&mut b, &code_now(&h, &secret)).await;
    assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(b.session_cookie().is_none());

    let mut again = pending(&h, OWNER).await;
    let resp = second_step(&mut again, &code_now(&h, &secret)).await;
    assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(has(&resp.body, "minutes"));
    assert!(again.session_cookie().is_none());

    let all = events(&h).await;
    assert_eq!(
        all.iter()
            .filter(|e| e.kind == SecurityEventKind::MfaFailed)
            .count(),
        5
    );
    let locked: Vec<_> = all
        .iter()
        .filter(|e| e.kind == SecurityEventKind::MfaLocked)
        .collect();
    assert_eq!(locked.len(), 1);
    assert_eq!(locked[0].actor_user_id.as_deref(), Some(OWNER));

    // After the lockout the right code works.
    h.clock.advance(Duration::minutes(15));
    let mut later = pending(&h, OWNER).await;
    let resp = second_step(&mut later, &code_now(&h, &secret)).await;
    assert_eq!(resp.location(), "/console");
}

// ----- console-two-factor: 復原碼 ----------------------------------------------

/// 以復原碼登入.
#[tokio::test]
async fn a_recovery_code_signs_in_once() {
    let h = harness().await;
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let (_, codes) = enable(&h, &mut owner).await;
    let mut b = pending(&h, OWNER).await;
    let typed = codes[0].to_uppercase();
    let resp = second_step(&mut b, &typed).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), "/console");
    let page = b.get("/console/account").await;
    assert!(has(&page.body, "Recovery codes left: 9"), "{}", page.body);
    assert!(page.body.contains("data-codes-left=\"9\""));
    assert_eq!(count(&h, SecurityEventKind::MfaRecoveryCodeUsed).await, 1);

    let mut again = pending(&h, OWNER).await;
    let resp = second_step(&mut again, &codes[0]).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// 重新產生.
#[tokio::test]
async fn regenerating_needs_a_totp_code_and_retires_the_old_codes() {
    let h = harness().await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let (secret, old) = enable(&h, &mut b).await;
    next_step(&h);
    let page = b.get("/console/account").await;
    // A recovery code is not accepted here.
    let resp = b
        .post(
            "/console/account/2fa/recovery-codes",
            &page.csrf(),
            &[("code", &old[1])],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let page = b.get("/console/account").await;
    assert!(has(&page.body, &Tr::new(Lang::En).t("mfa-error-wrong")));
    let resp = b
        .post(
            "/console/account/2fa/recovery-codes",
            &page.csrf(),
            &[("code", &code_now(&h, &secret))],
        )
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let new = recovery_codes(&resp.body);
    assert_eq!(new.len(), 10);
    assert!(new.iter().all(|c| !old.contains(c)));
    assert_eq!(
        count(&h, SecurityEventKind::MfaRecoveryCodesRegenerated).await,
        1
    );

    let mut p = pending(&h, OWNER).await;
    let resp = second_step(&mut p, &old[0]).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    let resp = second_step(&mut p, &new[0]).await;
    assert_eq!(resp.location(), "/console");
}

// ----- console-two-factor: 停用 ------------------------------------------------

/// 停用 / 沒有正確的 code / 2FA 變更時其他 session 失效.
#[tokio::test]
async fn disabling_needs_a_code_and_signs_out_other_sessions() {
    let h = harness().await;
    let mut a = h.signed_in(OWNER, "Mei").await;
    let (secret, _) = enable(&h, &mut a).await;
    next_step(&h);
    let mut other = pending(&h, OWNER).await;
    let resp = second_step(&mut other, &code_now(&h, &secret)).await;
    assert_eq!(resp.location(), "/console");
    next_step(&h);

    let page = a.get("/console/account").await;
    let resp = a
        .post(
            "/console/account/2fa/disable",
            &page.csrf(),
            &[("code", "000000")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let page = a.get("/console/account").await;
    assert!(page.body.contains("data-mfa-state=\"on\""));
    assert!(has(&page.body, &Tr::new(Lang::En).t("mfa-error-wrong")));
    assert_eq!(count(&h, SecurityEventKind::MfaFailed).await, 1);

    let before = a.session_cookie().unwrap();
    let resp = a
        .post(
            "/console/account/2fa/disable",
            &page.csrf(),
            &[("code", &code_now(&h, &secret))],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_ne!(a.session_cookie().unwrap(), before, "new session id");
    let page = a.get("/console/account").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("data-mfa-state=\"off\""));
    assert!(has(
        &page.body,
        &Tr::new(Lang::En).t("account-mfa-flash-disabled")
    ));
    let resp = other.get("/console/account").await;
    assert!(resp.location().starts_with("/console/login"));
    assert_eq!(count(&h, SecurityEventKind::MfaDisabled).await, 1);

    // OAuth alone signs in again.
    let mut fresh = h.browser();
    let resp = fresh.login(&h, OWNER, "Mei").await;
    assert_eq!(resp.location(), "/console");
}

// ----- the challenge's own routes ------------------------------------------------

#[tokio::test]
async fn leaving_the_second_step_signs_out_and_forms_need_csrf() {
    let h = harness().await;
    let mut owner = h.signed_in(OWNER, "Mei").await;
    enable(&h, &mut owner).await;
    let mut b = pending(&h, OWNER).await;
    // No CSRF token: refused without checking (or counting) the code.
    let resp = b
        .post("/console/2fa", "wrong-token", &[("code", "000000")])
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(count(&h, SecurityEventKind::MfaFailed).await, 0);

    let page = b.get("/console/2fa").await;
    assert!(page.body.contains("data-mfa-cancel"));
    let resp = b.post("/console/logout", &page.csrf(), &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), "/console/login?reason=signed-out");
    assert!(mfa_cookie(&b).is_none());
    let resp = b.get("/console/2fa").await;
    assert!(resp.location().starts_with("/console/login"));
    // A signed-in browser has nothing to do there.
    let resp = owner.get("/console/2fa").await;
    assert_eq!(resp.location(), "/console");
}

// ----- security-audit-log ---------------------------------------------------------

/// 紀錄不含祕密: no secret, code or recovery code in any event; 2FA events
/// have no tenant (owner's page never shows them).
#[tokio::test]
async fn security_events_hold_no_codes_or_secrets() {
    let h = harness().await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let ws = h.workspace("Acme", OWNER).await;
    let (secret, codes) = enable(&h, &mut b).await;
    next_step(&h);
    let wrong = code_now(&h, &secret).chars().rev().collect::<String>();
    let mut p = pending(&h, OWNER).await;
    second_step(&mut p, &wrong).await;
    second_step(&mut p, &codes[2]).await;

    let all = events(&h).await;
    let dump = format!("{all:?}");
    assert!(!dump.contains(secret.expose()));
    for c in &codes {
        assert!(!dump.contains(c.as_str()) && !dump.contains(&c.replace('-', "")));
    }
    for e in all.iter().filter(|e| e.kind.as_str().starts_with("mfa_")) {
        assert_eq!(e.tenant, None, "{e:?}");
        assert_eq!(e.subject, None, "{e:?}");
    }
    let failed = all
        .iter()
        .find(|e| e.kind == SecurityEventKind::MfaFailed)
        .unwrap();
    assert_eq!(
        failed.detail.identity_kind,
        Some(agents_store::IdentityKind::Discord)
    );
    let owner_view = h
        .store
        .security_events()
        .list_for_tenant(ws, 100)
        .await
        .unwrap();
    assert!(
        owner_view
            .iter()
            .all(|e| !e.kind.as_str().starts_with("mfa_"))
    );
}
