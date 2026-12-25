//! The `github_*` tools through the core `Tool` interface, against the
//! GitHub mock, a fake sandbox and real git with local bare repositories
//! standing in for GitHub's (github-connector tasks 5.1–5.5).

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use agents_connector_github::git_sandbox::{CLONE_BODY, FETCH_BODY};
use agents_connector_github::{Github, HostGitConfig};
use agents_core::testing_tool_sandbox::{FakeToolSandbox, output};
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_core::{AgentId, AgentSpec, RunId};
use agents_store::testing::TestTenantExt;
use agents_store::{
    AgentStore, GithubConnectionInfo, GithubOwnerType, RepoVisibility, SecretString, Store,
};
use common::*;
use serde_json::{Value, json};

const ORG_INSTALLATION: i64 = 100;
const USER_INSTALLATION: i64 = 200;

struct Rig {
    mock: Mock,
    store: Store,
    tools: Vec<Arc<dyn Tool>>,
    fake: FakeToolSandbox,
    dir: tempfile::TempDir,
}

struct Called {
    out: ToolOutput,
    started: bool,
}

impl Called {
    fn ok(&self) -> Value {
        assert!(!self.out.is_error, "{}", self.out.content);
        serde_json::from_str(&self.out.content).unwrap()
    }

    fn err(&self) -> &str {
        assert!(self.out.is_error, "{}", self.out.content);
        &self.out.content
    }
}

fn spec(slug: &str) -> AgentSpec {
    let mut s = agents_core::testing::agent_spec(slug);
    s.connectors = vec!["github".into()];
    s
}

impl Rig {
    async fn new() -> Self {
        Self::with_limit(agents_connector_github::git_host::DEFAULT_MAX_BUNDLE_BYTES).await
    }

    async fn with_limit(max_bundle_bytes: usize) -> Self {
        let (mock, base) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        let remotes = dir.path().join("remotes");
        std::fs::create_dir_all(&remotes).unwrap();
        mock.state().git_root = Some(remotes.clone());
        mock.add_installation(ORG_INSTALLATION, "acme", &[]);
        mock.add_installation_of(USER_INSTALLATION, "alice", "User", APP_ID, &[]);
        let mut settings = settings(&base);
        settings.endpoints.git = url::Url::from_directory_path(&remotes).unwrap();
        let store = Store::open_in_memory().await.unwrap();
        let mut git = HostGitConfig::new(dir.path().join("host-tmp"));
        git.allowed_protocols = "file".into();
        git.max_bundle_bytes = max_bundle_bytes;
        let github = Github::new(settings, store.clone(), git).unwrap();
        let rig = Self {
            tools: github.tools(),
            mock,
            store,
            fake: FakeToolSandbox::new(),
            dir,
        };
        rig.connect("agent-a", ORG_INSTALLATION).await;
        rig
    }

    async fn agent(&self, slug: &str) -> AgentStore {
        self.store
            .test_agent_store(&AgentId::new(slug).unwrap())
            .await
    }

    async fn connect(&self, slug: &str, installation: i64) {
        let (owner, owner_type) = if installation == USER_INSTALLATION {
            ("alice", GithubOwnerType::User)
        } else {
            ("acme", GithubOwnerType::Organization)
        };
        self.connect_with(
            slug,
            installation,
            owner,
            owner_type,
            &self.mock.issue_refresh_token(),
        )
        .await;
    }

    async fn connect_with(
        &self,
        slug: &str,
        installation: i64,
        owner: &str,
        owner_type: GithubOwnerType,
        refresh_token: &str,
    ) {
        let info = GithubConnectionInfo {
            installation_id: installation,
            owner_login: owner.into(),
            owner_id: installation * 10,
            owner_type,
            github_user_id: 9,
        };
        self.agent(slug)
            .await
            .save_github_connection(&master_key(), &info, &SecretString::new(refresh_token))
            .await
            .unwrap();
    }

