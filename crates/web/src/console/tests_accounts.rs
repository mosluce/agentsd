//! console-line-login: signing in with LINE, binding identities on the
//! account page (implementation tests; the scenario-by-scenario acceptance
//! tests are in `tests_acceptance_accounts.rs`).

use agents_store::{IdentityKind, PersonId};

use super::*;

const LINE_USER: &str = "U0123456789abcdef0123456789abcdef";

#[tokio::test]
async fn first_line_sign_in_creates_a_person_and_asks_for_an_invite() {
    let h = Harness::with_line_login(true).await;
    let mut b = h.browser();
    let resp = b.login_line(&h, LINE_USER, "Fang").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), "/console");
    let home = b.get("/console").await;
    assert_eq!(home.location(), "/console/workspaces/new");
    let person = h
        .store
        .accounts()
        .person_by_identity(IdentityKind::Line, LINE_USER)
        .await
        .unwrap()
        .unwrap();
    assert!(person.as_str().starts_with("p_"), "{person}");
}

#[tokio::test]
async fn binding_line_lets_the_same_person_sign_in_with_line() {
    let h = Harness::with_line_login(true).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let resp = b.bind(&h, "line", LINE_USER, "Mei LINE").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), "/console/account");
    let page = b.get("/console/account").await;
    assert!(
        page.body.contains("data-identity=\"line\""),
        "{}",
        page.body
    );
    assert!(page.body.contains("Mei LINE"));

    // A fresh browser signing in with LINE enters the same person.
    let mut other = h.browser();
    let resp = other.login_line(&h, LINE_USER, "Mei LINE").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let home = other.get("/console").await;
    assert_eq!(home.location(), format!("/console/w/{ws}"));
    assert_eq!(
        h.store
            .accounts()
            .person_by_identity(IdentityKind::Line, LINE_USER)
            .await
            .unwrap(),
        Some(PersonId::from_stored(OWNER))
    );
}

#[tokio::test]
async fn login_page_offers_line_only_when_configured() {
    let with = Harness::with_line_login(false).await;
    let page = with.browser().get("/console/login").await;
    assert!(page.body.contains("data-login=\"line\""));
    assert!(page.body.contains("data-login=\"discord\""));
    let csp = page.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(csp.contains("https://access.line.me"), "{csp}");

    let without = Harness::new().await;
    let page = without.browser().get("/console/login").await;
    assert!(!page.body.contains("data-login=\"line\""));
    let csp = page.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(!csp.contains("access.line.me"), "{csp}");
}
