//! github-connector task 6.2: the runner offers the `github_*` tools only
//! to agents with the `github` connector on a platform with `[github]`,
//! and they report the "GitHub" progress category.

use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::testing::FakeProvider;
use agents_agent_loop::{AgentLoop, LoopLimits, Pricing};
use agents_connector_github::{AppKey, Github, GithubEndpoints, GithubSettings, HostGitConfig};
use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{Tool, ToolCategory};
use agents_core::{AgentId, ResourceLimits};
use agents_store::{AgentDefinition, MasterKey, SecretString, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agentsd::runner::{AgentRunner, RunKind, RunnerDeps};
use tokio::sync::watch;

const PEM: &str = include_str!("../../connector-github/tests/fixtures/test-app-key.pem");

fn github(store: Store, dir: &std::path::Path) -> Github {
    let settings = GithubSettings {
        public_url: url::Url::parse("https://agents.example.com").unwrap(),
        app_id: 1,
        client_id: "Iv23liCLIENT".into(),
        slug: "agents-test".into(),
        client_secret: SecretString::new("SECRET-client"),
        app_key: AppKey::from_pem(PEM).unwrap(),
        master_key: MasterKey::from_bytes(&[7u8; 32]).unwrap(),
        endpoints: GithubEndpoints::under(&url::Url::parse("http://127.0.0.1:9/").unwrap()),
        http_timeout: Duration::from_secs(2),
        link_signing_key: SecretString::new("SECRET-link"),
        link_ttl: GithubSettings::DEFAULT_LINK_TTL,
    };
    Github::new(settings, store, HostGitConfig::new(dir.join("tmp"))).unwrap()
}

fn def(slug: &str, connectors: &[&str]) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: "claude-opus-5-5".into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: String::new(),
        connectors: connectors.iter().map(|c| (*c).to_owned()).collect(),
        resources: None,
        disabled: false,
    }
}

async fn runner(
    store: &Store,
    directory: Arc<AgentDirectory>,
    github_tools: Option<Vec<Arc<dyn Tool>>>,
) -> Arc<AgentRunner> {
    let (_tx, shutdown) = watch::channel(false);
    AgentRunner::new(RunnerDeps {
        agent_loop: AgentLoop::new(
            Arc::new(FakeProvider::new()),
            store.clone(),
            Pricing::new(vec![]),
            LoopLimits::default(),
        ),
        store: store.clone(),
        directory,
        quota: Arc::new(QuotaTracker::new(store.clone(), 50_000_000)),
        limiter: Arc::new(RunLimiter::new(store.clone(), 4, 4)),
        sandbox: Arc::new(FakeToolSandbox::new()),
        gdrive_tools: None,
        gcal_tools: None,
        github_tools,
        image_generation: None,
        sandbox_tools: agents_agent_loop::tools::sandbox_tools(),
        shutdown,
    })
}

fn github_names(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    tools
        .iter()
        .filter(|t| t.name().starts_with("github_"))
        .map(|t| t.name().to_owned())
        .collect()
}

#[tokio::test]
async fn github_tools_only_with_the_connector_and_the_platform_setting() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("agents.db")).await.unwrap();
    let t = store.operator().create_tenant("A", "oa").await.unwrap().id;
    let directory = Arc::new(
        AgentDirectory::load(
            store.clone(),
            DirectoryConfig {
                data_dir: dir.path().to_path_buf(),
                default_resources: ResourceLimits::default(),
            },
        )
        .await
        .unwrap(),
    );
    directory
        .create(t, def("coder", &["github"]))
        .await
        .unwrap();
    directory.create(t, def("writer", &[])).await.unwrap();
    let coder = directory
        .by_slug(t, &AgentId::new("coder").unwrap())
        .unwrap();
    let writer = directory
        .by_slug(t, &AgentId::new("writer").unwrap())
        .unwrap();

    let gh = github(store.clone(), dir.path());
    let with = runner(&store, directory.clone(), Some(gh.tools())).await;
    let tools = with.tools_for(&coder, &RunKind::Scheduled).await;
    assert_eq!(
        github_names(&tools),
        [
            "github_create_repo",
            "github_list_repos",
            "github_push",
            "github_clone",
            "github_fetch",
            "github_pages",
            "github_pages_status",
        ]
    );
    for t in tools.iter().filter(|t| t.name().starts_with("github_")) {
        assert_eq!(t.category(), ToolCategory::Github, "{}", t.name());
    }
    assert!(github_names(&with.tools_for(&writer, &RunKind::Scheduled).await).is_empty());

    // No `[github]`: no tools even for an agent with the connector.
    let without = runner(&store, directory, None).await;
    assert!(github_names(&without.tools_for(&coder, &RunKind::Scheduled).await).is_empty());
}

