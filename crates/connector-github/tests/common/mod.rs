//! Test harness: a local mock of GitHub's REST API (`/api/...`) and OAuth
//! token endpoint (`/web/...`), recording every request, and settings
//! pointed at it.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use agents_connector_github::{AppKey, GithubEndpoints, GithubSettings};
use agents_store::{MasterKey, SecretString};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use serde_json::{Value, json};
use url::Url;

pub const APP_KEY_PEM: &str = include_str!("../fixtures/test-app-key.pem");
pub const CLIENT_ID: &str = "Iv23liTESTCLIENT";
pub const CLIENT_SECRET: &str = "SECRET-github-client-secret";
pub const APP_ID: u64 = 6357693;
pub const LINK_KEY: &str = "SECRET-link-signing-key";

pub fn master_key() -> MasterKey {
    MasterKey::from_base64(&STANDARD.encode([7u8; 32])).unwrap()
}

#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub auth: Option<String>,
    pub body: String,
}

impl Recorded {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    pub fn form(&self) -> HashMap<String, String> {
        url::form_urlencoded::parse(self.body.as_bytes())
            .into_owned()
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct MockInstallation {
    pub account: String,
    pub account_id: i64,
    /// `User` or `Organization`.
    pub account_type: String,
    pub app_id: u64,
    /// Repo ids in the installation's repository selection.
    pub repos: HashSet<i64>,
}

#[derive(Debug, Clone)]
pub struct MockPages {
    pub branch: String,
    pub path: String,
    /// `built`, `building`, `errored` or `None`.
    pub status: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MockRepo {
    pub owner: String,
    pub name: String,
    pub private: bool,
    pub default_branch: String,
    pub pages: Option<MockPages>,
}

impl MockRepo {
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// What an issued installation token may reach.
#[derive(Debug, Clone)]
pub struct InstToken {
    pub installation: i64,
    pub repos: Option<Vec<i64>>,
    pub permissions: Value,
}

#[derive(Default)]
pub struct MockState {
    pub repos: HashMap<i64, MockRepo>,
    pub inst_tokens: HashMap<String, InstToken>,
    /// When set, created repos also get a bare git repo at
    /// `<git_root>/<owner>/<name>.git`.
    pub git_root: Option<PathBuf>,
    /// Refuse public repos at creation (an org policy).
    pub reject_public: bool,
    /// Owners on a free plan: no Pages for private repos.
    pub paid_plan: bool,
    next_repo: i64,
    pub requests: Vec<Recorded>,
    pub installations: HashMap<i64, MockInstallation>,
    /// Valid refresh tokens; each is single-use (GitHub rotates them).
    pub refresh_tokens: HashSet<String>,
    /// Valid authorization codes.
    pub codes: HashSet<String>,
    /// Lifetime of issued installation tokens.
    pub installation_token_ttl: Duration,
    /// Lifetime of issued user access tokens (`expires_in`).
    pub user_token_ttl: u64,
    /// Installations the user behind any issued user token can access.
    pub user_installations: Vec<i64>,
    /// Extra installations listed first (to fill pages).
    pub filler_installations: usize,
    /// Delay before answering a refresh (to overlap concurrent callers).
    pub refresh_delay: Duration,
    /// Every credential the mock issued.
    pub issued: Vec<String>,
    counter: u64,
}

impl MockState {
    fn next(&mut self, prefix: &str) -> String {
        self.counter += 1;
        let token = format!("{prefix}MOCK{:04}", self.counter);
        self.issued.push(token.clone());
        token
    }
}

#[derive(Clone)]
pub struct Mock {
    pub state: Arc<Mutex<MockState>>,
    public_key: Arc<Vec<u8>>,
}

impl Mock {
    pub fn state(&self) -> MutexGuard<'_, MockState> {
        self.state.lock().unwrap()
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state().requests.clone()
    }

    pub fn requests_to(&self, path_suffix: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.path.ends_with(path_suffix))
            .collect()
    }

    /// A repo at GitHub (not recorded for any agent), inside installation
    /// `installation`'s repository selection when given.
    pub fn add_repo(
        &self,
        installation: Option<i64>,
        owner: &str,
        name: &str,
        private: bool,
    ) -> i64 {
        let mut s = self.state();
        s.next_repo += 1;
        let id = 5000 + s.next_repo;
        s.repos.insert(
            id,
            MockRepo {
                owner: owner.into(),
                name: name.into(),
                private,
                default_branch: "main".into(),
                pages: None,
            },
        );
        if let Some(i) = installation {
            s.installations.get_mut(&i).unwrap().repos.insert(id);
        }
        if let Some(root) = s.git_root.clone() {
            init_bare(&root.join(owner).join(format!("{name}.git")));
        }
        id
    }

