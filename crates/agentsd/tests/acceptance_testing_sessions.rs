//! staging-e2e-session 3.3 and 4.x: console sessions issued by `agentsd
//! testing session` against an assembled platform — what test accounts can
//! and cannot do in the console, and the `[testing] cli_sessions` switch.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod acc_mt5;

use acc_mt5::*;
use agents_store::PersonId;
use agents_web::console::security::{SESSION_COOKIE, sha256};
use axum::http::StatusCode;

async fn daemon(testing_sessions: bool) -> Daemon {
    let d = Daemon::start_with(Opts {
        chat: true,
        testing_sessions,
        ..Opts::default()
    })
    .await;
    // The CLI reads the configuration file: turn the switch on there (the
    // console's own switch is `testing_sessions` above).
    let mut text = std::fs::read_to_string(&d.config_path).unwrap();
    text.push_str("\n[testing]\ncli_sessions = true\n");
    std::fs::write(&d.config_path, text).unwrap();
    d
}

fn var(out: &str, key: &str) -> String {
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key} in {out}"))
        .to_owned()
}

/// A browser signed in as test account `who` with a CLI-issued session, and
/// the test workspace id.
fn test_browser(d: &Daemon, who: &str) -> (Browser, String) {
    let out = d.cli(&["testing", "setup"]);
    let ws = var(&out, "E2E_WORKSPACE");
    let out = d.cli(&["testing", "session", "--as", who]);
    let var_name = agentsd::testing_cli::cookie_var(who);
    let cookie = var(&out, &var_name);
    let mut b = d.browser();
    b.cookies.insert(SESSION_COOKIE.to_owned(), cookie);
    (b, ws)
}

#[tokio::test]
async fn cli_sessions_open_the_test_workspace() {
    let d = daemon(true).await;
    let (mut owner, ws) = test_browser(&d, "t_e2e_owner");
    for page in ["", "/chat", "/members", "/usage", "/agents"] {
        let r = owner.get(&format!("/console/w/{ws}{page}")).await;
        assert_eq!(r.status, StatusCode::OK, "{page}: {}", r.body);
    }
    // Test members show by name, as signed in.
    let members = owner.get(&format!("/console/w/{ws}/members")).await.body;
    assert!(members.contains("E2E Owner"), "{members}");
    // Other workspaces stay out of reach.
    let other = format!("/console/w/{}", d.a.id);
    assert_eq!(owner.get(&other).await.status, StatusCode::NOT_FOUND);
    // The admin sees the same workspace; the outsider does not.
    let (mut admin, _) = test_browser(&d, "t_e2e_admin");
    assert_eq!(
        admin.get(&format!("/console/w/{ws}/chat")).await.status,
        StatusCode::OK
    );
    let (mut outsider, _) = test_browser(&d, "t_e2e_outsider");
    assert_eq!(
        outsider.get(&format!("/console/w/{ws}/chat")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn disabled_switch_ignores_test_sessions() {
    let d = daemon(false).await;
    let (mut owner, ws) = test_browser(&d, "t_e2e_owner");
    let cookie = owner.session().unwrap();
    let r = owner.get(&format!("/console/w/{ws}")).await;
    assert_ne!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.location.contains("/console/login"), "{}", r.location);
    assert!(
        d.store
            .console()
            .session(&sha256(cookie.as_bytes()))
            .await
            .unwrap()
            .is_none(),
        "the disabled test session should be deleted"
    );
}

#[tokio::test]
async fn test_accounts_cannot_bind_or_set_up_two_step_verification() {
    let d = daemon(true).await;
    let (mut owner, _) = test_browser(&d, "t_e2e_owner");
    let page = owner.get("/console/account").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("data-test-account"), "{}", page.body);
    assert!(!page.body.contains("data-bind="), "{}", page.body);
    assert!(!page.body.contains("data-mfa-state"), "{}", page.body);
    let csrf = page.csrf();
    for path in [
        "/console/account/bind/discord",
        "/console/account/bind/line",
        "/console/account/2fa/setup",
        "/console/account/2fa/enable",
        "/console/account/2fa/disable",
        "/console/account/2fa/recovery-codes",
    ] {
        let r = owner.post(path, &csrf, &[("code", "123456")]).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}: {}", r.body);
    }
    let person = PersonId::from_stored("t_e2e_owner");
    assert!(
        d.store
            .accounts()
            .identities_of(&person)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!d.store.mfa().is_enabled(&person).await.unwrap());
}

#[tokio::test]
async fn test_accounts_cannot_redeem_invites() {
    let d = daemon(true).await;
    let (mut outsider, _) = test_browser(&d, "t_e2e_outsider");
    let invite = d.store.operator().create_invite(None).await.unwrap();
    let r = outsider
        .submit(
            "/console/workspaces/new",
            "/console/workspaces",
            &[("code", invite.code.expose()), ("name", "Sneaky")],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    let invites = d.store.operator().list_invites().await.unwrap();
    let stored = invites.iter().find(|i| i.id == invite.id).unwrap();
    assert!(stored.used_at.is_none());
}