    async fn call_as(&self, slug: &str, tool: &str, input: Value) -> Called {
        let spec = spec(slug);
        let lazy = LazySandbox::new(
            Arc::new(self.fake.clone()),
            spec.clone(),
            RunId::new(),
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent: &spec,
            run_id: RunId::new(),
            conversation_id: None,
            sandbox: &lazy,
            max_result_bytes: 100_000,
        };
        let t = self
            .tools
            .iter()
            .find(|t| t.name() == tool)
            .expect("tool exists");
        let out = t.call(&ctx, input).await.unwrap();
        assert_no_secrets(&self.mock, &out.content);
        Called {
            out,
            started: lazy.started(),
        }
    }

    async fn call(&self, tool: &str, input: Value) -> Called {
        self.call_as("agent-a", tool, input).await
    }

    async fn create(&self, name: &str, visibility: &str) -> Value {
        self.call(
            "github_create_repo",
            json!({"name": name, "visibility": visibility}),
        )
        .await
        .ok()
    }

    fn remote_dir(&self, full_name: &str) -> PathBuf {
        self.dir
            .path()
            .join("remotes")
            .join(format!("{full_name}.git"))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A workspace repo (on the host, standing in for the sandbox's) with
    /// one commit on `main`.
    fn workspace(&self, name: &str) -> PathBuf {
        let w = self.path(name);
        std::fs::create_dir_all(&w).unwrap();
        git(&w, &["init", "--quiet", "-b", "main"]);
        std::fs::write(w.join("index.html"), "<h1>hi</h1>\n").unwrap();
        git(&w, &["add", "."]);
        git(&w, &["commit", "--quiet", "-m", "init"]);
        w
    }

    /// What the sandbox would return for the bundle script.
    fn queue_bundle(&self, ws: &Path, branch: &str) {
        let out = Command::new("git")
            .args(["bundle", "create", "-", &format!("refs/heads/{branch}")])
            .current_dir(ws)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success());
        self.fake.push_exec(Ok(output(0, &out.stdout, b"")));
    }

    async fn repo_names(&self, slug: &str) -> Vec<String> {
        self.agent(slug)
            .await
            .agent_github_repos()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.full_name)
            .collect()
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "agent")
        .env("GIT_AUTHOR_EMAIL", "agent@example.invalid")
        .env("GIT_COMMITTER_NAME", "agent")
        .env("GIT_COMMITTER_EMAIL", "agent@example.invalid")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Runs a sandbox script locally (without the `/workspace` prelude).
fn sandbox(body: &str, path: &Path, extra: &[&str], stdin: &[u8]) -> i32 {
    use std::io::Write as _;
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(format!("p=$1\n{body}"))
        .arg("sh")
        .arg(path)
        .args(extra)
        .env("HOME", path.parent().unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait().unwrap().code().unwrap_or(-1)
}

// ------------------------------------------------------------ create (5.1)

#[tokio::test]
async fn create_defaults_to_private_and_records_the_repo() {
    let rig = Rig::new().await;
    let out = rig
        .call("github_create_repo", json!({"name": "todo-app"}))
        .await
        .ok();
    assert_eq!(out["repo"], "acme/todo-app");
    assert_eq!(out["visibility"], "private");
    assert_eq!(out["url"], "https://github.com/acme/todo-app");
    assert_eq!(out["default_branch"], "main");
    let posts = rig.mock.requests_to("/orgs/acme/repos");
    assert_eq!(posts.len(), 1);
    assert_eq!(
        posts[0].json(),
        json!({"name": "todo-app", "private": true, "auto_init": false})
    );
    assert!(posts[0].auth.as_deref().unwrap().starts_with("Bearer ghu_"));
    assert!(rig.mock.repo_by_name("acme/todo-app").unwrap().1.private);
    assert_eq!(rig.repo_names("agent-a").await, ["acme/todo-app"]);
}

#[tokio::test]
async fn create_public_and_on_a_personal_account() {
    let rig = Rig::new().await;
    let out = rig.create("my-site", "public").await;
    assert_eq!(out["visibility"], "public");
    assert!(!rig.mock.repo_by_name("acme/my-site").unwrap().1.private);

    rig.connect("agent-p", USER_INSTALLATION).await;
    let out = rig
        .call_as(
            "agent-p",
            "github_create_repo",
            json!({"name": "notes", "description": "My notes"}),
        )
        .await
        .ok();
    assert_eq!(out["repo"], "alice/notes");
    let posts = rig.mock.requests_to("/user/repos");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].json()["description"], "My notes");
}