    pub fn repo(&self, id: i64) -> Option<MockRepo> {
        self.state().repos.get(&id).cloned()
    }

    pub fn repo_by_name(&self, full_name: &str) -> Option<(i64, MockRepo)> {
        self.state()
            .repos
            .iter()
            .find(|(_, r)| r.full_name().eq_ignore_ascii_case(full_name))
            .map(|(id, r)| (*id, r.clone()))
    }

    /// Rename a repo at GitHub (and its git directory).
    pub fn rename_repo(&self, id: i64, new_name: &str) {
        let mut s = self.state();
        let root = s.git_root.clone();
        let r = s.repos.get_mut(&id).unwrap();
        if let Some(root) = root {
            let dir = root.join(&r.owner);
            std::fs::rename(
                dir.join(format!("{}.git", r.name)),
                dir.join(format!("{new_name}.git")),
            )
            .unwrap();
        }
        r.name = new_name.into();
    }

    pub fn delete_repo(&self, id: i64) {
        let mut s = self.state();
        s.repos.remove(&id);
        for i in s.installations.values_mut() {
            i.repos.remove(&id);
        }
    }

    pub fn remove_from_installation(&self, installation: i64, repo: i64) {
        self.state()
            .installations
            .get_mut(&installation)
            .unwrap()
            .repos
            .remove(&repo);
    }

    pub fn add_to_installation(&self, installation: i64, repo: i64) {
        self.state()
            .installations
            .get_mut(&installation)
            .unwrap()
            .repos
            .insert(repo);
    }

    pub fn uninstall(&self, installation: i64) {
        self.state().installations.remove(&installation);
    }

    /// Requests other than token minting / refresh / installation lookups.
    pub fn repo_requests(&self) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| {
                !r.path.ends_with("/access_tokens")
                    && !r.path.starts_with("/web/")
                    && !r.path.starts_with("/api/app/")
            })
            .collect()
    }

    pub fn clear_requests(&self) {
        self.state().requests.clear();
    }

    pub fn add_installation(&self, id: i64, account: &str, repos: &[i64]) {
        self.add_installation_of(id, account, "Organization", APP_ID, repos);
    }

    pub fn add_installation_of(
        &self,
        id: i64,
        account: &str,
        account_type: &str,
        app_id: u64,
        repos: &[i64],
    ) {
        self.state().installations.insert(
            id,
            MockInstallation {
                account: account.into(),
                account_id: id * 10,
                account_type: account_type.into(),
                app_id,
                repos: repos.iter().copied().collect(),
            },
        );
    }

    /// An authorization code the mock exchanges once.
    pub fn issue_code(&self) -> String {
        let mut s = self.state();
        let c = s.next("code");
        s.codes.insert(c.clone());
        c
    }

    /// A refresh token the mock accepts once.
    pub fn issue_refresh_token(&self) -> String {
        let mut s = self.state();
        let t = s.next("ghr_");
        s.refresh_tokens.insert(t.clone());
        t
    }

    /// Every secret that must never appear in a tool result, error or log.
    pub fn all_secrets(&self) -> Vec<String> {
        let mut v = self.state().issued.clone();
        v.push(CLIENT_SECRET.to_owned());
        v.push(LINK_KEY.to_owned());
        // A distinctive line of the private key body.
        v.push(APP_KEY_PEM.lines().nth(2).unwrap().to_owned());
        v
    }

    /// Checks a request's App JWT: RS256 over the fixture key, issuer is
    /// the client id, lifetime at most 10 minutes.
    fn app_jwt_ok(&self, headers: &HeaderMap) -> bool {
        let Some(jwt) = bearer(headers) else {
            return false;
        };
        let parts: Vec<&str> = jwt.split('.').collect();
        if parts.len() != 3 {
            return false;
        }
        let Ok(sig) = URL_SAFE_NO_PAD.decode(parts[2]) else {
            return false;
        };
        if UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, self.public_key.as_slice())
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
            .is_err()
        {
            return false;
        }
        let Ok(claims) = URL_SAFE_NO_PAD
            .decode(parts[1])
            .map_err(|_| ())
            .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|_| ()))
        else {
            return false;
        };
        let (iat, exp) = (claims["iat"].as_i64(), claims["exp"].as_i64());
        claims["iss"] == CLIENT_ID
            && matches!((iat, exp), (Some(i), Some(e)) if e > i && e - i <= 600)
    }
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned)
}

