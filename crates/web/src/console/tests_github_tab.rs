//! github-connector 7.1–7.3: the agent page's "GitHub" tab over a fake
//! [`GithubConsole`] (the real one is tested in agentsd).

use std::collections::HashMap;
use std::time::Duration as StdDuration;

use agents_core::{AgentKey, AgentSpec, TenantId};
use agents_store::{SecurityEvent, SecurityEventFilter, SecurityEventKind};
use async_trait::async_trait;

use super::super::{
    GithubConsole, GithubConsoleError, GithubOwnerView, GithubRepoView, GithubState,
};
use super::*;

const CONNECTOR: &str = "github";

/// In-memory GitHub connector: per-agent connection and repos plus a call
/// log. Connect enables the agent's connector, disconnect turns it off and
/// keeps the repos, like the daemon's implementation.
pub(super) struct FakeGithub {
    directory: Arc<AgentDirectory>,
    pub state: Mutex<FakeState>,
}

#[derive(Default)]
pub(super) struct FakeState {
    pub owner: HashMap<AgentKey, GithubOwnerView>,
    pub repos: HashMap<AgentKey, Vec<GithubRepoView>>,
    pub calls: Vec<String>,
}

impl FakeGithub {
    pub fn new(directory: Arc<AgentDirectory>) -> Self {
        Self {
            directory,
            state: Mutex::new(FakeState::default()),
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    fn log(&self, call: String) {
        self.state.lock().unwrap().calls.push(call);
    }
}

#[async_trait]
impl GithubConsole for FakeGithub {
    async fn state(&self, agent: &AgentSpec) -> Result<GithubState, GithubConsoleError> {
        let s = self.state.lock().unwrap();
        Ok(GithubState {
            enabled: agent.has_connector(CONNECTOR),
            owner: s.owner.get(&agent.key).cloned(),
            repos: s.repos.get(&agent.key).cloned().unwrap_or_default(),
        })
    }

    async fn connect(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GithubConsoleError> {
        self.directory
            .enable_connector(agent.tenant_id, agent.key, CONNECTOR)
            .await
            .unwrap();
        self.log(format!("connect {} {user_id} {return_to}", agent.id));
        Ok(format!(
            "https://agents.example.com/github/connect?t=fake-{}",
            agent.id
        ))
    }

    async fn disconnect(&self, agent: &AgentSpec) -> Result<bool, GithubConsoleError> {
        let had = {
            let mut s = self.state.lock().unwrap();
            s.calls.push(format!("disconnect {}", agent.id));
            s.owner.remove(&agent.key).is_some()
        };
        self.directory
            .disable_connector(agent.tenant_id, agent.key, CONNECTOR)
            .await
            .unwrap();
        Ok(had)
    }

    async fn remove_repo(
        &self,
        agent: &AgentSpec,
        repo_id: i64,
    ) -> Result<bool, GithubConsoleError> {
        let mut s = self.state.lock().unwrap();
        s.calls.push(format!("remove_repo {} {repo_id}", agent.id));
        let list = s.repos.entry(agent.key).or_default();
        let before = list.len();
        list.retain(|r| r.repo_id != repo_id);
        Ok(list.len() != before)
    }
}

// ----- tests -----------------------------------------------------------------------

async fn create_agent(b: &mut Browser, ws: TenantId, name: &str, slug: &str) {
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &agent_fields(name, slug, "claude-sonnet-5-5"),
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    b.get(resp.location()).await; // drop the "created" flash
}

/// Mei (OWNER) with workspace "Acme" and the agents `writer` and `reader`
/// (no connectors), `[github]` configured.
async fn setup() -> (Harness, Browser, TenantId) {
    let h = Harness::with_github(false).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    create_agent(&mut b, ws, "Writer", "writer").await;
    create_agent(&mut b, ws, "Reader", "reader").await;
    (h, b, ws)
}

fn tab(ws: TenantId) -> String {
    format!("/console/w/{ws}/agents/writer/github")
}

fn spec(h: &Harness, ws: TenantId, slug: &str) -> AgentSpec {
    h.directory
        .by_slug(ws, &agents_core::AgentId::new(slug).unwrap())
        .unwrap()
}

fn fake(h: &Harness) -> &FakeGithub {
    h.github.as_deref().expect("[github] configured")
}

/// Stores a connection and two repos for `slug`, as a finished connect
/// flow and two `github_create_repo` calls would.
async fn connect_with_repos(h: &Harness, ws: TenantId, slug: &str) {
    let agent = spec(h, ws, slug);
    h.directory
        .enable_connector(ws, agent.key, CONNECTOR)
        .await
        .unwrap();
    let mut s = fake(h).state.lock().unwrap();
    s.owner.insert(
        agent.key,
        GithubOwnerView {
            login: "acme-dev".into(),
            organization: true,
        },
    );
    s.repos.insert(
        agent.key,
        vec![
            GithubRepoView {
                repo_id: 101,
                full_name: "acme-dev/notes-app".into(),
                private: true,
                pages_url: None,
                created_at: "2026-11-02T03:00:00Z".parse().unwrap(),
            },
            GithubRepoView {
                repo_id: 102,
                full_name: "acme-dev/landing".into(),
                private: false,
                pages_url: Some("https://acme-dev.github.io/landing/".into()),
                created_at: "2026-11-05T03:00:00Z".parse().unwrap(),
            },
        ],
    );
}

async fn wait_kind(h: &Harness, kind: SecurityEventKind) -> Vec<SecurityEvent> {
    let all = || async {
        h.store
            .security_events()
            .query(&SecurityEventFilter {
                limit: Some(1000),
                ..SecurityEventFilter::default()
            })
            .await
            .unwrap()
    };
    for _ in 0..200 {
        if all().await.iter().any(|e| e.kind == kind) {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    all().await.into_iter().filter(|e| e.kind == kind).collect()
}

#[tokio::test]
async fn tab_is_shown_only_when_github_is_configured() {
    // Not configured: no tab link, the URL and its actions are 404.
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    create_agent(&mut b, ws, "Writer", "writer").await;
    let page = b.get(&format!("/console/w/{ws}/agents/writer")).await;
    assert!(!page.body.contains(&tab(ws)), "no tab link");
    assert_eq!(b.get(&tab(ws)).await.status, StatusCode::NOT_FOUND);
    let resp = b
        .post(&format!("{}/connect", tab(ws)), &page.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);

    // Configured: the tab is linked from every agent tab.
    let (_h, mut b, ws) = setup().await;
    let page = b.get(&format!("/console/w/{ws}/agents/writer/tools")).await;
    assert!(page.body.contains(&format!("href=\"{}\"", tab(ws))));
    let page = b.get(&tab(ws)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("aria-current=\"page\""));
}

#[tokio::test]
async fn not_connected_view() {
    let tr = Tr::new(Lang::En);
    let (_h, mut b, ws) = setup().await;
    let page = b.get(&tab(ws)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(&page.body, &tr.t("agents-github-status-not-connected")));
    assert!(
        page.body
            .contains(&format!("action=\"{}/connect\"", tab(ws)))
    );
    assert!(!page.body.contains("/disconnect\""));
    assert!(page.body.contains("id=\"github-repos-empty\""));
    assert!(has(&page.body, &tr.t("agents-github-scope-hint")));
}

#[tokio::test]
async fn connected_view_lists_the_repos() {
    let tr = Tr::new(Lang::En);
    let (h, mut b, ws) = setup().await;
    connect_with_repos(&h, ws, "writer").await;
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, &tr.t("agents-github-status-connected")));
    assert!(has(
        &page.body,
        &tr.t1("agents-github-owner-org", "owner", "acme-dev")
    ));
    assert!(
        page.body
            .contains(&format!("action=\"{}/disconnect\"", tab(ws)))
    );
    assert!(
        !page
            .body
            .contains(&format!("action=\"{}/connect\"", tab(ws)))
    );
    assert!(
        page.body
            .contains("href=\"https://github.com/acme-dev/notes-app\"")
    );
    assert!(
        page.body
            .contains("href=\"https://acme-dev.github.io/landing/\"")
    );
    assert!(has(&page.body, &tr.t("agents-github-visibility-private")));
    assert!(has(&page.body, &tr.t("agents-github-visibility-public")));
    assert!(has(&page.body, &tr.t("agents-github-pages-hint")));
    assert!(has(&page.body, &tr.t("agents-github-remove-hint")));
    assert!(
        page.body
            .contains(&format!("action=\"{}/repos/102/remove\"", tab(ws)))
    );

    // The other agent sees none of it.
    let other = b
        .get(&format!("/console/w/{ws}/agents/reader/github"))
        .await;
    assert!(has(
        &other.body,
        &tr.t("agents-github-status-not-connected")
    ));
    assert!(!other.body.contains("acme-dev"));
}

#[tokio::test]
async fn other_tenants_agents_are_not_found() {
    let (h, _b, _ws) = setup().await;
    let other = h.workspace("Other", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get("/console/workspaces").await.csrf();
    let url = format!("/console/w/{other}/agents/writer/github");
    assert_eq!(b.get(&url).await.status, StatusCode::NOT_FOUND);
    for action in ["connect", "disconnect", "repos/101/remove"] {
        let resp = b.post(&format!("{url}/{action}"), &csrf, &[]).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{action}");
    }
    assert!(fake(&h).calls().is_empty());
}

#[tokio::test]
async fn actions_need_the_csrf_token() {
    let (h, mut b, ws) = setup().await;
    b.get(&tab(ws)).await;
    for action in ["connect", "disconnect", "repos/101/remove"] {
        let resp = b
            .post_raw(&format!("{}/{action}", tab(ws)), &[], Some(ORIGIN))
            .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{action}");
    }
    assert!(fake(&h).calls().is_empty());
}

#[tokio::test]
async fn connect_enables_and_redirects_to_the_signed_link() {
    let (h, mut b, ws) = setup().await;
    assert!(!spec(&h, ws, "writer").has_connector(CONNECTOR));
    let page = b.get(&tab(ws)).await;
    let resp = b
        .post(&format!("{}/connect", tab(ws)), &page.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(
        resp.location(),
        "https://agents.example.com/github/connect?t=fake-writer"
    );
    assert_eq!(
        fake(&h).calls(),
        [format!("connect writer {OWNER} {}", tab(ws))]
    );
    assert!(spec(&h, ws, "writer").has_connector(CONNECTOR));
    assert!(!spec(&h, ws, "reader").has_connector(CONNECTOR));
}

#[tokio::test]
async fn connection_outcomes_are_shown_and_unknown_ones_ignored() {
    let tr = Tr::new(Lang::En);
    let (_h, mut b, ws) = setup().await;
    for (q, key) in [
        ("github-connected", "agents-github-result-connected"),
        ("github-cancelled", "agents-github-result-cancelled"),
        (
            "github-pending-approval",
            "agents-github-result-pending-approval",
        ),
        ("github-refused", "agents-github-result-refused"),
        ("github-error", "agents-github-result-error"),
    ] {
        let page = b.get(&format!("{}?google={q}", tab(ws))).await;
        assert!(has(&page.body, &tr.t(key)), "{q}");
    }
    for q in ["nope", "drive-cancelled", "%3Cscript%3E", ""] {
        let page = b.get(&format!("{}?google={q}", tab(ws))).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(!page.body.contains("id=\"github-result\""), "{q}");
        assert!(!page.body.contains("<script>"), "{q}");
    }
}

#[tokio::test]
async fn disconnect_keeps_the_list_and_leaves_other_agents_alone() {
    let tr = Tr::new(Lang::En);
    let (h, mut b, ws) = setup().await;
    connect_with_repos(&h, ws, "writer").await;
    connect_with_repos(&h, ws, "reader").await;
    let page = b.get(&tab(ws)).await;
    let resp = b
        .post(&format!("{}/disconnect", tab(ws)), &page.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), tab(ws));
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, &tr.t("agents-github-flash-disconnected")));
    assert!(has(&page.body, &tr.t("agents-github-status-not-connected")));
    // The list is kept; reconnecting shows it again.
    assert!(page.body.contains("acme-dev/notes-app"));
    assert!(!spec(&h, ws, "writer").has_connector(CONNECTOR));
    // The other agent is untouched.
    assert!(spec(&h, ws, "reader").has_connector(CONNECTOR));
    let reader = spec(&h, ws, "reader");
    assert!(
        fake(&h)
            .state
            .lock()
            .unwrap()
            .owner
            .contains_key(&reader.key)
    );

    let events = wait_kind(&h, SecurityEventKind::GithubDisconnected).await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].detail.agent.as_deref(),
        Some("writer"),
        "{events:?}"
    );