#[tokio::test]
async fn duplicate_name_is_refused_and_not_recorded() {
    let rig = Rig::new().await;
    rig.mock
        .add_repo(Some(ORG_INSTALLATION), "acme", "todo-app", true);
    let e = rig
        .call("github_create_repo", json!({"name": "Todo-App"}))
        .await;
    assert!(e.err().contains("already exists in acme"), "{}", e.err());
    assert!(rig.repo_names("agent-a").await.is_empty());
}

#[tokio::test]
async fn limit_is_checked_before_asking_github() {
    let rig = Rig::new().await;
    let agent = rig.agent("agent-a").await;
    for i in 0..20 {
        agent
            .insert_agent_github_repo(9000 + i, &format!("acme/r{i}"), RepoVisibility::Private)
            .await
            .unwrap();
    }
    let e = rig
        .call("github_create_repo", json!({"name": "one-more"}))
        .await;
    assert!(e.err().contains("20 repositories"), "{}", e.err());
    assert!(e.err().contains("\"agent-a GitHub\""));
    assert!(rig.mock.requests_to("/repos").is_empty());
}

#[tokio::test]
async fn public_repo_refused_by_policy_suggests_private() {
    let rig = Rig::new().await;
    rig.mock.state().reject_public = true;
    let e = rig.create_err("site", "public").await;
    assert!(e.contains("policy"), "{e}");
    assert!(e.contains("create a private repository instead"), "{e}");
    assert!(
        e.contains("restricted the creation of public repositories"),
        "{e}"
    );
    assert!(rig.mock.repo_by_name("acme/site").is_none());
    assert!(rig.repo_names("agent-a").await.is_empty());
}

impl Rig {
    async fn create_err(&self, name: &str, visibility: &str) -> String {
        self.call(
            "github_create_repo",
            json!({"name": name, "visibility": visibility}),
        )
        .await
        .err()
        .to_owned()
    }
}

#[tokio::test]
async fn invalid_input_sends_no_request() {
    let rig = Rig::new().await;
    for input in [
        json!({"name": "a b"}),
        json!({"name": ".."}),
        json!({"name": ""}),
        json!({"name": "x".repeat(101)}),
        json!({"name": "ok", "visibility": "internal"}),
        json!({"name": "ok", "private": true}),
        json!({"name": "ok", "description": "d".repeat(351)}),
        json!({"name": "ok", "description": "two\nlines"}),
    ] {
        let c = rig.call("github_create_repo", input.clone()).await;
        assert!(c.out.is_error, "{input}");
    }
    assert!(rig.mock.requests().is_empty());
}

// --------------------------------------------------- list / resolve (5.2)

#[tokio::test]
async fn repos_of_others_are_refused_without_a_request() {
    let rig = Rig::new().await;
    rig.mock
        .add_repo(Some(ORG_INSTALLATION), "acme", "website", false);
    for (tool, input) in [
        (
            "github_push",
            json!({"repo": "acme/website", "path": "/workspace/w"}),
        ),
        ("github_clone", json!({"repo": "acme/website"})),
        (
            "github_fetch",
            json!({"repo": "website", "path": "/workspace/w"}),
        ),
        (
            "github_pages",
            json!({"repo": "acme/website", "branch": "main"}),
        ),
        ("github_pages_status", json!({"repo": "acme/website"})),
    ] {
        let c = rig.call(tool, input).await;
        assert!(
            c.err().contains("not one of this agent's"),
            "{tool}: {}",
            c.err()
        );
        assert!(!c.started, "{tool} started the sandbox");
    }
    assert!(rig.mock.requests().is_empty());
}

