//! What the `github_*` tools do (github-connector D4, D6): every operation
//! is scoped to the calling agent's own store and its own list of repos.
//!
//! * The user token is obtained first on every call, so a revoked or
//!   expired authorization makes every tool ask for a reconnect (D3).
//! * A repo is only ever looked up in the agent's list; anything else is
//!   refused without a GitHub request.
//! * Every repo operation mints an installation token narrowed to that one
//!   repo and to the operation's permissions.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agents_core::connector::{GithubSetting, github_setting_hint};
use agents_core::tool::{ToolContext, ToolFatal};
use agents_core::workspace_file::check_path;
use agents_core::{AgentKey, AgentSpec, TenantId};
use agents_store::{
    AgentGithubRepo, AgentStore, GithubConnectionInfo, GithubOwnerType, GithubRepoInsert,
    MAX_AGENT_GITHUB_REPOS, RepoVisibility, SecretString, Store, StoreError,
};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{ApiResponse, Http};
use crate::git_host::{GitError, HostGit, Remote};
use crate::git_sandbox::{bundle_branch, check_branch, clone_bundle, fetch_bundle};
use crate::installation::{
    InstallationError, InstallationTokens, TokenPurpose, installation_exists,
};
use crate::settings::{CONNECTOR_ID, GithubSettings};
use crate::user::{StoredConnections, UserToken, UserTokenError, UserTokens};

/// Why a tool call failed. Rendered with the agent's name, so the console
/// hint can name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The agent has no GitHub connection.
    NotConnected,
    /// The authorization was revoked or expired, or the App uninstalled.
    Reconnect(String),
    /// A repo of the agent's list GitHub does not let the platform reach.
    Inaccessible(String),
    /// Anything else the model can act on.
    Message(String),
}

impl Failure {
    pub(crate) fn render(&self, agent: &AgentSpec) -> String {
        let name = agent_name(agent);
        match self {
            Self::NotConnected => format!(
                "GitHub is not connected for this agent; {}",
                github_setting_hint(name, GithubSetting::Connect)
            ),
            Self::Reconnect(why) => format!(
                "{why}; {}",
                github_setting_hint(name, GithubSetting::Reconnect)
            ),
            Self::Inaccessible(repo) => format!(
                "the repository {repo} cannot be reached: it may have been deleted at GitHub, or \
                 it is no longer in the repositories the GitHub App may access. Ask a member of \
                 this workspace to check the App's repository access at GitHub, or to remove \
                 the repository from this agent's list in the web console (search for \
                 \"{name} GitHub\"; Ctrl+K or ⌘K opens the search)"
            ),
            Self::Message(m) => m.clone(),
        }
    }
}

fn agent_name(agent: &AgentSpec) -> &str {
    if agent.name.trim().is_empty() {
        agent.id.as_str()
    } else {
        agent.name.as_str()
    }
}

type Outcome<T> = Result<T, Failure>;

type CreateLock = Arc<tokio::sync::Mutex<()>>;

fn msg(m: impl Into<String>) -> Failure {
    Failure::Message(m.into())
}

fn store_failure(e: StoreError) -> Failure {
    tracing::error!(error = %e, "GitHub connector store error");
    msg("the platform could not read this agent's GitHub settings; try again later")
}