    // Reconnecting (the flow stores a new connection) shows the same list.
    let resp = b
        .post(&format!("{}/connect", tab(ws)), &page.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    fake(&h).state.lock().unwrap().owner.insert(
        spec(&h, ws, "writer").key,
        GithubOwnerView {
            login: "mei".into(),
            organization: false,
        },
    );
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, &tr.t("agents-github-status-connected")));
    assert!(has(
        &page.body,
        &tr.t1("agents-github-owner-user", "owner", "mei")
    ));
    assert!(page.body.contains("acme-dev/notes-app"));
    assert!(page.body.contains("acme-dev/landing"));
}

#[tokio::test]
async fn disconnect_without_a_connection_records_nothing() {
    let (h, mut b, ws) = setup().await;
    let page = b.get(&tab(ws)).await;
    let resp = b
        .post(&format!("{}/disconnect", tab(ws)), &page.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    tokio::time::sleep(StdDuration::from_millis(200)).await;
    let events = h
        .store
        .security_events()
        .query(&SecurityEventFilter::default())
        .await
        .unwrap();
    assert!(
        !events
            .iter()
            .any(|e| e.kind == SecurityEventKind::GithubDisconnected)
    );
}

#[tokio::test]
async fn removing_a_repo_only_forgets_it() {
    let tr = Tr::new(Lang::En);
    let (h, mut b, ws) = setup().await;
    connect_with_repos(&h, ws, "writer").await;
    let page = b.get(&tab(ws)).await;
    let csrf = page.csrf();
    let resp = b
        .post(&format!("{}/repos/101/remove", tab(ws)), &csrf, &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), tab(ws));
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, &tr.t("agents-github-flash-removed")));
    assert!(!page.body.contains("acme-dev/notes-app"));
    assert!(page.body.contains("acme-dev/landing"));

    // Unknown or malformed ids are 404s.
    for id in ["101", "999", "abc"] {
        let resp = b
            .post(&format!("{}/repos/{id}/remove", tab(ws)), &csrf, &[])
            .await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{id}");
    }
}