#[tokio::test]
async fn agents_of_the_same_org_are_isolated() {
    let rig = Rig::new().await;
    rig.connect("agent-b", ORG_INSTALLATION).await;
    rig.create("report", "private").await;
    let list = rig
        .call_as("agent-b", "github_list_repos", json!({}))
        .await
        .ok();
    assert_eq!(list["repos"], json!([]));
    let c = rig
        .call_as("agent-b", "github_clone", json!({"repo": "acme/report"}))
        .await;
    assert!(c.err().contains("not one of this agent's"));
    let list = rig.call("github_list_repos", json!({})).await.ok();
    assert_eq!(list["repos"][0]["repo"], "acme/report");
    assert_eq!(list["repos"][0]["visibility"], "private");
}

#[tokio::test]
async fn renamed_repos_are_followed_by_id() {
    let rig = Rig::new().await;
    rig.create("todo-app", "private").await;
    let (id, _) = rig.mock.repo_by_name("acme/todo-app").unwrap();
    rig.mock.rename_repo(id, "tasks");
    let list = rig.call("github_list_repos", json!({})).await.ok();
    assert_eq!(list["repos"][0]["repo"], "acme/tasks");
    assert_eq!(rig.repo_names("agent-a").await, ["acme/tasks"]);

    // Lookups were made with a metadata-only token.
    let token_req = rig.mock.requests_to("/access_tokens");
    assert_eq!(
        token_req.last().unwrap().json(),
        json!({"permissions": {"metadata": "read"}})
    );

    // And it can still be pushed to under the new name.
    let ws = rig.workspace("ws");
    rig.queue_bundle(&ws, "main");
    let out = rig
        .call(
            "github_push",
            json!({"repo": "acme/tasks", "path": "/workspace/ws", "branch": "main"}),
        )
        .await
        .ok();
    assert_eq!(out["repo"], "acme/tasks");
    assert_eq!(
        git(&rig.remote_dir("acme/tasks"), &["rev-parse", "main"]),
        git(&ws, &["rev-parse", "HEAD"])
    );
}