fn record(mock: &Mock, method: Method, uri: Uri, headers: &HeaderMap, body: &Bytes) {
    mock.state().requests.push(Recorded {
        method: method.to_string(),
        path: uri.path().to_owned(),
        auth: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        body: String::from_utf8_lossy(body).into_owned(),
    });
}

async fn access_tokens(
    State(mock): State<Mock>,
    Path(id): Path<i64>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    record(&mock, method, uri, &headers, &body);
    if !mock.app_jwt_ok(&headers) {
        return (StatusCode::UNAUTHORIZED, "{\"message\":\"bad JWT\"}").into_response();
    }
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut s = mock.state();
    let Some(inst) = s.installations.get(&id).cloned() else {
        return (StatusCode::NOT_FOUND, "{\"message\":\"Not Found\"}").into_response();
    };
    let wanted: Vec<i64> = req["repository_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    if wanted.iter().any(|r| !inst.repos.contains(r)) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "{\"message\":\"There is at least one repository that does not exist or is not accessible to the parent installation.\"}",
        )
            .into_response();
    }
    let ttl = s.installation_token_ttl;
    let token = s.next("ghs_");
    s.inst_tokens.insert(
        token.clone(),
        InstToken {
            installation: id,
            repos: (!wanted.is_empty()).then(|| wanted.clone()),
            permissions: req["permissions"].clone(),
        },
    );
    let expires_at = chrono::Utc::now() + chrono::Duration::from_std(ttl).unwrap();
    (
        StatusCode::CREATED,
        axum::Json(json!({
            "token": token,
            "expires_at": expires_at.to_rfc3339(),
            "permissions": req["permissions"],
            "repositories": wanted.iter().map(|id| json!({"id": id})).collect::<Vec<_>>(),
        })),
    )
        .into_response()
}

async fn installation(
    State(mock): State<Mock>,
    Path(id): Path<i64>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    record(&mock, method, uri, &headers, &Bytes::new());
    if !mock.app_jwt_ok(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match mock.state().installations.get(&id) {
        Some(i) => axum::Json(json!({"id": id, "app_id": APP_ID, "account": {"login": i.account}}))
            .into_response(),
        None => (StatusCode::NOT_FOUND, "{\"message\":\"Not Found\"}").into_response(),
    }
}

fn user_token_ok(mock: &Mock, headers: &HeaderMap) -> bool {
    bearer(headers).is_some_and(|t| t.starts_with("ghu_") && mock.state().issued.contains(&t))
}

async fn user(State(mock): State<Mock>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    record(&mock, method, uri, &headers, &Bytes::new());
    if !user_token_ok(&mock, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            "{\"message\":\"Bad credentials\"}",
        )
            .into_response();
    }
    axum::Json(json!({"id": 9, "login": "alice"})).into_response()
}

async fn user_installations(
    State(mock): State<Mock>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    record(&mock, method, uri.clone(), &headers, &Bytes::new());
    if !user_token_ok(&mock, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            "{\"message\":\"Bad credentials\"}",
        )
            .into_response();
    }
    let q: HashMap<String, String> =
        url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .into_owned()
            .collect();
    let per_page: usize = q.get("per_page").and_then(|v| v.parse().ok()).unwrap_or(30);
    let page: usize = q.get("page").and_then(|v| v.parse().ok()).unwrap_or(1);
    let s = mock.state();
    let mut all: Vec<Value> = (0..s.filler_installations)
        .map(|i| json!({"id": 900_000 + i as i64, "app_id": 1, "account": {"login": "other", "id": 1, "type": "User"}}))
        .collect();
    for id in &s.user_installations {
        if let Some(i) = s.installations.get(id) {
            all.push(json!({
                "id": id,
                "app_id": i.app_id,
                "account": {"login": i.account, "id": i.account_id, "type": i.account_type},
            }));
        }
    }
    let total = all.len();
    let items: Vec<Value> = all
        .into_iter()
        .skip((page - 1) * per_page)
        .take(per_page)
        .collect();
    axum::Json(json!({"total_count": total, "installations": items})).into_response()
}

