//! Installation and user tokens against the GitHub mock (github-connector
//! tasks 3.1).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agents_connector_github::{
    ConnectionStore, Http, InstallationError, InstallationTokens, StoredConnections, TokenPurpose,
    UserTokenError, UserTokens, installation_exists,
};
use agents_core::AgentId;
use agents_store::testing::TestTenantExt;
use agents_store::{
    AgentStore, GithubConnection, GithubConnectionInfo, GithubOwnerType, SecretString, Store,
};
use async_trait::async_trait;
use common::*;
use serde_json::json;

async fn agent(store: &Store, slug: &str) -> AgentStore {
    store.test_agent_store(&AgentId::new(slug).unwrap()).await
}

fn info() -> GithubConnectionInfo {
    GithubConnectionInfo {
        installation_id: 100,
        owner_login: "acme".into(),
        owner_id: 1,
        owner_type: GithubOwnerType::Organization,
        github_user_id: 9,
    }
}

async fn connect(mock: &Mock, a: &AgentStore) -> String {
    let rt = mock.issue_refresh_token();
    a.save_github_connection(&master_key(), &info(), &SecretString::new(rt.clone()))
        .await
        .unwrap();
    rt
}

// ---------------------------------------------------------------- installation

#[tokio::test]
async fn installation_token_is_narrowed_cached_and_signed_with_the_app_jwt() {
    let (mock, base) = serve().await;
    mock.add_installation(100, "acme", &[11, 12]);
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    let tokens = InstallationTokens::default();

    let t1 = tokens
        .token(&http, &settings, 100, Some(11), TokenPurpose::ContentsWrite)
        .await
        .unwrap();
    let t2 = tokens
        .token(&http, &settings, 100, Some(11), TokenPurpose::ContentsWrite)
        .await
        .unwrap();
    assert_eq!(t1, t2, "served from cache");
    let reqs = mock.requests_to("/access_tokens");
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].json(),
        json!({"permissions": {"contents": "write"}, "repository_ids": [11]})
    );

    // Another purpose or repo is another token.
    tokens
        .token(&http, &settings, 100, Some(12), TokenPurpose::PagesWrite)
        .await
        .unwrap();
    let reqs = mock.requests_to("/access_tokens");
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[1].json(),
        json!({"permissions": {"pages": "write", "administration": "write"}, "repository_ids": [12]})
    );
    assert!(t1.expose().starts_with("ghs_"));
    assert_no_secrets(&mock, &format!("{t1:?}"));
}

#[tokio::test]
async fn installation_token_close_to_expiry_is_not_cached() {
    let (mock, base) = serve().await;
    mock.add_installation(100, "acme", &[11]);
    mock.state().installation_token_ttl = Duration::from_secs(4 * 60);
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    let tokens = InstallationTokens::default();
    for _ in 0..2 {
        tokens
            .token(&http, &settings, 100, Some(11), TokenPurpose::Metadata)
            .await
            .unwrap();
    }
    assert_eq!(mock.requests_to("/access_tokens").len(), 2);
}

#[tokio::test]
async fn uninstalled_and_inaccessible_are_told_apart() {
    let (mock, base) = serve().await;
    mock.add_installation(100, "acme", &[11]);
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    let tokens = InstallationTokens::default();

    assert_eq!(
        tokens
            .token(&http, &settings, 100, Some(99), TokenPurpose::ContentsRead)
            .await,
        Err(InstallationError::RepoInaccessible)
    );
    assert_eq!(
        tokens
            .token(&http, &settings, 555, Some(11), TokenPurpose::ContentsRead)
            .await,
        Err(InstallationError::Gone)
    );
    assert!(installation_exists(&http, &settings, 100).await.unwrap());
    assert!(!installation_exists(&http, &settings, 555).await.unwrap());

    // A cached token is dropped once the installation is known gone.
    tokens
        .token(&http, &settings, 100, Some(11), TokenPurpose::Metadata)
        .await
        .unwrap();
    mock.state().installations.clear();
    tokens.forget_installation(100);
    assert_eq!(
        tokens
            .token(&http, &settings, 100, Some(11), TokenPurpose::Metadata)
            .await,
        Err(InstallationError::Gone)
    );
}

// ------------------------------------------------------------------------ user

#[tokio::test]
async fn refresh_rotates_and_stores_the_new_refresh_token_then_caches() {
    let (mock, base) = serve().await;
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    let store = Store::open_in_memory().await.unwrap();
    let a = agent(&store, "a").await;
    let first_rt = connect(&mock, &a).await;
    let users = UserTokens::default();
    let conns = StoredConnections {
        master_key: &settings.master_key,
    };

    let t = users
        .access_token(&a, &http, &settings, &conns)
        .await
        .unwrap();
    assert!(t.access_token.expose().starts_with("ghu_"));
    assert_eq!(t.info, info());
    let stored = a.github_connection(&master_key()).await.unwrap().unwrap();
    assert_ne!(
        stored.refresh_token.expose(),
        first_rt,
        "rotated token stored"
    );

    // Cached: no second refresh.
    let t2 = users
        .access_token(&a, &http, &settings, &conns)
        .await
        .unwrap();
    assert_eq!(t2.access_token, t.access_token);
    assert_eq!(mock.requests_to("/login/oauth/access_token").len(), 1);
    let form = mock.requests_to("/login/oauth/access_token")[0].form();
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!(form["refresh_token"], first_rt);

    // After a 401 the caller invalidates; the stored (rotated) token works.
    users.invalidate(&a).await;
    users
        .access_token(&a, &http, &settings, &conns)
        .await
        .unwrap();
    assert_eq!(mock.requests_to("/login/oauth/access_token").len(), 2);
}