#[tokio::test]
async fn unreachable_repos_stay_listed() {
    let rig = Rig::new().await;
    rig.create("todo-app", "private").await;
    rig.create("site", "public").await;
    let (todo, _) = rig.mock.repo_by_name("acme/todo-app").unwrap();
    let (site, _) = rig.mock.repo_by_name("acme/site").unwrap();

    // Out of the App's repository selection: 422 on the token.
    rig.mock.remove_from_installation(ORG_INSTALLATION, todo);
    let e = rig.call("github_clone", json!({"repo": "todo-app"})).await;
    let e = e.err();
    assert!(e.contains("acme/todo-app cannot be reached"), "{e}");
    assert!(e.contains("\"agent-a GitHub\""), "{e}");
    assert!(!e.contains("again"), "not a reconnect: {e}");
    // Deleted: 404 on the lookup (the token for a selection-wide lookup).
    rig.mock.delete_repo(site);
    let list = rig.call("github_list_repos", json!({})).await.ok();
    let repos = list["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 2);
    assert!(repos.iter().all(|r| {
        r["status"]
            .as_str()
            .unwrap_or_default()
            .starts_with("unreachable")
    }));
    assert_eq!(rig.repo_names("agent-a").await.len(), 2);

    // Back in the selection: usable again.
    rig.mock.add_to_installation(ORG_INSTALLATION, todo);
    rig.fake
        .push_exec(Ok(output(0, b"/workspace/github/acme/todo-app", b"")));
    rig.call("github_clone", json!({"repo": "todo-app"}))
        .await
        .ok();
}

#[tokio::test]
async fn uninstalled_app_asks_for_a_reconnect() {
    let rig = Rig::new().await;
    rig.create("todo-app", "private").await;
    rig.mock.uninstall(ORG_INSTALLATION);
    for (tool, input) in [
        ("github_list_repos", json!({})),
        ("github_pages_status", json!({"repo": "todo-app"})),
        ("github_create_repo", json!({"name": "x"})),
    ] {
        let c = rig.call(tool, input).await;
        let e = c.err();
        assert!(e.contains("no longer installed on acme"), "{tool}: {e}");
        assert!(e.contains("connect GitHub there again"), "{tool}: {e}");
    }
    assert_eq!(rig.repo_names("agent-a").await, ["acme/todo-app"]);
}

// ---------------------------------------------- push / clone / fetch (5.3)

#[tokio::test]
async fn first_push_and_its_sandbox_request() {
    let rig = Rig::new().await;
    rig.create("todo-app", "private").await;
    let ws = rig.workspace("ws");
    rig.queue_bundle(&ws, "main");
    let out = rig
        .call(
            "github_push",
            json!({"repo": "acme/todo-app", "path": "/workspace/todo-app", "branch": "main"}),
        )
        .await
        .ok();
    let sha = git(&ws, &["rev-parse", "HEAD"]);
    assert_eq!(out["commit"], sha);
    assert_eq!(out["branch"], "main");
    assert_eq!(out["url"], "https://github.com/acme/todo-app/tree/main");
    assert_eq!(
        git(&rig.remote_dir("acme/todo-app"), &["rev-parse", "main"]),
        sha
    );
    let execs = rig.fake.execs();
    assert_eq!(execs.len(), 1);
    assert_eq!(
        &execs[0].request.argv[3..],
        ["sh", "/workspace/todo-app", "main"]
    );
    let req = format!("{:?}", execs[0].request);
    assert_no_secrets(&rig.mock, &req);
    // A repo-narrowed, contents-write token was used.
    assert!(
        rig.mock
            .requests_to("/access_tokens")
            .iter()
            .any(|r| r.json()
                == json!({"permissions": {"contents": "write"},
                  "repository_ids": [rig.mock.repo_by_name("acme/todo-app").unwrap().0]}))
    );
}

#[tokio::test]
async fn rejected_push_explains_and_force_overwrites() {
    let rig = Rig::new().await;
    rig.create("todo-app", "private").await;
    let remote = rig.remote_dir("acme/todo-app");
    let ws = rig.workspace("ws");
    rig.queue_bundle(&ws, "main");
    let push = json!({"repo": "todo-app", "path": "/workspace/ws", "branch": "main"});
    rig.call("github_push", push.clone()).await.ok();

    // Someone else pushes, the workspace diverges.
    let other = rig.path("other");
    git(
        rig.dir.path(),
        &["clone", "--quiet", remote.to_str().unwrap(), "other"],
    );
    std::fs::write(other.join("b.txt"), "b").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "--quiet", "-m", "other"]);
    git(&other, &["push", "--quiet", "origin", "main"]);
    let remote_head = git(&remote, &["rev-parse", "main"]);
    std::fs::write(ws.join("c.txt"), "c").unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "--quiet", "-m", "mine"]);

    rig.queue_bundle(&ws, "main");
    let c = rig.call("github_push", push.clone()).await;
    assert!(c.err().contains("was rejected"), "{}", c.err());
    assert!(c.err().contains("github_fetch") && c.err().contains("force"));
    assert_eq!(git(&remote, &["rev-parse", "main"]), remote_head);

    rig.queue_bundle(&ws, "main");
    let mut forced = push;
    forced["force"] = json!(true);
    let out = rig.call("github_push", forced).await.ok();
    assert_eq!(out["forced"], true);
    assert_eq!(
        git(&remote, &["rev-parse", "main"]),
        git(&ws, &["rev-parse", "HEAD"])
    );
}