#[tokio::test]
async fn search_finds_the_github_tab() {
    let (_h, mut b, ws) = setup().await;
    b.accept_language = Some("zh-TW".into());
    let q: String = url::form_urlencoded::byte_serialize("Writer GitHub".as_bytes()).collect();
    let r = b.get(&format!("/console/w/{ws}/search.json?q={q}")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    let hit = v["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| {
            h["href"]
                .as_str()
                .unwrap_or("")
                .ends_with("/agents/writer/github")
        })
        .unwrap_or_else(|| panic!("no GitHub hit: {}", r.body))
        .clone();
    let label = hit["label"].as_str().unwrap();
    assert!(
        label.contains("GitHub") && label.contains("Writer"),
        "{hit}"
    );

    // Not configured: no hit.
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    create_agent(&mut b, ws, "Writer", "writer").await;
    let r = b.get(&format!("/console/w/{ws}/search.json?q={q}")).await;
    assert!(!r.body.contains("/agents/writer/github"), "{}", r.body);
}

/// Browsers check `form-action` on every redirect of a form submission:
/// the connect form's chain ends at GitHub's installation page (found on
/// staging: the button did nothing).
#[tokio::test]
async fn connect_form_may_redirect_to_github() {
    let (h, mut b, ws) = setup().await;
    let page = b.get(&tab(ws)).await;
    let csp = csp_directives(&page);
    assert!(
        csp["form-action"]
            .split(' ')
            .any(|o| o == "https://github.com"),
        "{csp:?}"
    );
    // Not on the landing or login page.
    for path in ["/", "/console/login"] {
        let resp = h.browser().get(path).await;
        assert!(
            !csp_directives(&resp)["form-action"].contains("github"),
            "{path}"
        );
    }
    // Nor without `[github]`.
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let page = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(!csp_directives(&page)["form-action"].contains("github"));
}
