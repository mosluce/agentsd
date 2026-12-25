//! The connect flow: `/github/connect` and `/github/callback` against the
//! GitHub mock (github-connector task 6.4: spec "在 console 連接 GitHub",
//! "驗證 installation 歸屬" and the two security events).

mod common;

use std::time::{Duration, SystemTime};

use agents_connector_github::{
    CALLBACK_PATH, CHOOSE_PATH, CONNECT_PATH, Github, GithubSettings, HostGitConfig,
    PURPOSE_CONNECT,
};
use agents_core::testing::TEST_TENANT_ID;
use agents_core::{AgentId, AgentSpec};
use agents_store::testing::register_test_agents;
use agents_store::{
    GithubOwnerType, GithubRefusal, SecurityEvent, SecurityEventKind, SecurityLog, Store,
};
use agents_web::LinkPayload;
use agents_web::signed_link;
use common::*;
use url::Url;

const RETURN_TO: &str = "/console/w/test/agents/writer/github";

struct Rig {
    mock: Mock,
    store: Store,
    settings: GithubSettings,
    base: Url,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
}

fn spec(slug: &str, github: bool) -> AgentSpec {
    let mut s = agents_core::testing::agent_spec(slug);
    if github {
        s.connectors = vec!["github".into()];
    }
    s
}