#[tokio::test]
async fn bad_paths_and_branches_push_nothing() {
    let rig = Rig::new().await;
    rig.create("todo-app", "private").await;
    rig.mock.clear_requests();
    for input in [
        json!({"repo": "todo-app", "path": "/etc"}),
        json!({"repo": "todo-app", "path": "relative/dir"}),
        json!({"repo": "todo-app", "path": "/workspace/ws", "branch": "--all"}),
    ] {
        let c = rig.call("github_push", input.clone()).await;
        assert!(c.out.is_error, "{input}");
        assert!(!c.started, "{input}");
    }
    assert!(rig.mock.requests().is_empty());
    // A symlink out of /workspace is caught by the sandbox script.
    rig.fake.push_exec(Ok(output(
        agents_core::workspace_file::EXIT_OUTSIDE,
        b"",
        b"/etc",
    )));
    let c = rig
        .call(
            "github_push",
            json!({"repo": "todo-app", "path": "/workspace/link", "branch": "main"}),
        )
        .await;
    assert!(c.err().contains("/workspace"), "{}", c.err());
    assert_eq!(git(&rig.remote_dir("acme/todo-app"), &["for-each-ref"]), "");
}

#[tokio::test]
async fn oversized_push_is_refused() {
    let rig = Rig::with_limit(1024 * 1024).await;
    rig.create("todo-app", "private").await;
    let mut out = output(0, &[0; 1024 * 1024 + 1], b"");
    out.truncated = true;
    rig.fake.push_exec(Ok(out));
    let c = rig
        .call(
            "github_push",
            json!({"repo": "todo-app", "path": "/workspace/ws", "branch": "main"}),
        )
        .await;
    assert!(c.err().contains("1 MB transfer limit"), "{}", c.err());
    assert!(rig.fake.execs()[0].request.max_output_bytes == 1024 * 1024 + 1);
    assert_eq!(git(&rig.remote_dir("acme/todo-app"), &["for-each-ref"]), "");
}

#[tokio::test]
async fn clone_to_the_default_path_with_a_clean_origin() {
    let rig = Rig::new().await;
    rig.create("todo-app", "private").await;
    let ws = rig.workspace("ws");
    // Without `branch`, the sandbox names the checked-out one first.
    rig.fake.push_exec(Ok(output(0, b"main\n", b"")));
    rig.queue_bundle(&ws, "main");
    rig.call(
        "github_push",
        json!({"repo": "todo-app", "path": "/workspace/ws"}),
    )
    .await
    .ok();

    let before = rig.fake.execs().len();
    rig.fake
        .push_exec(Ok(output(0, b"/workspace/github/acme/todo-app", b"")));
    let out = rig
        .call("github_clone", json!({"repo": "acme/todo-app"}))
        .await
        .ok();
    assert_eq!(out["path"], "/workspace/github/acme/todo-app");
    assert_eq!(out["branch"], "main");
    let origin = format!(
        "{}acme/todo-app.git",
        url::Url::from_directory_path(rig.path("remotes")).unwrap()
    );
    assert_eq!(out["origin"], origin);
    let execs = rig.fake.execs();
    let req = &execs[before].request;
    assert_eq!(
        &req.argv[3..],
        ["sh", "/workspace/github/acme/todo-app", origin.as_str()]
    );
    // Unpack what the sandbox received, as the sandbox would.
    let target = rig.path("sandbox/github/acme/todo-app");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    assert_eq!(
        sandbox(
            CLONE_BODY,
            &target,
            &[&origin],
            req.stdin.as_deref().unwrap()
        ),
        0
    );
    assert!(target.join("index.html").exists());
    assert_eq!(git(&target, &["remote", "get-url", "origin"]), origin);
    assert_eq!(
        git(&target, &["rev-parse", "HEAD"]),
        git(&ws, &["rev-parse", "HEAD"])
    );
}