#[tokio::test]
async fn bad_refresh_token_means_reauthorize_and_disconnect_means_not_connected() {
    let (mock, base) = serve().await;
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    let store = Store::open_in_memory().await.unwrap();
    let a = agent(&store, "a").await;
    let users = UserTokens::default();
    let conns = StoredConnections {
        master_key: &settings.master_key,
    };

    assert_eq!(
        users
            .access_token(&a, &http, &settings, &conns)
            .await
            .unwrap_err(),
        UserTokenError::NotConnected
    );

    // A refresh token GitHub no longer accepts (revoked by the user).
    a.save_github_connection(&master_key(), &info(), &SecretString::new("ghr_REVOKED"))
        .await
        .unwrap();
    let err = users
        .access_token(&a, &http, &settings, &conns)
        .await
        .unwrap_err();
    assert_eq!(err, UserTokenError::Reauthorize);
    assert_no_secrets(&mock, &format!("{err} {err:?}"));

    // A cached token is not served after a disconnect.
    connect(&mock, &a).await;
    users
        .access_token(&a, &http, &settings, &conns)
        .await
        .unwrap();
    a.delete_github_connection().await.unwrap();
    assert_eq!(
        users
            .access_token(&a, &http, &settings, &conns)
            .await
            .unwrap_err(),
        UserTokenError::NotConnected
    );
}

#[tokio::test]
async fn concurrent_callers_share_one_refresh() {
    let (mock, base) = serve().await;
    mock.state().refresh_delay = Duration::from_millis(200);
    let settings = Arc::new(settings(&base));
    let http = Http::new(&settings).unwrap();
    let store = Store::open_in_memory().await.unwrap();
    let a = agent(&store, "a").await;
    connect(&mock, &a).await;
    let users = Arc::new(UserTokens::default());

    let mut handles = Vec::new();
    for _ in 0..5 {
        let (users, http, settings, a) = (users.clone(), http.clone(), settings.clone(), a.clone());
        handles.push(tokio::spawn(async move {
            let conns = StoredConnections {
                master_key: &settings.master_key,
            };
            users
                .access_token(&a, &http, &settings, &conns)
                .await
                .map(|t| t.access_token)
        }));
    }
    let mut tokens = Vec::new();
    for h in handles {
        tokens.push(h.await.unwrap().expect("no caller sees bad_refresh_token"));
    }
    assert!(tokens.windows(2).all(|w| w[0] == w[1]));
    assert_eq!(mock.requests_to("/login/oauth/access_token").len(), 1);
}

/// Loads the real connection but fails (or reports a disconnect) when
/// storing the rotated refresh token.
struct FailingSave<'a> {
    inner: StoredConnections<'a>,
    disconnected: bool,
    saved: AtomicBool,
}

#[async_trait]
impl ConnectionStore for FailingSave<'_> {
    async fn load(&self, agent: &AgentStore) -> Result<Option<GithubConnection>, String> {
        self.inner.load(agent).await
    }

    async fn save_refresh_token(
        &self,
        _agent: &AgentStore,
        _refresh_token: &SecretString,
    ) -> Result<bool, String> {
        self.saved.store(true, Ordering::SeqCst);
        if self.disconnected {
            Ok(false)
        } else {
            Err("cannot store the renewed GitHub authorization".into())
        }
    }
}

#[tokio::test]
async fn new_tokens_are_not_used_when_the_refresh_token_cannot_be_stored() {
    let (mock, base) = serve().await;
    let settings = settings(&base);
    let http = Http::new(&settings).unwrap();
    let store = Store::open_in_memory().await.unwrap();
    let a = agent(&store, "a").await;
    let users = UserTokens::default();

    for disconnected in [false, true] {
        // Each round starts from a refresh token GitHub still accepts.
        connect(&mock, &a).await;
        let failing = FailingSave {
            inner: StoredConnections {
                master_key: &settings.master_key,
            },
            disconnected,
            saved: AtomicBool::new(false),
        };
        let err = users
            .access_token(&a, &http, &settings, &failing)
            .await
            .unwrap_err();
        assert!(failing.saved.load(Ordering::SeqCst));
        if disconnected {
            assert_eq!(err, UserTokenError::NotConnected);
        } else {
            assert!(matches!(err, UserTokenError::Other(_)), "{err:?}");
        }
        assert_no_secrets(&mock, &format!("{err}"));
    }

    // Nothing was cached, and the stored refresh token is the old, now
    // rotated-away one: the next call needs a new connection.
    let conns = StoredConnections {
        master_key: &settings.master_key,
    };
    assert_eq!(
        users
            .access_token(&a, &http, &settings, &conns)
            .await
            .unwrap_err(),
        UserTokenError::Reauthorize
    );
}