impl Rig {
    async fn new() -> Self {
        let (mock, mock_base) = serve().await;
        mock.add_installation(100, "acme", &[]);
        mock.add_installation_of(200, "alice", "User", APP_ID, &[]);
        // Another tenant's installation the user cannot access.
        mock.add_installation(300, "victim-org", &[]);
        // An installation of another App the user can access.
        mock.add_installation_of(400, "acme", "Organization", 1, &[]);
        mock.state().user_installations = vec![100, 200, 400];
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().await.unwrap();
        register_test_agents(&store, &[spec("writer", true), spec("plain", false)])
            .await
            .unwrap();
        let settings = settings(&mock_base);
        let github = Github::new(
            settings.clone(),
            store.clone(),
            HostGitConfig::new(dir.path().join("tmp")),
        )
        .unwrap();
        github.set_security_log(SecurityLog::new(&store));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = github.router();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            mock,
            store,
            settings,
            base: Url::parse(&format!("http://{addr}/")).unwrap(),
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            _dir: dir,
        }
    }

    fn link(&self, slug: &str, purpose: &str) -> String {
        let s = spec(slug, true);
        let payload = LinkPayload::new(
            TEST_TENANT_ID,
            s.key,
            "person-1",
            purpose,
            SystemTime::now(),
            Duration::from_secs(600),
        )
        .returning_to(RETURN_TO);
        signed_link::sign(&payload, LINK_KEY.as_bytes())
    }

    /// Starts a flow: the state GitHub would send back and the cookie.
    async fn start(&self, slug: &str) -> (String, String) {
        let mut url = self
            .base
            .join(CONNECT_PATH.trim_start_matches('/'))
            .unwrap();
        url.query_pairs_mut()
            .append_pair("t", &self.link(slug, PURPOSE_CONNECT));
        let resp = self.client.get(url).send().await.unwrap();
        assert!(resp.status().is_redirection(), "{}", resp.status());
        let location = Url::parse(resp.headers()["location"].to_str().unwrap()).unwrap();
        // GitHub's authorization page first (github-connector D1).
        assert_eq!(
            location.path(),
            self.settings
                .endpoints
                .web_url("login/oauth/authorize")
                .path()
        );
        let state = location
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let cookie = resp.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(cookie, format!("github_oauth_state={state}"));
        (state, cookie)
    }

    /// GitHub's redirect back; returns the status and `Location`.
    async fn callback(&self, cookie: Option<&str>, query: &[(&str, &str)]) -> (u16, String) {
        let mut url = self
            .base
            .join(CALLBACK_PATH.trim_start_matches('/'))
            .unwrap();
        url.query_pairs_mut().extend_pairs(query);
        let mut req = self.client.get(url);
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .map(|l| l.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let body = resp.text().await.unwrap();
        assert_no_secrets(&self.mock, &body);
        assert_no_secrets(&self.mock, &location);
        (status, location)
    }

    /// Back from authorizing with a code: the chooser page (status, body,
    /// the new cookie) or a redirect.
    async fn authorized(&self, cookie: &str, state: &str) -> (u16, String, String, String) {
        let code = self.mock.issue_code();
        let mut url = self
            .base
            .join(CALLBACK_PATH.trim_start_matches('/'))
            .unwrap();
        url.query_pairs_mut()
            .append_pair("code", &code)
            .append_pair("state", state);
        let resp = self
            .client
            .get(url)
            .header("cookie", cookie)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .map(|l| l.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let new_cookie = resp
            .headers()
            .get("set-cookie")
            .map(|c| c.to_str().unwrap().split(';').next().unwrap().to_owned())
            .unwrap_or_default();
        let body = resp.text().await.unwrap();
        assert_no_secrets(&self.mock, &body);
        (status, body, new_cookie, location)
    }

    /// Posts the chooser's form.
    async fn choose(&self, cookie: Option<&str>, state: &str, installation: &str) -> (u16, String) {
        let url = self.base.join(CHOOSE_PATH.trim_start_matches('/')).unwrap();
        let mut req = self
            .client
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(
                url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("state", state)
                    .append_pair("installation_id", installation)
                    .finish(),
            );
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .map(|l| l.to_str().unwrap().to_owned())
            .unwrap_or_default();
        (status, location)
    }

    async fn connected(&self, slug: &str) -> Option<agents_store::GithubConnectionInfo> {
        self.store
            .tenant(TEST_TENANT_ID)
            .agent(spec(slug, true).key)
            .await
            .unwrap()
            .github_connection_info()
            .await
            .unwrap()
    }

    /// Security events of `kind`, waiting briefly for background writes.
    async fn events(&self, kind: SecurityEventKind) -> Vec<SecurityEvent> {
        for _ in 0..50 {
            let all = self
                .store
                .security_events()
                .list_for_tenant(TEST_TENANT_ID, 100)
                .await
                .unwrap();
            let found: Vec<_> = all.into_iter().filter(|e| e.kind == kind).collect();
            if !found.is_empty() {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Vec::new()
    }
}

fn state_of(location: &str) -> String {
    Url::parse(location)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned()
}

fn result(location: &str) -> &str {
    location
        .rsplit_once("google=")
        .map(|(_, r)| r)
        .unwrap_or("")
}

#[tokio::test]
async fn connect_to_an_org() {
    let rig = Rig::new().await;
    let (state, cookie) = rig.start("writer").await;
    let code = rig.mock.issue_code();
    let (status, location) = rig
        .callback(
            Some(&cookie),
            &[
                ("code", &code),
                ("installation_id", "100"),
                ("setup_action", "install"),
                ("state", &state),
            ],
        )
        .await;
    assert_eq!(status, 303);
    assert!(location.starts_with(RETURN_TO), "{location}");
    assert_eq!(result(&location), "github-connected");
    let info = rig.connected("writer").await.unwrap();
    assert_eq!(info.installation_id, 100);
    assert_eq!(info.owner_login, "acme");
    assert_eq!(info.owner_type, GithubOwnerType::Organization);
    assert_eq!(info.github_user_id, 9);

    let ev = rig.events(SecurityEventKind::GithubConnected).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].actor_user_id.as_deref(), Some("person-1"));
    assert_eq!(ev[0].detail.agent.as_deref(), Some("writer"));
    assert_eq!(ev[0].detail.github_owner.as_deref(), Some("acme"));
    assert_eq!(ev[0].detail.github_installation, Some(100));

    // The state is single-use.
    let (status, _) = rig
        .callback(
            Some(&cookie),
            &[("code", "x"), ("installation_id", "100"), ("state", &state)],
        )
        .await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn connect_a_personal_account() {
    let rig = Rig::new().await;
    let (state, cookie) = rig.start("writer").await;
    let code = rig.mock.issue_code();
    let (_, location) = rig
        .callback(
            Some(&cookie),
            &[
                ("code", &code),
                ("installation_id", "200"),
                ("state", &state),
            ],
        )
        .await;
    assert_eq!(result(&location), "github-connected");
    let info = rig.connected("writer").await.unwrap();
    assert_eq!(info.owner_login, "alice");
    assert_eq!(info.owner_type, GithubOwnerType::User);
}

#[tokio::test]
async fn cancelled_at_github_saves_nothing() {
    let rig = Rig::new().await;
    let (state, cookie) = rig.start("writer").await;
    let (_, location) = rig
        .callback(
            Some(&cookie),
            &[("error", "access_denied"), ("state", &state)],
        )
        .await;
    assert_eq!(result(&location), "github-cancelled");
    assert!(rig.connected("writer").await.is_none());
}

#[tokio::test]
async fn waiting_for_org_approval_saves_nothing() {
    let rig = Rig::new().await;
    // No installation yet: authorizing leads to the installation page.
    rig.mock.state().user_installations = vec![];
    let (state, cookie) = rig.start("writer").await;
    let (status, _, cookie, location) = rig.authorized(&cookie, &state).await;
    assert_eq!(status, 303);
    let state = state_of(&location);
    let code = rig.mock.issue_code();
    let (_, location) = rig
        .callback(
            Some(&cookie),
            &[
                ("code", &code),
                ("setup_action", "request"),
                ("state", &state),
            ],
        )
        .await;
    assert_eq!(result(&location), "github-pending-approval");
    assert!(rig.connected("writer").await.is_none());
    // Only the authorization step's code was exchanged.
    assert_eq!(rig.mock.requests_to("/access_token").len(), 1);
}

#[tokio::test]
async fn forged_callbacks_are_refused() {
    let rig = Rig::new().await;
    let (state, _cookie) = rig.start("writer").await;
    let code = rig.mock.issue_code();
    let q = [
        ("code", code.as_str()),
        ("installation_id", "100"),
        ("state", state.as_str()),
    ];
    // No cookie, or another browser's.
    let (status, _) = rig.callback(None, &q).await;
    assert_eq!(status, 403);
    let (status, _) = rig
        .callback(Some("github_oauth_state=someone-else"), &q)
        .await;
    assert_eq!(status, 403);
    // A state that was never issued.
    let (status, _) = rig
        .callback(
            Some("github_oauth_state=made-up"),
            &[
                ("code", &code),
                ("installation_id", "100"),
                ("state", "made-up"),
            ],
        )
        .await;
    assert_eq!(status, 403);
    assert!(rig.connected("writer").await.is_none());
    assert!(rig.mock.requests_to("/access_token").is_empty());
}

#[tokio::test]
async fn someone_elses_installation_is_refused_and_logged() {
    let rig = Rig::new().await;
    for (installation, reason) in [
        ("300", GithubRefusal::NotAccessible),
        ("400", GithubRefusal::WrongApp),
    ] {
        let (state, cookie) = rig.start("writer").await;
        let code = rig.mock.issue_code();
        let (_, location) = rig
            .callback(
                Some(&cookie),
                &[
                    ("code", &code),
                    ("installation_id", installation),
                    ("state", &state),
                ],
            )
            .await;
        assert_eq!(result(&location), "github-refused", "{installation}");
        assert!(rig.connected("writer").await.is_none());
        let ev = rig.events(SecurityEventKind::GithubConnectRefused).await;
        let ev = ev
            .iter()
            .find(|e| e.detail.github_installation == Some(installation.parse().unwrap()))
            .expect("refusal recorded");
        assert_eq!(ev.detail.github_refusal, Some(reason));
        assert_eq!(ev.detail.agent.as_deref(), Some("writer"));
        assert_eq!(ev.actor_user_id.as_deref(), Some("person-1"));
        let raw = format!("{ev:?}");
        assert_no_secrets(&rig.mock, &raw);
    }
}

#[tokio::test]
async fn links_for_other_purposes_or_disabled_agents_are_refused() {
    let rig = Rig::new().await;
    for t in [
        rig.link("writer", "gdrive-connect"),
        rig.link("plain", PURPOSE_CONNECT),
        "garbage".to_owned(),
    ] {
        let mut url = rig.base.join(CONNECT_PATH.trim_start_matches('/')).unwrap();
        url.query_pairs_mut().append_pair("t", &t);
        let resp = rig.client.get(url).send().await.unwrap();
        assert_eq!(resp.status(), 403);
        assert!(resp.headers().get("set-cookie").is_none());
    }
    assert!(AgentId::new("plain").is_ok());
}

/// The App is already installed on the account (another agent, or an
/// earlier try): GitHub shows the installation's settings and comes back
/// with `setup_action=update` and no code. The platform then sends the
/// member to GitHub's authorization page with a fresh state that
/// remembers the installation, and finishes when the code comes back
/// (found on staging).
#[tokio::test]
async fn an_existing_installation_goes_through_authorization() {
    let rig = Rig::new().await;
    let (state, cookie) = rig.start("writer").await;
    let (status, location) = rig
        .callback(
            Some(&cookie),
            &[
                ("installation_id", "200"),
                ("setup_action", "update"),
                ("state", &state),
            ],
        )
        .await;
    assert_eq!(status, 303);
    let auth = Url::parse(&location).unwrap();
    assert_eq!(
        auth.path(),
        rig.settings
            .endpoints
            .web_url("login/oauth/authorize")
            .path()
    );
    let q: std::collections::HashMap<_, _> = auth.query_pairs().into_owned().collect();
    assert_eq!(q["client_id"], rig.settings.client_id);
    assert_eq!(
        q["redirect_uri"],
        rig.settings.public(CALLBACK_PATH).to_string()
    );
    let next = q["state"].clone();
    assert_ne!(next, state);
    assert!(rig.connected("writer").await.is_none());
    // The first state is used up.
    let (status, _) = rig
        .callback(
            Some(&cookie),
            &[("installation_id", "200"), ("state", &state)],
        )
        .await;
    assert_eq!(status, 403);

    // Back from authorizing: only `code` and `state`.
    let cookie = format!("github_oauth_state={next}");
    let code = rig.mock.issue_code();
    let (status, location) = rig
        .callback(Some(&cookie), &[("code", &code), ("state", &next)])
        .await;
    assert_eq!(status, 303);
    assert_eq!(result(&location), "github-connected");
    let info = rig.connected("writer").await.unwrap();
    assert_eq!(info.installation_id, 200);
    assert_eq!(info.owner_login, "alice");
}

/// The remembered installation is still checked against the member's own
/// installations: a forged id is refused after authorizing.
#[tokio::test]
async fn a_remembered_installation_is_still_verified() {
    let rig = Rig::new().await;
    let (state, cookie) = rig.start("writer").await;
    let (_, location) = rig
        .callback(
            Some(&cookie),
            &[("installation_id", "300"), ("state", &state)],
        )
        .await;
    let next = Url::parse(&location)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let code = rig.mock.issue_code();
    let (_, location) = rig
        .callback(
            Some(&format!("github_oauth_state={next}")),
            &[("code", &code), ("state", &next)],
        )
        .await;
    assert_eq!(result(&location), "github-refused");
    assert!(rig.connected("writer").await.is_none());
}

/// github-connector D1 "已安裝帳號": after authorizing, the member picks
/// one of the App's installations they can access; no change at GitHub is
/// needed.
#[tokio::test]
async fn an_installed_account_is_chosen_without_touching_github() {
    let rig = Rig::new().await;
    let (state, cookie) = rig.start("writer").await;
    let (status, body, cookie, _) = rig.authorized(&cookie, &state).await;
    assert_eq!(status, 200, "{body}");
    // This App's installations the member can access, not another App's
    // (400) nor ones the member cannot access (300).
    assert!(
        body.contains("acme <small>(organization)</small>"),
        "{body}"
    );
    assert!(
        body.contains("alice <small>(personal account)</small>"),
        "{body}"
    );
    assert!(body.contains("value=\"100\"") && body.contains("value=\"200\""));
    assert!(!body.contains("value=\"300\"") && !body.contains("value=\"400\""));
    assert!(body.contains("/installations/new?state="), "{body}");
    let next = cookie
        .strip_prefix("github_oauth_state=")
        .unwrap()
        .to_owned();
    assert_ne!(next, state);
    assert!(body.contains(&format!("value=\"{next}\"")));
    assert!(rig.connected("writer").await.is_none());

    let (status, location) = rig.choose(Some(&cookie), &next, "200").await;
    assert_eq!(status, 303);
    assert!(location.starts_with(RETURN_TO), "{location}");
    assert_eq!(result(&location), "github-connected");
    let info = rig.connected("writer").await.unwrap();
    assert_eq!(info.installation_id, 200);
    assert_eq!(info.owner_login, "alice");
    let ev = rig.events(SecurityEventKind::GithubConnected).await;
    assert_eq!(ev[0].detail.github_installation, Some(200));

    // The state is single-use.
    let (status, _) = rig.choose(Some(&cookie), &next, "100").await;
    assert_eq!(status, 403);
    assert_eq!(rig.connected("writer").await.unwrap().installation_id, 200);
}

/// The chooser's form is checked like a callback: the cookie must match,
/// and the posted installation must be one the member can access.
#[tokio::test]
async fn the_chooser_refuses_forged_posts() {
    let rig = Rig::new().await;
    let (state, cookie) = rig.start("writer").await;
    let (_, _, cookie, _) = rig.authorized(&cookie, &state).await;
    let next = cookie
        .strip_prefix("github_oauth_state=")
        .unwrap()
        .to_owned();
    // Without the cookie (another site posting the form), nothing happens
    // and the flow stays usable.
    let (status, _) = rig.choose(None, &next, "100").await;
    assert_eq!(status, 403);
    let (status, _) = rig
        .choose(Some("github_oauth_state=someone-else"), &next, "100")
        .await;
    assert_eq!(status, 403);
    // Someone else's installation, edited into the form.
    let (_, location) = rig.choose(Some(&cookie), &next, "300").await;
    assert_eq!(result(&location), "github-refused");
    assert!(rig.connected("writer").await.is_none());
    let ev = rig.events(SecurityEventKind::GithubConnectRefused).await;
    assert_eq!(ev[0].detail.github_installation, Some(300));
    assert_eq!(
        ev[0].detail.github_refusal,
        Some(GithubRefusal::NotAccessible)
    );
}

/// No installation of the App yet: authorizing goes on to the
/// installation page, and installing finishes the connection.
#[tokio::test]
async fn without_installations_the_member_installs_first() {
    let rig = Rig::new().await;
    rig.mock.state().user_installations = vec![];
    let (state, cookie) = rig.start("writer").await;
    let (status, _, cookie, location) = rig.authorized(&cookie, &state).await;
    assert_eq!(status, 303);
    let install = Url::parse(&location).unwrap();
    assert_eq!(
        install.path(),
        rig.settings
            .endpoints
            .web_url("apps/agents-test/installations/new")
            .path()
    );
    let next = state_of(&location);
    assert_eq!(cookie, format!("github_oauth_state={next}"));
    // The member installs on their personal account.
    rig.mock.state().user_installations = vec![200];
    let code = rig.mock.issue_code();
    let (_, location) = rig
        .callback(
            Some(&cookie),
            &[
                ("code", &code),
                ("installation_id", "200"),
                ("setup_action", "install"),
                ("state", &next),
            ],
        )
        .await;
    assert_eq!(result(&location), "github-connected");
    assert_eq!(rig.connected("writer").await.unwrap().owner_login, "alice");
}

/// Cancelling at the authorization page returns with `error`.
#[tokio::test]
async fn cancelling_the_authorization_saves_nothing() {
    let rig = Rig::new().await;
    let (state, cookie) = rig.start("writer").await;
    let (_, location) = rig
        .callback(
            Some(&cookie),
            &[("error", "access_denied"), ("state", &state)],
        )
        .await;
    assert_eq!(result(&location), "github-cancelled");
    assert!(rig.mock.requests_to("/access_token").is_empty());
}