#[tokio::test]
async fn clone_of_an_empty_repo() {
    let rig = Rig::new().await;
    rig.create("new", "private").await;
    rig.fake.push_exec(Ok(output(0, b"/workspace/new", b"")));
    let out = rig
        .call(
            "github_clone",
            json!({"repo": "new", "path": "/workspace/new"}),
        )
        .await
        .ok();
    assert!(out["note"].as_str().unwrap().contains("empty"));
    assert_eq!(rig.fake.execs()[0].request.stdin.as_deref(), Some(&b""[..]));
}

#[tokio::test]
async fn fetch_updates_remote_tracking_refs_only() {
    let rig = Rig::new().await;
    rig.create("todo-app", "private").await;
    let remote = rig.remote_dir("acme/todo-app");
    let ws = rig.workspace("ws");
    rig.queue_bundle(&ws, "main");
    rig.call(
        "github_push",
        json!({"repo": "todo-app", "path": "/workspace/ws", "branch": "main"}),
    )
    .await
    .ok();
    let other = rig.path("other");
    git(
        rig.dir.path(),
        &["clone", "--quiet", remote.to_str().unwrap(), "other"],
    );
    std::fs::write(other.join("new.txt"), "n").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "--quiet", "-m", "new"]);
    git(&other, &["push", "--quiet", "origin", "main"]);

    let before = rig.fake.execs().len();
    rig.fake.push_exec(Ok(output(0, b"", b"")));
    let out = rig
        .call(
            "github_fetch",
            json!({"repo": "todo-app", "path": "/workspace/ws"}),
        )
        .await
        .ok();
    assert_eq!(out["updated"], "refs/remotes/origin/*");
    let req = &rig.fake.execs()[before].request;
    assert_eq!(&req.argv[3..], ["sh", "/workspace/ws"]);
    let head = git(&ws, &["rev-parse", "HEAD"]);
    assert_eq!(
        sandbox(FETCH_BODY, &ws, &[], req.stdin.as_deref().unwrap()),
        0
    );
    assert_eq!(
        git(&ws, &["rev-parse", "refs/remotes/origin/main"]),
        git(&remote, &["rev-parse", "main"])
    );
    assert_eq!(git(&ws, &["rev-parse", "HEAD"]), head);
    assert!(!ws.join("new.txt").exists());
}

// ------------------------------------------------------------- pages (5.4)

#[tokio::test]
async fn pages_on_a_public_repo_then_update_and_status() {
    let rig = Rig::new().await;
    rig.create("my-site", "public").await;
    let out = rig
        .call("github_pages", json!({"repo": "my-site", "branch": "main"}))
        .await
        .ok();
    assert_eq!(out["url"], "https://acme.github.io/my-site/");
    assert_eq!(out["action"], "enabled");
    assert!(out["note"].as_str().unwrap().contains("public"));
    let posts: Vec<_> = rig
        .mock
        .requests_to("/pages")
        .into_iter()
        .filter(|r| r.method == "POST")
        .collect();
    assert_eq!(
        posts[0].json(),
        json!({"build_type": "legacy", "source": {"branch": "main", "path": "/"}})
    );
    let list = rig.call("github_list_repos", json!({})).await.ok();
    assert_eq!(
        list["repos"][0]["pages_url"],
        "https://acme.github.io/my-site/"
    );

    let out = rig
        .call(
            "github_pages",
            json!({"repo": "acme/my-site", "branch": "main", "folder": "/docs"}),
        )
        .await
        .ok();
    assert_eq!(out["action"], "source updated");
    assert_eq!(out["url"], "https://acme.github.io/my-site/");
    let (id, r) = rig.mock.repo_by_name("acme/my-site").unwrap();
    assert_eq!(r.pages.unwrap().path, "/docs");

    let status = rig
        .call("github_pages_status", json!({"repo": "my-site"}))
        .await
        .ok();
    assert_eq!(status["status"], "queued");
    rig.mock
        .state()
        .repos
        .get_mut(&id)
        .unwrap()
        .pages
        .as_mut()
        .unwrap()
        .status = Some("built".into());
    let status = rig
        .call("github_pages_status", json!({"repo": "my-site"}))
        .await
        .ok();
    assert_eq!(status["status"], "published");
    assert_eq!(
        status["source"],
        json!({"branch": "main", "folder": "/docs"})
    );
}