async fn oauth_token(
    State(mock): State<Mock>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    record(&mock, method, uri, &headers, &body);
    let form: HashMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();
    if form.get("client_id").map(String::as_str) != Some(CLIENT_ID)
        || form.get("client_secret").map(String::as_str) != Some(CLIENT_SECRET)
    {
        return axum::Json(json!({"error": "incorrect_client_credentials"})).into_response();
    }
    let delay = mock.state().refresh_delay;
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let mut s = mock.state();
    let ok = if form.get("grant_type").map(String::as_str) == Some("refresh_token") {
        let rt = form.get("refresh_token").cloned().unwrap_or_default();
        if !s.refresh_tokens.remove(&rt) {
            return axum::Json(json!({
                "error": "bad_refresh_token",
                "error_description": "The refresh token passed is incorrect or expired."
            }))
            .into_response();
        }
        true
    } else {
        let code = form.get("code").cloned().unwrap_or_default();
        if !s.codes.remove(&code) {
            return axum::Json(json!({"error": "bad_verification_code"})).into_response();
        }
        true
    };
    assert!(ok);
    let access = s.next("ghu_");
    let refresh = s.next("ghr_");
    s.refresh_tokens.insert(refresh.clone());
    let ttl = s.user_token_ttl;
    axum::Json(json!({
        "access_token": access,
        "expires_in": ttl,
        "refresh_token": refresh,
        "refresh_token_expires_in": 15724800,
        "scope": "",
        "token_type": "bearer",
    }))
    .into_response()
}

pub fn init_bare(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    let out = std::process::Command::new("git")
        .args(["init", "--quiet", "--bare", "-b", "main"])
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "{\"message\":\"Not Found\"}").into_response()
}

fn integration_denied() -> Response {
    (
        StatusCode::FORBIDDEN,
        "{\"message\":\"Resource not accessible by integration\"}",
    )
        .into_response()
}

fn repo_json(id: i64, r: &MockRepo) -> Value {
    json!({
        "id": id,
        "name": r.name,
        "full_name": r.full_name(),
        "owner": {"login": r.owner},
        "private": r.private,
        "visibility": if r.private { "private" } else { "public" },
        "html_url": format!("https://github.com/{}", r.full_name()),
        "default_branch": r.default_branch,
    })
}

/// The installation token in `headers`, if it may reach `repo`.
fn inst_token_for(s: &MockState, headers: &HeaderMap, repo: i64) -> Option<InstToken> {
    let t = s.inst_tokens.get(&bearer(headers)?)?.clone();
    let inst = s.installations.get(&t.installation)?;
    let in_scope = inst.repos.contains(&repo) && t.repos.as_ref().is_none_or(|r| r.contains(&repo));
    in_scope.then_some(t)
}

async fn create_repo_handler(mock: &Mock, owner: String, body: &Bytes) -> Response {
    let req: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let name = req["name"].as_str().unwrap_or_default().to_owned();
    let private = req["private"].as_bool().unwrap_or(false);
    let installation = {
        let s = mock.state();
        if s.repos
            .values()
            .any(|r| r.owner == owner && r.name.eq_ignore_ascii_case(&name))
        {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(json!({
                    "message": "Repository creation failed.",
                    "errors": [{"resource": "Repository", "code": "custom", "field": "name",
                                "message": "name already exists on this account"}],
                })),
            )
                .into_response();
        }
        if !private && s.reject_public {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(json!({
                    "message": "Repository creation failed.",
                    "errors": [{"resource": "Repository", "code": "custom", "field": "visibility",
                                "message": "visibility can't be public. Your organization has restricted the creation of public repositories."}],
                })),
            )
                .into_response();
        }
        match s.installations.iter().find(|(_, i)| i.account == owner) {
            Some((id, _)) => *id,
            None => return integration_denied(),
        }
    };
    let id = mock.add_repo(Some(installation), &owner, &name, private);
    let r = mock.repo(id).unwrap();
    (StatusCode::CREATED, axum::Json(repo_json(id, &r))).into_response()
}

async fn user_repos(
    State(mock): State<Mock>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    record(&mock, method, uri, &headers, &body);
    if !user_token_ok(&mock, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            "{\"message\":\"Bad credentials\"}",
        )
            .into_response();
    }
    create_repo_handler(&mock, "alice".into(), &body).await
}

async fn org_repos(
    State(mock): State<Mock>,
    Path(org): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    record(&mock, method, uri, &headers, &body);
    if !user_token_ok(&mock, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            "{\"message\":\"Bad credentials\"}",
        )
            .into_response();
    }
    create_repo_handler(&mock, org, &body).await
}

async fn repository(
    State(mock): State<Mock>,
    Path(id): Path<i64>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    record(&mock, method, uri, &headers, &Bytes::new());
    let s = mock.state();
    if inst_token_for(&s, &headers, id).is_none() {
        return not_found();
    }
    match s.repos.get(&id) {
        Some(r) => axum::Json(repo_json(id, r)).into_response(),
        None => not_found(),
    }
}