/// Arguments of `github_create_repo`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateArgs {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub visibility: Option<Visibility>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Visibility {
    Private,
    Public,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NoArgs {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PushArgs {
    pub repo: String,
    pub path: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloneArgs {
    pub repo: String,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FetchArgs {
    pub repo: String,
    pub path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PagesArgs {
    pub repo: String,
    pub branch: String,
    #[serde(default = "root_folder")]
    pub folder: String,
}

fn root_folder() -> String {
    "/".into()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RepoArgs {
    pub repo: String,
}

pub(crate) fn parse<T: serde::de::DeserializeOwned>(input: Value) -> Outcome<T> {
    serde_json::from_value(input).map_err(|e| msg(format!("invalid arguments: {e}")))
}

/// GitHub's repository name rules (github-connector spec "建立 repo").
pub(crate) fn check_repo_name(name: &str) -> Result<(), String> {
    let ok = (1..=100).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && name != "."
        && name != "..";
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid repository name {name:?}: use 1 to 100 letters, digits, '-', '_' or '.' \
             (not \".\" or \"..\")"
        ))
    }
}

/// Longest repository description accepted.
pub(crate) const MAX_DESCRIPTION_CHARS: usize = 350;

/// A `owner/name` as GitHub returns it; anything else is not used in
/// paths or URLs.
fn safe_full_name(full_name: &str) -> bool {
    let Some((owner, name)) = full_name.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && owner.len() <= 100
        && owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && check_repo_name(name).is_ok()
}

/// The current state of a repo of the agent's list, read from GitHub.
#[derive(Debug, Clone)]
struct RepoInfo {
    full_name: String,
    html_url: String,
    default_branch: Option<String>,
    visibility: RepoVisibility,
}

impl RepoInfo {
    fn from_json(body: &Value) -> Option<Self> {
        let full_name = body.get("full_name")?.as_str()?.to_owned();
        if !safe_full_name(&full_name) {
            return None;
        }
        let private = body.get("private").and_then(Value::as_bool).unwrap_or(true);
        Some(Self {
            html_url: body
                .get("html_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            default_branch: body
                .get("default_branch")
                .and_then(Value::as_str)
                .filter(|b| check_branch(b).is_ok())
                .map(str::to_owned),
            visibility: if private {
                RepoVisibility::Private
            } else {
                RepoVisibility::Public
            },
            full_name,
        })
    }
}

/// A repo of the agent's list, resolved at GitHub, with a token for one
/// purpose.
struct Resolved {
    agent: AgentStore,
    repo_id: i64,
    info: RepoInfo,
    token: SecretString,
}

pub(crate) struct Service {
    pub(crate) settings: GithubSettings,
    pub(crate) store: Store,
    pub(crate) http: Http,
    pub(crate) user_tokens: UserTokens,
    pub(crate) installation_tokens: InstallationTokens,
    pub(crate) git: HostGit,
    /// Serializes repo creation per agent, so the limit holds at GitHub too.
    create_locks: Mutex<HashMap<(TenantId, AgentKey), CreateLock>>,
    /// Connect flows waiting for GitHub's callback.
    pub(crate) pending: crate::web::PendingConnects,
    /// Where connections are recorded; unset records nothing.
    pub(crate) security_log: std::sync::OnceLock<agents_store::SecurityLog>,
}

impl Service {
    pub(crate) fn new(settings: GithubSettings, store: Store, http: Http, git: HostGit) -> Self {
        Self {
            settings,
            store,
            http,
            user_tokens: UserTokens::default(),
            installation_tokens: InstallationTokens::default(),
            git,
            create_locks: Mutex::default(),
            pending: Default::default(),
            security_log: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn security_event(&self, event: agents_store::NewSecurityEvent) {
        if let Some(log) = self.security_log.get() {
            log.record(event);
        }
    }

    // ------------------------------------------------------------ plumbing

    /// The agent's own store. Local checks only.
    async fn agent(&self, spec: &AgentSpec) -> Outcome<AgentStore> {
        if !spec.has_connector(CONNECTOR_ID) {
            return Err(msg("GitHub is not enabled for this agent"));
        }
        match self.store.tenant(spec.tenant_id).agent(spec.key).await {
            Ok(a) => Ok(a),
            Err(StoreError::NotFound(_)) => Err(msg("this agent no longer exists")),
            Err(e) => Err(store_failure(e)),
        }
    }

    /// A valid user token (refreshed if needed), proving the authorization
    /// still holds.
    async fn user_token(&self, agent: &AgentStore) -> Outcome<UserToken> {
        let store = StoredConnections {
            master_key: &self.settings.master_key,
        };
        self.user_tokens
            .access_token(agent, &self.http, &self.settings, &store)
            .await
            .map_err(|e| match e {
                UserTokenError::NotConnected => Failure::NotConnected,
                UserTokenError::Reauthorize => Failure::Reconnect(e.to_string()),
                UserTokenError::Other(m) => msg(m),
            })
    }

    async fn installation_token(
        &self,
        conn: &GithubConnectionInfo,
        repo: Option<(i64, &str)>,
        purpose: TokenPurpose,
    ) -> Outcome<SecretString> {
        let id = conn.installation_id;
        match self
            .installation_tokens
            .token(
                &self.http,
                &self.settings,
                id,
                repo.map(|(r, _)| r),
                purpose,
            )
            .await
        {
            Ok(t) => Ok(t),
            Err(InstallationError::Gone) => {
                self.installation_tokens.forget_installation(id);
                Err(self.uninstalled(conn))
            }
            Err(InstallationError::RepoInaccessible) => {
                let name = repo.map(|(_, n)| n).unwrap_or_default();
                self.inaccessible(conn, name).await
            }
            Err(InstallationError::Other(m)) => Err(msg(m)),
        }
    }

    fn uninstalled(&self, conn: &GithubConnectionInfo) -> Failure {
        Failure::Reconnect(format!(
            "the GitHub App is no longer installed on {}",
            conn.owner_login
        ))
    }

    /// GitHub would not let us reach `repo`: the App was uninstalled
    /// (reconnect), or the repo was deleted or left the App's repository
    /// access (kept in the list; GitHub does not tell which).
    async fn inaccessible<T>(&self, conn: &GithubConnectionInfo, repo: &str) -> Outcome<T> {
        match installation_exists(&self.http, &self.settings, conn.installation_id).await {
            Ok(true) => Err(Failure::Inaccessible(repo.to_owned())),
            Ok(false) => {
                self.installation_tokens
                    .forget_installation(conn.installation_id);
                Err(self.uninstalled(conn))
            }
            Err(m) => Err(msg(m)),
        }
    }

    async fn api(
        &self,
        method: Method,
        path: &str,
        token: &SecretString,
        body: Option<&Value>,
    ) -> Outcome<ApiResponse> {
        let url = self.settings.endpoints.api_url(path);
        self.http
            .rest(method, url, token.expose(), body)
            .await
            .map_err(msg)
    }

    /// The repo the model named, from the agent's list only.
    fn find<'a>(
        repos: &'a [AgentGithubRepo],
        conn: &GithubConnectionInfo,
        wanted: &str,
    ) -> Outcome<&'a AgentGithubRepo> {
        let wanted = wanted.trim().trim_end_matches(".git");
        let found: Vec<&AgentGithubRepo> = if wanted.contains('/') {
            repos
                .iter()
                .filter(|r| r.full_name.eq_ignore_ascii_case(wanted))
                .collect()
        } else {
            let own = format!("{}/{wanted}", conn.owner_login);
            match repos
                .iter()
                .find(|r| r.full_name.eq_ignore_ascii_case(&own))
            {
                Some(r) => vec![r],
                None => repos
                    .iter()
                    .filter(|r| {
                        r.full_name
                            .split_once('/')
                            .is_some_and(|(_, n)| n.eq_ignore_ascii_case(wanted))
                    })
                    .collect(),
            }
        };
        match found.as_slice() {
            [one] => Ok(one),
            [] => Err(msg(format!(
                "{wanted:?} is not one of this agent's GitHub repositories; the GitHub tools only \
                 work with repositories this agent created (see github_list_repos)"
            ))),
            _ => Err(msg(format!(
                "{wanted:?} matches more than one of this agent's repositories; use owner/name"
            ))),
        }
    }

    /// Look up the repo the model named in the agent's list, read its
    /// current name at GitHub (renames and transfers are followed by id),
    /// and mint a token for `purpose`.
    async fn resolve(
        &self,
        spec: &AgentSpec,
        wanted: &str,
        purpose: TokenPurpose,
    ) -> Outcome<Resolved> {
        let agent = self.agent(spec).await?;
        let Some(conn) = agent
            .github_connection_info()
            .await
            .map_err(store_failure)?
        else {
            return Err(Failure::NotConnected);
        };
        let repos = agent.agent_github_repos().await.map_err(store_failure)?;
        let recorded = Self::find(&repos, &conn, wanted)?.clone();
        self.user_token(&agent).await?;
        let target = (recorded.repo_id, recorded.full_name.as_str());
        let meta = self
            .installation_token(&conn, Some(target), TokenPurpose::Metadata)
            .await?;
        let resp = self
            .api(
                Method::GET,
                &format!("repositories/{}", recorded.repo_id),
                &meta,
                None,
            )
            .await?;
        let info = match resp.status {
            200 => RepoInfo::from_json(&resp.body)
                .ok_or_else(|| msg("GitHub returned an unexpected repository description"))?,
            404 => return self.inaccessible(&conn, &recorded.full_name).await,
            s => {
                return Err(msg(format!(
                    "GitHub could not look up {} (HTTP {s})",
                    recorded.full_name
                )));
            }
        };
        if info.full_name != recorded.full_name || info.visibility != recorded.visibility {
            agent
                .update_agent_github_repo(recorded.repo_id, &info.full_name, info.visibility)
                .await
                .map_err(store_failure)?;
        }
        let token = if purpose == TokenPurpose::Metadata {
            meta
        } else {
            self.installation_token(&conn, Some(target), purpose)
                .await?
        };
        Ok(Resolved {
            agent,
            repo_id: recorded.repo_id,
            info,
            token,
        })
    }

    fn remote<'a>(&'a self, url: &'a str, token: &'a SecretString) -> Remote<'a> {
        Remote {
            url,
            auth_scope: self.settings.endpoints.git.as_str(),
            token: Some(token),
        }
    }

    fn create_lock(&self, agent: &AgentStore) -> CreateLock {
        self.create_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((agent.tenant_id(), agent.key()))
            .or_default()
            .clone()
    }

    // --------------------------------------------------------------- tools

    pub(crate) async fn create_repo(&self, spec: &AgentSpec, args: CreateArgs) -> Outcome<Value> {
        check_repo_name(&args.name).map_err(msg)?;
        let description = args.description.unwrap_or_default();
        if description.chars().count() > MAX_DESCRIPTION_CHARS
            || description.chars().any(char::is_control)
        {
            return Err(msg(format!(
                "invalid description: use at most {MAX_DESCRIPTION_CHARS} characters on one line"
            )));
        }
        let visibility = args.visibility.unwrap_or(Visibility::Private);
        let agent = self.agent(spec).await?;
        let Some(conn) = agent
            .github_connection_info()
            .await
            .map_err(store_failure)?
        else {
            return Err(Failure::NotConnected);
        };
        let lock = self.create_lock(&agent);
        let _guard = lock.lock().await;
        let count = agent
            .agent_github_repos()
            .await
            .map_err(store_failure)?
            .len();
        if count >= MAX_AGENT_GITHUB_REPOS {
            return Err(msg(format!(
                "this agent already has {MAX_AGENT_GITHUB_REPOS} repositories, the limit; a \
                 member of this workspace can remove repositories it no longer needs from its \
                 list in the web console (search for \"{} GitHub\")",
                agent_name(spec)
            )));
        }
        let path = match conn.owner_type {
            GithubOwnerType::User => "user/repos".to_owned(),
            GithubOwnerType::Organization => format!("orgs/{}/repos", conn.owner_login),
        };
        let mut body = json!({
            "name": args.name,
            "private": visibility == Visibility::Private,
            "auto_init": false,
        });
        if !description.is_empty() {
            body["description"] = json!(description);
        }
        let resp = self.as_user(&agent, &path, &body).await?;
        if resp.status != 201 {
            return Err(self
                .create_failure(&conn, &args.name, visibility, &resp)
                .await);
        }
        let repo_id = resp.body.get("id").and_then(Value::as_i64);
        let (Some(repo_id), Some(info)) = (repo_id, RepoInfo::from_json(&resp.body)) else {
            return Err(msg("GitHub returned an unexpected repository description"));
        };
        match agent
            .insert_agent_github_repo(repo_id, &info.full_name, info.visibility)
            .await
            .map_err(store_failure)?
        {
            GithubRepoInsert::Inserted | GithubRepoInsert::AlreadyRecorded => {}
            GithubRepoInsert::LimitReached => {
                tracing::error!(agent = %agent.key(), repo_id, "GitHub repo over the limit");
                return Err(msg(format!(
                    "{} was created at GitHub but this agent already has \
                     {MAX_AGENT_GITHUB_REPOS} repositories, so it was not added to its list",
                    info.full_name
                )));
            }
        }
        Ok(json!({
            "repo": info.full_name,
            "visibility": info.visibility.as_str(),
            "url": info.html_url,
            "default_branch": info.default_branch.as_deref().unwrap_or("main"),
            "note": "The repository is empty. Commit in a git repository in the workspace and \
                     push it with github_push.",
        }))
    }

    /// POST as the user; a 401 drops the cached token and tries once more
    /// with a refreshed one.
    async fn as_user(&self, agent: &AgentStore, path: &str, body: &Value) -> Outcome<ApiResponse> {
        for attempt in 0..2 {
            let token = self.user_token(agent).await?;
            let resp = self
                .api(Method::POST, path, &token.access_token, Some(body))
                .await?;
            if resp.status != 401 {
                return Ok(resp);
            }
            self.user_tokens.invalidate(agent).await;
            if attempt == 1 {
                break;
            }
        }
        Err(Failure::Reconnect(
            "GitHub no longer accepts this agent's authorization".into(),
        ))
    }

    async fn create_failure(
        &self,
        conn: &GithubConnectionInfo,
        name: &str,
        visibility: Visibility,
        resp: &ApiResponse,
    ) -> Failure {
        let github = resp.message().unwrap_or("no details").to_owned();
        let details: Vec<&str> = resp
            .body
            .get("errors")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|e| e.get("message").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        let all = std::iter::once(github.as_str())
            .chain(details.iter().copied())
            .collect::<Vec<_>>()
            .join("; ");
        if resp.status == 422 && all.contains("already exists") {
            return msg(format!(
                "a repository named {name} already exists in {}; choose another name",
                conn.owner_login
            ));
        }
        if matches!(resp.status, 403 | 404) && all.contains("Resource not accessible") {
            match installation_exists(&self.http, &self.settings, conn.installation_id).await {
                Ok(false) => {
                    self.installation_tokens
                        .forget_installation(conn.installation_id);
                    return self.uninstalled(conn);
                }
                Ok(true) => {}
                Err(m) => return msg(m),
            }
        }
        if visibility == Visibility::Public && matches!(resp.status, 403 | 422) {
            return msg(format!(
                "GitHub refused to create the public repository {name}: {all}. The policy of {} \
                 may not allow creating public repositories; create a private repository \
                 instead (leave out `visibility`)",
                conn.owner_login
            ));
        }
        msg(format!(
            "GitHub refused to create the repository {name} (HTTP {}): {all}",
            resp.status
        ))
    }

    pub(crate) async fn list_repos(&self, spec: &AgentSpec) -> Outcome<Value> {
        let agent = self.agent(spec).await?;
        let Some(conn) = agent
            .github_connection_info()
            .await
            .map_err(store_failure)?
        else {
            return Err(Failure::NotConnected);
        };
        self.user_token(&agent).await?;
        let repos = agent.agent_github_repos().await.map_err(store_failure)?;
        if repos.is_empty() {
            return Ok(json!({
                "owner": conn.owner_login,
                "repos": [],
                "note": "This agent has no repositories yet; create one with github_create_repo.",
            }));
        }
        // One installation-wide, metadata-only token to look up each repo
        // by id (follows renames and transfers).
        let token = self
            .installation_token(&conn, None, TokenPurpose::Metadata)
            .await?;
        let lookups = repos.iter().map(|r| {
            let token = &token;
            async move {
                let resp = self
                    .api(
                        Method::GET,
                        &format!("repositories/{}", r.repo_id),
                        token,
                        None,
                    )
                    .await;
                (r, resp)
            }
        });
        let mut out = Vec::with_capacity(repos.len());
        for (r, resp) in futures::future::join_all(lookups).await {
            let (status, info) = match resp {
                Ok(resp) if resp.status == 200 => ("ok", RepoInfo::from_json(&resp.body)),
                Ok(resp) if resp.status == 404 => ("unreachable", None),
                _ => ("unknown", None),
            };
            let mut entry = json!({
                "repo": r.full_name,
                "visibility": r.visibility.as_str(),
                "pages_url": r.pages_url,
            });
            if let Some(info) = info {
                if info.full_name != r.full_name || info.visibility != r.visibility {
                    agent
                        .update_agent_github_repo(r.repo_id, &info.full_name, info.visibility)
                        .await
                        .map_err(store_failure)?;
                }
                entry["repo"] = json!(info.full_name);
                entry["visibility"] = json!(info.visibility.as_str());
                entry["url"] = json!(info.html_url);
                entry["default_branch"] = json!(info.default_branch);
            } else if status == "unreachable" {
                entry["status"] = json!(
                    "unreachable: it may have been deleted at GitHub or be outside the GitHub \
                     App's repository access"
                );
            } else {
                entry["status"] = json!("unknown: GitHub could not be asked right now");
            }
            out.push(entry);
        }
        Ok(json!({ "owner": conn.owner_login, "repos": out }))
    }

    pub(crate) async fn push(
        &self,
        ctx: &ToolContext<'_>,
        args: PushArgs,
    ) -> Result<Outcome<Value>, ToolFatal> {
        if let Err(e) = check_path(&args.path, "path") {
            return Ok(Err(msg(e)));
        }
        if let Some(b) = &args.branch
            && let Err(e) = check_branch(b)
        {
            return Ok(Err(msg(e)));
        }
        let r = match self
            .resolve(ctx.agent, &args.repo, TokenPurpose::ContentsWrite)
            .await
        {
            Ok(r) => r,
            Err(f) => return Ok(Err(f)),
        };
        let max = self.git.max_bundle_bytes();
        let bundle = match bundle_branch(ctx, &args.path, args.branch.as_deref(), max).await? {
            Ok(b) => b,
            Err(out) => return Ok(Err(msg(out.content))),
        };
        let url = self.settings.endpoints.repo_git_url(&r.info.full_name);
        let pushed = match self
            .git
            .push(
                &bundle.bytes,
                &bundle.branch,
                &self.remote(&url, &r.token),
                args.force,
            )
            .await
        {
            Ok(p) => p,
            Err(GitError::Rejected) => {
                return Ok(Err(msg(format!(
                    "the push to {} was rejected: the remote branch {} has commits that are not \
                     in the workspace. Fetch them with github_fetch and merge (or rebase) them, \
                     then push again; or push with force: true to overwrite the remote branch",
                    r.info.full_name, bundle.branch
                ))));
            }
            Err(e) => return Ok(Err(git_failure("push", &r.info.full_name, e))),
        };
        Ok(Ok(json!({
            "repo": r.info.full_name,
            "branch": pushed.branch,
            "commit": pushed.sha,
            "url": format!("{}/tree/{}", r.info.html_url, pushed.branch),
            "forced": args.force,
        })))
    }

    pub(crate) async fn clone_repo(
        &self,
        ctx: &ToolContext<'_>,
        args: CloneArgs,
    ) -> Result<Outcome<Value>, ToolFatal> {
        if let Some(p) = &args.path
            && let Err(e) = check_path(p, "path")
        {
            return Ok(Err(msg(e)));
        }
        let r = match self
            .resolve(ctx.agent, &args.repo, TokenPurpose::ContentsRead)
            .await
        {
            Ok(r) => r,
            Err(f) => return Ok(Err(f)),
        };
        let path = args
            .path
            .unwrap_or_else(|| format!("/workspace/github/{}", r.info.full_name));
        let url = self.settings.endpoints.repo_git_url(&r.info.full_name);
        let default_branch = r.info.default_branch.as_deref().unwrap_or("main");
        let fetched = match self
            .git
            .fetch(&self.remote(&url, &r.token), default_branch)
            .await
        {
            Ok(f) => f,
            Err(e) => return Ok(Err(git_failure("clone", &r.info.full_name, e))),
        };
        let empty = fetched.bytes.is_none();
        let saved = match clone_bundle(ctx, &path, fetched.bytes.unwrap_or_default(), &url).await? {
            Ok(p) => p,
            Err(out) => return Ok(Err(msg(out.content))),
        };
        let mut out = json!({
            "repo": r.info.full_name,
            "path": saved.trim(),
            "origin": url,
        });
        if empty {
            out["note"] = json!(
                "The repository is empty: an empty git repository with origin set was created."
            );
        } else {
            out["branch"] = json!(default_branch);
        }
        Ok(Ok(out))
    }

    pub(crate) async fn fetch_repo(
        &self,
        ctx: &ToolContext<'_>,
        args: FetchArgs,
    ) -> Result<Outcome<Value>, ToolFatal> {
        if let Err(e) = check_path(&args.path, "path") {
            return Ok(Err(msg(e)));
        }
        let r = match self
            .resolve(ctx.agent, &args.repo, TokenPurpose::ContentsRead)
            .await
        {
            Ok(r) => r,
            Err(f) => return Ok(Err(f)),
        };
        let url = self.settings.endpoints.repo_git_url(&r.info.full_name);
        let default_branch = r.info.default_branch.as_deref().unwrap_or("main");
        let fetched = match self
            .git
            .fetch(&self.remote(&url, &r.token), default_branch)
            .await
        {
            Ok(f) => f,
            Err(e) => return Ok(Err(git_failure("fetch", &r.info.full_name, e))),
        };
        let Some(bytes) = fetched.bytes else {
            return Ok(Err(msg(format!(
                "{} is empty; there is nothing to fetch",
                r.info.full_name
            ))));
        };
        if let Err(out) = fetch_bundle(ctx, &args.path, bytes).await? {
            return Ok(Err(msg(out.content)));
        }
        Ok(Ok(json!({
            "repo": r.info.full_name,
            "path": args.path,
            "updated": "refs/remotes/origin/*",
            "note": format!(
                "The working tree and the current branch were not changed. Merge with e.g. \
                 `git merge origin/{default_branch}`."
            ),
        })))
    }

    pub(crate) async fn pages(&self, spec: &AgentSpec, args: PagesArgs) -> Outcome<Value> {
        check_branch(&args.branch).map_err(msg)?;
        let folder = match args.folder.trim() {
            "/" | "" => "/",
            "/docs" | "docs" | "/docs/" => "/docs",
            other => {
                return Err(msg(format!(
                    "invalid folder {other:?}: GitHub Pages publishes from \"/\" or \"/docs\""
                )));
            }
        };
        let r = self
            .resolve(spec, &args.repo, TokenPurpose::PagesWrite)
            .await?;
        let path = format!("repos/{}/pages", r.info.full_name);
        let current = self.api(Method::GET, &path, &r.token, None).await?;
        let body = json!({
            "build_type": "legacy",
            "source": {"branch": args.branch, "path": folder},
        });
        let (resp, updated) = match current.status {
            404 => (
                self.api(Method::POST, &path, &r.token, Some(&body)).await?,
                false,
            ),
            200 => (
                self.api(Method::PUT, &path, &r.token, Some(&body)).await?,
                true,
            ),
            s => return Err(pages_failure(&r.info, s, &current)),
        };
        if !resp.is_success() {
            return Err(pages_failure(&r.info, resp.status, &resp));
        }
        let site = if resp.status == 201 { &resp } else { &current };
        let url = site
            .body
            .get("html_url")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(u) = &url {
            r.agent
                .set_agent_github_repo_pages(r.repo_id, Some(u))
                .await
                .map_err(store_failure)?;
        }
        Ok(json!({
            "repo": r.info.full_name,
            "url": url,
            "source": {"branch": args.branch, "folder": folder},
            "action": if updated { "source updated" } else { "enabled" },
            "note": "GitHub Pages sites are public: anyone can view this site, even when the \
                     repository is private. Building takes a minute or two; check with \
                     github_pages_status.",
        }))
    }

    pub(crate) async fn pages_status(&self, spec: &AgentSpec, args: RepoArgs) -> Outcome<Value> {
        let r = self
            .resolve(spec, &args.repo, TokenPurpose::PagesStatus)
            .await?;
        let path = format!("repos/{}/pages", r.info.full_name);
        let resp = self.api(Method::GET, &path, &r.token, None).await?;
        match resp.status {
            200 => {}
            404 => {
                return Ok(json!({
                    "repo": r.info.full_name,
                    "enabled": false,
                    "note": "GitHub Pages is not enabled for this repository; enable it with \
                             github_pages.",
                }));
            }
            s => return Err(pages_failure(&r.info, s, &resp)),
        }
        let url = resp.body.get("html_url").and_then(Value::as_str);
        if url.is_some() {
            r.agent
                .set_agent_github_repo_pages(r.repo_id, url)
                .await
                .map_err(store_failure)?;
        }
        let status = match resp.body.get("status").and_then(Value::as_str) {
            Some("built") => "published",
            Some("building") => "building",
            Some("errored") => "failed",
            _ => "queued",
        };
        let source = resp.body.get("source");
        let mut out = json!({
            "repo": r.info.full_name,
            "enabled": true,
            "url": url,
            "status": status,
            "source": {
                "branch": source.and_then(|s| s.get("branch")),
                "folder": source.and_then(|s| s.get("path")),
            },
        });
        if status == "failed" {
            out["note"] = json!(
                "The last build failed; check that the source branch and folder contain the \
                 site (an index.html), then push again."
            );
        }
        Ok(out)
    }
}

fn git_failure(op: &str, repo: &str, e: GitError) -> Failure {
    match e {
        GitError::TooLarge(m) => msg(m),
        GitError::BadBundle => msg(format!(
            "the {op} of {repo} failed: the workspace did not produce a valid git bundle"
        )),
        GitError::Rejected => msg(format!("the {op} of {repo} was rejected by GitHub")),
        GitError::Failed(m) => msg(format!("the {op} of {repo} failed: {m}")),
    }
}

fn pages_failure(repo: &RepoInfo, status: u16, resp: &ApiResponse) -> Failure {
    let github = resp.message().unwrap_or("no details");
    if status == 422 && github.contains("plan does not support GitHub Pages") {
        return msg(format!(
            "GitHub Pages is not available for {} on the account's current GitHub plan (GitHub \
             says: {github}). On free plans Pages only works for public repositories: create a \
             public repository for the site (github_create_repo with visibility \"public\"), \
             push the site there and enable Pages on it",
            repo.full_name
        ));
    }
    msg(format!(
        "GitHub refused the Pages request for {} (HTTP {status}): {github}",
        repo.full_name
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_names() {
        for ok in ["todo-app", "a", "my.site", "x_y", &"a".repeat(100)] {
            assert!(check_repo_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".", "..", "a b", "a/b", "ä", &"a".repeat(101), "a;b"] {
            assert!(check_repo_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn full_names_from_github_are_checked() {
        assert!(safe_full_name("acme/site"));
        assert!(safe_full_name("a-b/c.d_e"));
        for bad in ["acme", "/x", "a/../b", "a b/c", "a/b/c", "a_b/c"] {
            assert!(!safe_full_name(bad), "{bad}");
        }
    }
}