#[tokio::test]
async fn pages_on_a_free_plan_private_repo_suggests_public() {
    let rig = Rig::new().await;
    rig.create("todo-app", "private").await;
    let c = rig
        .call(
            "github_pages",
            json!({"repo": "todo-app", "branch": "main"}),
        )
        .await;
    let e = c.err();
    assert!(e.contains("plan"), "{e}");
    assert!(e.contains("public repository"), "{e}");
    let status = rig
        .call("github_pages_status", json!({"repo": "todo-app"}))
        .await
        .ok();
    assert_eq!(status["enabled"], false);
}

// ------------------------------------------------- authorization (5.5)

#[tokio::test]
async fn not_connected_points_to_the_console_without_urls() {
    let rig = Rig::new().await;
    rig.agent("agent-c").await;
    let c = rig.call_as("agent-c", "github_list_repos", json!({})).await;
    let e = c.err();
    assert!(e.contains("not connected"), "{e}");
    assert!(e.contains("\"agent-c GitHub\""), "{e}");
    assert!(
        !e.contains("http") && !e.contains("://") && !e.contains(" /"),
        "{e}"
    );
}

#[tokio::test]
async fn revoked_authorization_asks_for_a_reconnect() {
    let rig = Rig::new().await;
    rig.connect_with(
        "agent-r",
        ORG_INSTALLATION,
        "acme",
        GithubOwnerType::Organization,
        "ghr_REVOKED0000",
    )
    .await;
    for (tool, input) in [
        ("github_create_repo", json!({"name": "x"})),
        ("github_list_repos", json!({})),
    ] {
        let c = rig.call_as("agent-r", tool, input).await;
        let e = c.err();
        assert!(e.contains("revoked or has expired"), "{tool}: {e}");
        assert!(e.contains("connect GitHub there again"), "{tool}: {e}");
        assert!(!e.contains("://"), "{e}");
    }
    assert!(rig.mock.requests_to("/repos").is_empty());
}

#[tokio::test]
async fn a_rejected_user_token_is_refreshed_once() {
    let rig = Rig::new().await;
    rig.create("one", "private").await;
    // GitHub stops accepting the cached access token (e.g. revoked while
    // the refresh token still works): one refresh, then success.
    rig.mock.state().issued.retain(|t| !t.starts_with("ghu_"));
    rig.create("two", "private").await;
    assert_eq!(rig.mock.requests_to("/orgs/acme/repos").len(), 3);
}

#[tokio::test]
async fn tools_are_disabled_without_the_connector() {
    let rig = Rig::new().await;
    let mut spec = spec("agent-a");
    spec.connectors.clear();
    let lazy = LazySandbox::new(
        Arc::new(rig.fake.clone()),
        spec.clone(),
        RunId::new(),
        DEFAULT_TOOL_EXEC_TIMEOUT,
    );
    let ctx = ToolContext {
        agent: &spec,
        run_id: RunId::new(),
        conversation_id: None,
        sandbox: &lazy,
        max_result_bytes: 100_000,
    };
    let t = rig
        .tools
        .iter()
        .find(|t| t.name() == "github_list_repos")
        .unwrap();
    let out = t.call(&ctx, json!({})).await.unwrap();
    assert!(out.is_error && out.content.contains("not enabled"));
    assert!(rig.mock.requests().is_empty());
}