async fn pages(
    State(mock): State<Mock>,
    Path((owner, name)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    record(&mock, method.clone(), uri, &headers, &body);
    let Some((id, _)) = mock.repo_by_name(&format!("{owner}/{name}")) else {
        return not_found();
    };
    let mut s = mock.state();
    let Some(token) = inst_token_for(&s, &headers, id) else {
        return not_found();
    };
    let pages_write = token.permissions["pages"] == "write";
    let admin_write = token.permissions["administration"] == "write";
    let paid = s.paid_plan;
    let r = s.repos.get_mut(&id).unwrap();
    let html_url = format!("https://{}.github.io/{}/", r.owner.to_lowercase(), r.name);
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let source = |req: &Value| MockPages {
        branch: req["source"]["branch"].as_str().unwrap_or_default().into(),
        path: req["source"]["path"].as_str().unwrap_or("/").into(),
        status: None,
    };
    match method {
        Method::GET => {
            if !pages_write {
                return integration_denied();
            }
            match &r.pages {
                Some(p) => axum::Json(json!({
                    "url": format!("https://api.github.com/repos/{owner}/{name}/pages"),
                    "html_url": html_url,
                    "status": p.status,
                    "build_type": "legacy",
                    "source": {"branch": p.branch, "path": p.path},
                }))
                .into_response(),
                None => not_found(),
            }
        }
        Method::POST | Method::PUT => {
            if !(pages_write && admin_write) {
                return integration_denied();
            }
            if r.private && !paid {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{\"message\":\"Your current plan does not support GitHub Pages for this repository.\"}",
                )
                    .into_response();
            }
            if method == Method::POST {
                if r.pages.is_some() {
                    return (
                        StatusCode::CONFLICT,
                        "{\"message\":\"GitHub Pages is already enabled.\"}",
                    )
                        .into_response();
                }
                let p = source(&req);
                r.pages = Some(p.clone());
                (
                    StatusCode::CREATED,
                    axum::Json(json!({
                        "html_url": html_url,
                        "status": null,
                        "build_type": "legacy",
                        "source": {"branch": p.branch, "path": p.path},
                    })),
                )
                    .into_response()
            } else {
                if r.pages.is_none() {
                    return not_found();
                }
                r.pages = Some(source(&req));
                StatusCode::NO_CONTENT.into_response()
            }
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

/// Start the mock; returns it and its base URL.
pub async fn serve() -> (Mock, Url) {
    let key = AppKey::from_pem(APP_KEY_PEM).unwrap();
    let mock = Mock {
        state: Arc::new(Mutex::new(MockState {
            installation_token_ttl: Duration::from_secs(3600),
            user_token_ttl: 28800,
            ..Default::default()
        })),
        public_key: Arc::new(key.public_key_der()),
    };
    let app = Router::new()
        .route(
            "/api/app/installations/{id}/access_tokens",
            post(access_tokens),
        )
        .route("/api/app/installations/{id}", get(installation))
        .route("/api/user", get(user))
        .route("/api/user/installations", get(user_installations))
        .route("/web/login/oauth/access_token", post(oauth_token))
        .route("/api/user/repos", post(user_repos))
        .route("/api/orgs/{org}/repos", post(org_repos))
        .route("/api/repositories/{id}", get(repository))
        .route(
            "/api/repos/{owner}/{name}/pages",
            get(pages).post(pages).put(pages),
        )
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (mock, Url::parse(&format!("http://{addr}/")).unwrap())
}

pub fn settings(base: &Url) -> GithubSettings {
    GithubSettings {
        public_url: Url::parse("https://agents.example.com").unwrap(),
        app_id: APP_ID,
        client_id: CLIENT_ID.into(),
        slug: "agents-test".into(),
        client_secret: SecretString::new(CLIENT_SECRET),
        app_key: AppKey::from_pem(APP_KEY_PEM).unwrap(),
        master_key: master_key(),
        endpoints: GithubEndpoints::under(base),
        http_timeout: Duration::from_secs(10),
        link_signing_key: SecretString::new(LINK_KEY),
        link_ttl: Duration::from_secs(600),
    }
}

/// Asserts `text` contains none of the mock's secrets.
pub fn assert_no_secrets(mock: &Mock, text: &str) {
    for s in mock.all_secrets() {
        assert!(!text.contains(&s), "leaked secret {s:?} in {text:?}");
    }
}