/// github-connector 7.2: the console's [`GithubConsole`] over the real
/// store — connect enables the connector and returns the signed link,
/// disconnect deletes the authorization and disables the connector but
/// keeps the repo list, removing a repo only forgets it; other agents are
/// untouched.
#[tokio::test]
async fn console_github_acts_on_one_agent_only() {
    use agents_store::{GithubConnectionInfo, GithubOwnerType, RepoVisibility};
    use agents_web::console::GithubConsole;
    use agentsd::github_console::ConsoleGithub;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("agents.db")).await.unwrap();
    let t = store.operator().create_tenant("A", "oa").await.unwrap().id;
    let directory = Arc::new(
        AgentDirectory::load(
            store.clone(),
            DirectoryConfig {
                data_dir: dir.path().to_path_buf(),
                default_resources: ResourceLimits::default(),
            },
        )
        .await
        .unwrap(),
    );
    directory.create(t, def("coder", &[])).await.unwrap();
    directory
        .create(t, def("other", &["github"]))
        .await
        .unwrap();
    let by = |slug: &str| directory.by_slug(t, &AgentId::new(slug).unwrap()).unwrap();
    let master = MasterKey::from_bytes(&[7u8; 32]).unwrap();
    let console = ConsoleGithub::new(
        github(store.clone(), dir.path()),
        store.clone(),
        directory.clone(),
    );

    // Not connected yet.
    let state = console.state(&by("coder")).await.unwrap();
    assert!(!state.enabled && state.owner.is_none() && state.repos.is_empty());

    // Connect: enabled, the link is the connector's signed link.
    let link = console
        .connect(&by("coder"), "person-1", "/console/w/x/agents/coder/github")
        .await
        .unwrap();
    assert!(
        link.starts_with("https://agents.example.com/github/connect?"),
        "{link}"
    );
    assert!(by("coder").has_connector("github"));
    // Not a console path: refused.
    assert!(
        console
            .connect(&by("coder"), "person-1", "https://evil.example/")
            .await
            .is_err()
    );

    // As if the flow finished and the agent created two repos.
    for slug in ["coder", "other"] {
        let a = store.tenant(t).agent(by(slug).key).await.unwrap();
        a.save_github_connection(
            &master,
            &GithubConnectionInfo {
                installation_id: 42,
                owner_login: "acme-dev".into(),
                owner_id: 9,
                owner_type: GithubOwnerType::Organization,
                github_user_id: 5,
            },
            &SecretString::new("ghr_refresh"),
        )
        .await
        .unwrap();
        a.insert_agent_github_repo(101, "acme-dev/notes", RepoVisibility::Private)
            .await
            .unwrap();
        a.insert_agent_github_repo(102, "acme-dev/site", RepoVisibility::Public)
            .await
            .unwrap();
    }
    let state = console.state(&by("coder")).await.unwrap();
    assert!(state.enabled);
    let owner = state.owner.unwrap();
    assert_eq!(owner.login, "acme-dev");
    assert!(owner.organization);
    assert_eq!(
        state
            .repos
            .iter()
            .map(|r| (r.repo_id, r.full_name.as_str(), r.private))
            .collect::<Vec<_>>(),
        [(101, "acme-dev/notes", true), (102, "acme-dev/site", false)]
    );

    // Remove one repo: only from this agent's list.
    assert!(console.remove_repo(&by("coder"), 101).await.unwrap());
    assert!(!console.remove_repo(&by("coder"), 101).await.unwrap());
    assert_eq!(console.state(&by("coder")).await.unwrap().repos.len(), 1);
    assert_eq!(console.state(&by("other")).await.unwrap().repos.len(), 2);

    // Disconnect: authorization gone, connector off, list kept.
    assert!(console.disconnect(&by("coder")).await.unwrap());
    let state = console.state(&by("coder")).await.unwrap();
    assert!(!state.enabled && state.owner.is_none());
    assert_eq!(state.repos.len(), 1);
    assert!(!console.disconnect(&by("coder")).await.unwrap());
    // The other agent is untouched.
    let other = console.state(&by("other")).await.unwrap();
    assert!(other.enabled && other.owner.is_some());
}
