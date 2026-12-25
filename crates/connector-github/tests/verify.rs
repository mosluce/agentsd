//! Installation ownership check against the GitHub mock (github-connector
//! task 3.2, design D2).

mod common;

use agents_connector_github::{
    Http, OAuthError, VerifiedInstallation, VerifyError, exchange_code, verify_installation,
};
use agents_store::{GithubOwnerType, SecretString};
use common::*;

/// Exchanges a fresh code for a user token, as the setup callback does.
async fn user_token(
    mock: &Mock,
    http: &Http,
    settings: &agents_connector_github::GithubSettings,
) -> SecretString {
    let code = mock.issue_code();
    exchange_code(http, settings, &code)
        .await
        .unwrap()
        .access_token
}

#[tokio::test]
async fn accessible_installation_of_our_app_is_verified_with_owner_details() {
    let (mock, base) = serve().await;
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    mock.add_installation_of(100, "acme", "Organization", APP_ID, &[]);
    mock.add_installation_of(200, "alice", "User", APP_ID, &[]);
    mock.state().user_installations = vec![100, 200];
    let token = user_token(&mock, &http, &settings).await;

    assert_eq!(
        verify_installation(&http, &settings, &token, 100)
            .await
            .unwrap(),
        VerifiedInstallation {
            installation_id: 100,
            owner_login: "acme".into(),
            owner_id: 1000,
            owner_type: GithubOwnerType::Organization,
            github_user_id: 9,
            github_login: "alice".into(),
        }
    );
    let personal = verify_installation(&http, &settings, &token, 200)
        .await
        .unwrap();
    assert_eq!(personal.owner_type, GithubOwnerType::User);
    assert_eq!(personal.owner_login, "alice");

    // Only the user token was used, never the App JWT, for these lookups.
    for r in mock.requests_to("/user/installations") {
        assert!(r.auth.as_deref().unwrap().starts_with("Bearer ghu_"));
    }
}

#[tokio::test]
async fn someone_elses_installation_is_refused() {
    let (mock, base) = serve().await;
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    // Tenant A's installation exists, but this user cannot access it.
    mock.add_installation(100, "acme", &[]);
    mock.add_installation_of(300, "bob", "User", APP_ID, &[]);
    mock.state().user_installations = vec![300];
    let token = user_token(&mock, &http, &settings).await;

    let err = verify_installation(&http, &settings, &token, 100)
        .await
        .unwrap_err();
    assert_eq!(err, VerifyError::NotAccessible);
    assert_eq!(err.reason(), "installation not accessible to user");
    assert_no_secrets(&mock, &format!("{err} {err:?}"));
    // Nor an id that does not exist at all.
    assert_eq!(
        verify_installation(&http, &settings, &token, 424242).await,
        Err(VerifyError::NotAccessible)
    );
}

#[tokio::test]
async fn installation_of_another_app_is_refused() {
    let (mock, base) = serve().await;
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    mock.add_installation_of(100, "acme", "Organization", 1111, &[]);
    mock.state().user_installations = vec![100];
    let token = user_token(&mock, &http, &settings).await;
    assert_eq!(
        verify_installation(&http, &settings, &token, 100).await,
        Err(VerifyError::WrongApp)
    );
}

#[tokio::test]
async fn later_pages_are_searched() {
    let (mock, base) = serve().await;
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    mock.add_installation(100, "acme", &[]);
    {
        let mut s = mock.state();
        s.filler_installations = 230;
        s.user_installations = vec![100];
    }
    let token = user_token(&mock, &http, &settings).await;
    let v = verify_installation(&http, &settings, &token, 100)
        .await
        .unwrap();
    assert_eq!(v.owner_login, "acme");
    assert_eq!(mock.requests_to("/user/installations").len(), 3);
}

#[tokio::test]
async fn invalid_user_token_or_code_fails() {
    let (mock, base) = serve().await;
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    mock.add_installation(100, "acme", &[]);
    mock.state().user_installations = vec![100];

    let err = verify_installation(&http, &settings, &SecretString::new("ghu_NOT-ISSUED"), 100)
        .await
        .unwrap_err();
    assert!(matches!(err, VerifyError::Other(_)), "{err:?}");
    assert!(!err.to_string().contains("ghu_"), "{err}");

    // A code is single-use.
    let code = mock.issue_code();
    exchange_code(&http, &settings, &code).await.unwrap();
    assert_eq!(
        exchange_code(&http, &settings, &code).await.unwrap_err(),
        OAuthError::BadCode
    );
}
