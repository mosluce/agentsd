//! Test harness: a local mock of Google's OAuth, Drive and Sheets endpoints,
//! and a `Gdrive` instance pointed at it.
//!
//! Sheets API (`<mock>/sheets/v4/`, gdrive-scoped-reads): register a
//! spreadsheet with [`Mock::add_spreadsheet`] (sheet titles + cell rows,
//! e.g. built with [`rows`] or [`csv_rows`]); the mock then serves
//! `spreadsheets.get`, `values.get` (A1 ranges such as `'訂單'!A1:C20`,
//! `'訂單'`, `'x'!B:D`) and `values:batchGet` for it, with Google's shapes
//! (trailing empty cells/rows trimmed, `range` echoing the requested start
//! row). A spreadsheet-typed file added with [`Mock::add_file`] and no
//! registered sheets is served as one sheet `Sheet1` parsed from its
//! content (lines split on `,`). [`Mock::set_sheets_disabled`] makes every
//! Sheets request fail like a project without the API enabled (403
//! `SERVICE_DISABLED`). [`Mock::sheets_requests`] lists Sheets calls.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use agents_connector_gdrive::{Gdrive, GdriveSettings, GoogleEndpoints};
use agents_core::AgentId;
use agents_store::{MasterKey, SecretString, Store};
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tower::ServiceExt;
use url::Url;

pub const LINK_KEY: &str = "test-link-signing-key";
pub const PUBLIC_URL: &str = "https://agents.example.com";
pub const CLIENT_ID: &str = "client-123.apps.googleusercontent.com";
pub const API_KEY: &str = "browser-api-key";
pub const PROJECT_NUMBER: &str = "987654321";
pub const CLIENT_SECRET: &str = "SECRET-CLIENT";

pub fn master_key_b64() -> String {
    STANDARD.encode([7u8; 32])
}

pub fn agent(id: &str) -> AgentId {
    AgentId::new(id).unwrap()
}

/// Key of a harness agent (test tenant, derived from the slug).
pub fn key_of(id: &str) -> agents_core::AgentKey {
    agents_core::AgentKey::derive(agents_core::testing::TEST_TENANT_ID, &agent(id))
}

/// Agents of the harness (test tenant) that have the gdrive connector;
/// any other id yields a spec without it.
pub fn spec(id: &str) -> agents_core::AgentSpec {
    let mut spec = agents_core::testing::agent_spec(id);
    if ["agent-a", "agent-b", "agent-c"].contains(&id) {
        spec.connectors = vec![agents_connector_gdrive::CONNECTOR_ID.to_owned()];
    }
    spec
}

/// What `refresh_token` Google issues for a given authorization `code`.
pub fn refresh_for(code: &str) -> String {
    format!("1//REFRESH-{code}")
}

#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub query: String,
    pub auth: Option<String>,
    pub content_type: Option<String>,
    pub body: String,
}

impl Recorded {
    pub fn form(&self) -> HashMap<String, String> {
        url::form_urlencoded::parse(self.body.as_bytes())
            .into_owned()
            .collect()
    }

    pub fn query_map(&self) -> HashMap<String, String> {
        url::form_urlencoded::parse(self.query.as_bytes())
            .into_owned()
            .collect()
    }

    /// A Drive or Sheets API request (anything that reads or writes user
    /// data at Google, as opposed to OAuth token calls).
    pub fn is_drive(&self) -> bool {
        self.path.contains("/drive/v3/") || self.is_sheets()
    }

    /// A Sheets API request.
    pub fn is_sheets(&self) -> bool {
        self.path.contains("/sheets/v4/")
    }
}

#[derive(Debug, Clone)]
pub struct MockFile {
    pub name: String,
    pub mime: String,
    pub content: String,
    /// Parent folder id; `None` = the root of My Drive.
    pub parent: Option<String>,
    pub trashed: bool,
    /// `modifiedTime`; [`DEFAULT_MODIFIED`] when `None`.
    pub modified: Option<String>,
}

pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const DOC_MIME: &str = "application/vnd.google-apps.document";
pub const SHEET_MIME: &str = "application/vnd.google-apps.spreadsheet";
/// `modifiedTime` the mock reports for files without one set.
pub const DEFAULT_MODIFIED: &str = "2026-11-01T08:30:00.000Z";

/// One sheet (tab) of a mock spreadsheet: its title and cell rows from row
/// 1 (an empty `Vec` is an empty row).
#[derive(Debug, Clone)]
pub struct MockSheet {
    pub title: String,
    pub rows: Vec<Vec<String>>,
}

/// Cell rows from string slices: `rows(&[&["日期", "客戶"], &["11/2", "王小姐"]])`.
pub fn rows(r: &[&[&str]]) -> Vec<Vec<String>> {
    r.iter()
        .map(|row| row.iter().map(|c| (*c).to_owned()).collect())
        .collect()
}

/// Cell rows from simple CSV text: one row per line, cells split on `,`
/// (no quoting; an empty line is an empty row).
pub fn csv_rows(text: &str) -> Vec<Vec<String>> {
    text.lines()
        .map(|l| {
            if l.is_empty() {
                Vec::new()
            } else {
                l.split(',').map(str::to_owned).collect()
            }
        })
        .collect()
}

/// Parses the `q` the connector sends for child folders:
/// `'<parent>' in parents and name = '<name>' and mimeType = '<mime>' and
/// trashed = false`, unescaping `\'` and `\\` in the literals.
fn parse_child_query(q: &str) -> Option<(String, String, String)> {
    let mut lits = Vec::new();
    let mut chars = q.chars();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut lit = String::new();
        loop {
            match chars.next()? {
                '\\' => lit.push(chars.next()?),
                '\'' => break,
                c => lit.push(c),
            }
        }
        lits.push(lit);
    }
    if lits.len() != 3 || !q.contains("in parents") || !q.contains("trashed = false") {
        return None;
    }
    Some((lits[0].clone(), lits[1].clone(), lits[2].clone()))
}

#[derive(Default)]
pub struct MockState {
    pub requests: Vec<Recorded>,
    /// Refresh tokens Google considers revoked (→ `invalid_grant`).
    pub revoked: HashSet<String>,
    /// Live access token → the refresh token (grant) it belongs to.
    pub access: HashMap<String, String>,
    /// `expires_in` of issued access tokens.
    pub expires_in: u64,
    pub issued: u64,
    pub files: HashMap<String, MockFile>,
    pub revoke_fails: bool,
    pub created: u64,
    /// Sheets of spreadsheets registered with [`Mock::add_spreadsheet`].
    pub spreadsheets: HashMap<String, Vec<MockSheet>>,
    /// Every Sheets API request fails with 403 `SERVICE_DISABLED`.
    pub sheets_disabled: bool,
    /// Permissions of each file (gdrive-share-link): `{ id, type, role,
    /// allowFileDiscovery?, emailAddress? }`; the anyone permission has the
    /// fixed id `anyoneWithLink`.
    pub permissions: HashMap<String, Vec<Value>>,
    /// Status and error body every `permissions.create` answers with.
    pub share_failure: Option<(StatusCode, Value)>,
    /// Status and error body every `permissions.delete` answers with.
    pub unshare_failure: Option<(StatusCode, Value)>,
    /// How long each child-folder lookup (`files.list` with `in parents`)
    /// waits before answering, so concurrent lookups overlap.
    pub child_query_delay: Option<std::time::Duration>,
    /// Files whose `modifiedTime` changes right after their content is
    /// read (exported or downloaded), as if someone edited them then.
    pub bump_modified_after_read: HashSet<String>,
}

#[derive(Clone, Default)]
pub struct Mock(pub Arc<Mutex<MockState>>);

impl Mock {
    pub fn state(&self) -> MutexGuard<'_, MockState> {
        self.0.lock().unwrap()
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state().requests.clone()
    }

    pub fn clear_requests(&self) {
        self.state().requests.clear();
    }

    pub fn drive_requests(&self) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.is_drive())
            .collect()
    }

    pub fn token_requests(&self, grant_type: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.path.ends_with("/token") && r.form()["grant_type"] == grant_type)
            .collect()
    }

    pub fn add_file(&self, id: &str, name: &str, mime: &str, content: &str) {
        self.state().files.insert(
            id.into(),
            MockFile {
                name: name.into(),
                mime: mime.into(),
                content: content.into(),
                parent: None,
                trashed: false,
                modified: None,
            },
        );
    }

    /// A folder at `parent` (`None` = root) in the mock Drive.
    pub fn add_folder(&self, id: &str, name: &str, parent: Option<&str>) {
        self.state().files.insert(
            id.into(),
            MockFile {
                name: name.into(),
                mime: FOLDER_MIME.into(),
                content: String::new(),
                parent: parent.map(Into::into),
                trashed: false,
                modified: None,
            },
        );
    }

    /// A Google Sheet `id` named `name` with `sheets` as `(title, rows)` in
    /// tab order; also downloadable/exportable (content = first sheet as
    /// CSV lines).
    pub fn add_spreadsheet(&self, id: &str, name: &str, sheets: Vec<(&str, Vec<Vec<String>>)>) {
        let content = sheets
            .first()
            .map(|(_, rows)| {
                rows.iter()
                    .map(|r| r.join(","))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        self.add_file(id, name, SHEET_MIME, &content);
        let sheets = sheets
            .into_iter()
            .map(|(title, rows)| MockSheet {
                title: title.to_owned(),
                rows,
            })
            .collect();
        self.state().spreadsheets.insert(id.into(), sheets);
    }

    /// Delays every child-folder lookup by `d` (see
    /// [`MockState::child_query_delay`]).
    pub fn set_child_query_delay(&self, d: std::time::Duration) {
        self.state().child_query_delay = Some(d);
    }

    /// Make every Sheets API call fail as when the Google Cloud project has
    /// not enabled the API (403 with reason `SERVICE_DISABLED`).
    pub fn set_sheets_disabled(&self, disabled: bool) {
        self.state().sheets_disabled = disabled;
    }

    /// Permissions of file `id` (see [`MockState::permissions`]).
    pub fn permissions(&self, id: &str) -> Vec<Value> {
        self.state()
            .permissions
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether file `id` has the "anyone with the link" permission.
    pub fn link_shared(&self, id: &str) -> bool {
        self.permissions(id)
            .iter()
            .any(|p| p["id"] == "anyoneWithLink")
    }

    /// Give file `id` another permission (e.g. shared with an email).
    pub fn add_permission(&self, id: &str, permission: Value) {
        self.state()
            .permissions
            .entry(id.into())
            .or_default()
            .push(permission);
    }

    /// Permissions API requests (create and delete) received so far.
    pub fn permission_requests(&self) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.path.contains("/permissions"))
            .collect()
    }

    /// Make every `permissions.create` fail with `status` and a Google
    /// error body carrying `reason` and `message`.
    pub fn set_share_failure(&self, status: StatusCode, reason: &str, message: &str) {
        self.state().share_failure = Some((status, google_error(status, reason, message)));
    }

    /// Make every `permissions.delete` fail like [`Mock::set_share_failure`].
    pub fn set_unshare_failure(&self, status: StatusCode, reason: &str, message: &str) {
        self.state().unshare_failure = Some((status, google_error(status, reason, message)));
    }

    /// Set the `modifiedTime` Drive reports for file `id`.
    pub fn set_modified(&self, id: &str, time: &str) {
        if let Some(f) = self.state().files.get_mut(id) {
            f.modified = Some(time.into());
        }
    }

    /// After file `id`'s content is next read, change its `modifiedTime`
    /// (someone else edits it between a read and a write).
    pub fn bump_modified_after_read(&self, id: &str) {
        self.state().bump_modified_after_read.insert(id.into());
    }

    /// Sheets API requests received so far.
    pub fn sheets_requests(&self) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.is_sheets())
            .collect()
    }

    pub fn file(&self, id: &str) -> Option<MockFile> {
        self.state().files.get(id).cloned()
    }

    /// Ids of the non-trashed items directly in `parent` named `name`.
    pub fn children_named(&self, parent: Option<&str>, name: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .state()
            .files
            .iter()
            .filter(|(_, f)| !f.trashed && f.parent.as_deref() == parent && f.name == name)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// Every access/refresh token value the mock has handed out.
    pub fn all_secrets(&self) -> Vec<String> {
        let s = self.state();
        s.access
            .iter()
            .flat_map(|(a, r)| [a.clone(), r.clone()])
            .collect()
    }

    /// Simulate the user revoking the app in their Google account.
    pub fn revoke_grant(&self, refresh_token: &str) {
        let mut s = self.state();
        s.revoked.insert(refresh_token.into());
        s.access.retain(|_, r| r != refresh_token);
    }
}

fn json_resp(status: StatusCode, v: Value) -> Response {
    (status, axum::Json(v)).into_response()
}

fn drive_err(status: StatusCode, message: &str) -> Response {
    json_resp(
        status,
        json!({ "error": { "code": status.as_u16(), "message": message } }),
    )
}

/// The last multipart file create request (later requests, such as the
/// default link sharing, skipped).
pub fn last_create(h: &Harness) -> Recorded {
    h.mock
        .requests()
        .into_iter()
        .rev()
        .find(|r| r.method == "POST" && r.path.ends_with("/upload/drive/v3/files"))
        .expect("a file create request")
}

/// A Drive error body with a legacy `errors[].reason`, like Drive v3.
pub fn google_error(status: StatusCode, reason: &str, message: &str) -> Value {
    json!({ "error": {
        "code": status.as_u16(),
        "message": message,
        "errors": [{ "domain": "global", "reason": reason, "message": message }],
    } })
}

fn meta_json(id: &str, f: &MockFile) -> Value {
    let mut v = json!({
        "id": id,
        "name": f.name,
        "mimeType": f.mime,
        "modifiedTime": f.modified.as_deref().unwrap_or(DEFAULT_MODIFIED),
    });
    if !f.mime.starts_with("application/vnd.google-apps.") {
        v["size"] = json!(f.content.len().to_string());
    }
    v
}

async fn handle(
    State(mock): State<Mock>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> Response {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let rec = Recorded {
        method: method.to_string(),
        path: uri.path().to_owned(),
        query: uri.query().unwrap_or_default().to_owned(),
        auth: auth.clone(),
        content_type: headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        body,
    };
    if method == Method::GET && rec.query.contains("parents") {
        let delay = mock.state().child_query_delay;
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
    }
    let mut s = mock.state();
    s.requests.push(rec.clone());
    let path = rec.path.strip_prefix("/g/").unwrap_or(&rec.path).to_owned();

    if path == "token" && method == Method::POST {
        let form = rec.form();
        let grant = match form.get("grant_type").map(String::as_str) {
            Some("authorization_code") => {
                let code = form.get("code").cloned().unwrap_or_default();
                if code.starts_with("bad") || !form.contains_key("code_verifier") {
                    return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "invalid_grant" }));
                }
                refresh_for(&code)
            }
            Some("refresh_token") => {
                let r = form.get("refresh_token").cloned().unwrap_or_default();
                if s.revoked.contains(&r) {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "invalid_grant", "error_description": "Token has been expired or revoked." }),
                    );
                }
                r
            }
            _ => {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "unsupported_grant_type" }),
                );
            }
        };
        if form.get("client_secret").map(String::as_str) != Some(CLIENT_SECRET) {
            return json_resp(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "invalid_client" }),
            );
        }
        s.issued += 1;
        let access = format!("ya29.ACCESS-{}", s.issued);
        s.access.insert(access.clone(), grant.clone());
        let mut out = json!({
            "access_token": access,
            "expires_in": s.expires_in,
            "scope": "https://www.googleapis.com/auth/drive.file",
            "token_type": "Bearer",
        });
        if form["grant_type"] == "authorization_code" {
            out["refresh_token"] = json!(grant);
        }
        return json_resp(StatusCode::OK, out);
    }

    if path == "revoke" && method == Method::POST {
        if s.revoke_fails {
            return json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "backend_error" }),
            );
        }
        let token = rec.form().get("token").cloned().unwrap_or_default();
        s.revoked.insert(token.clone());
        s.access.retain(|_, r| *r != token);
        return StatusCode::OK.into_response();
    }

    // Drive API: bearer access token required.
    let bearer = auth
        .as_deref()
        .and_then(|a| a.strip_prefix("Bearer "))
        .unwrap_or_default();
    if !s.access.contains_key(bearer) {
        return drive_err(StatusCode::UNAUTHORIZED, "Invalid Credentials");
    }
    if segs_of(&path).first().map(String::as_str) == Some("sheets") {
        return sheets(&mut s, &method, &path, &rec.query);
    }
    let q = rec.query_map();
    let segments: Vec<String> = path.split('/').map(percent_decode).collect();
    let segs: Vec<&str> = segments.iter().map(String::as_str).collect();
    match (method.clone(), segs.as_slice()) {
        (Method::GET, ["drive", "v3", "files"]) => {
            let Some((parent, name, mime)) = q.get("q").and_then(|q| parse_child_query(q)) else {
                return drive_err(StatusCode::BAD_REQUEST, "Invalid Value");
            };
            let parent = (parent != "root").then_some(parent);
            let mut found: Vec<(&String, &MockFile)> = s
                .files
                .iter()
                .filter(|(_, f)| {
                    !f.trashed && f.parent == parent && f.name == name && f.mime == mime
                })
                .collect();
            found.sort_by_key(|(id, _)| (*id).clone());
            let files: Vec<Value> = found.into_iter().map(|(id, f)| meta_json(id, f)).collect();
            json_resp(StatusCode::OK, json!({ "files": files }))
        }
        (Method::POST, ["drive", "v3", "files"]) => {
            let Ok(meta) = serde_json::from_str::<Value>(&rec.body) else {
                return drive_err(StatusCode::BAD_REQUEST, "bad metadata");
            };
            if meta["mimeType"] != FOLDER_MIME {
                return drive_err(
                    StatusCode::BAD_REQUEST,
                    "metadata-only create is for folders",
                );
            }
            s.created += 1;
            let id = format!("folder-new-{}", s.created);
            let f = MockFile {
                name: meta["name"].as_str().unwrap_or_default().into(),
                mime: FOLDER_MIME.into(),
                content: String::new(),
                parent: meta["parents"][0].as_str().map(Into::into),
                trashed: false,
                modified: None,
            };
            let out = meta_json(&id, &f);
            s.files.insert(id, f);
            json_resp(StatusCode::OK, out)
        }
        (Method::GET, ["drive", "v3", "files", "echo-auth"]) => drive_err(
            StatusCode::FORBIDDEN,
            &format!("denied for {}", auth.unwrap_or_default()),
        ),
        (Method::GET, ["drive", "v3", "files", "echo-secrets"]) => {
            let toks: Vec<String> = s.access.values().cloned().collect();
            drive_err(
                StatusCode::FORBIDDEN,
                &format!("leak {} / {}", CLIENT_SECRET, toks.join(" / ")),
            )
        }
        // `bin-1` serves bytes that are not UTF-8 (the store keeps text).
        (Method::GET, ["drive", "v3", "files", "bin-1"])
            if q.get("alt").map(String::as_str) == Some("media") =>
        {
            vec![0x50u8, 0x4b, 0x03, 0x04, 0xff, 0xfe, 0x00, 0xc3, 0x28].into_response()
        }
        (Method::GET, ["drive", "v3", "files", id]) => match s.files.get(*id) {
            None => drive_err(StatusCode::NOT_FOUND, "File not found"),
            Some(f) if q.get("alt").map(String::as_str) == Some("media") => {
                if f.mime.starts_with("application/vnd.google-apps.") {
                    return drive_err(StatusCode::FORBIDDEN, "Use export");
                }
                let out = f.content.clone();
                bump_after_read(&mut s, id);
                out.into_response()
            }
            Some(f) => json_resp(StatusCode::OK, meta_json(id, f)),
        },
        (Method::POST, ["drive", "v3", "files", id, "permissions"]) => {
            if let Some((status, body)) = s.share_failure.clone() {
                return json_resp(status, body);
            }
            if !s.files.contains_key(*id) {
                return drive_err(StatusCode::NOT_FOUND, "File not found");
            }
            let Ok(req) = serde_json::from_str::<Value>(&rec.body) else {
                return drive_err(StatusCode::BAD_REQUEST, "bad permission");
            };
            if req["type"] != "anyone" {
                return drive_err(StatusCode::BAD_REQUEST, "mock only shares with anyone");
            }
            let mut perm = req.clone();
            perm["id"] = json!("anyoneWithLink");
            let perms = s.permissions.entry((*id).to_owned()).or_default();
            perms.retain(|p| p["id"] != "anyoneWithLink");
            perms.push(perm);
            json_resp(StatusCode::OK, json!({ "id": "anyoneWithLink" }))
        }
        (Method::DELETE, ["drive", "v3", "files", id, "permissions", pid]) => {
            if let Some((status, body)) = s.unshare_failure.clone() {
                return json_resp(status, body);
            }
            let perms = s.permissions.entry((*id).to_owned()).or_default();
            let before = perms.len();
            perms.retain(|p| p["id"] != *pid);
            if perms.len() == before {
                return drive_err(StatusCode::NOT_FOUND, "Permission not found");
            }
            StatusCode::NO_CONTENT.into_response()
        }
        (Method::GET, ["drive", "v3", "files", id, "export"]) => match s.files.get(*id) {
            None => drive_err(StatusCode::NOT_FOUND, "File not found"),
            Some(f) => {
                let want = q.get("mimeType").cloned().unwrap_or_default();
                let mut out = format!("EXPORT[{want}]:{}", f.content);
                if f.mime == DOC_MIME && want == "text/plain" {
                    out = google_doc_plain_text(&out);
                }
                bump_after_read(&mut s, id);
                out.into_response()
            }
        },
        // Metadata-only update (rename): only `name` is supported.
        (Method::PATCH, ["drive", "v3", "files", id]) => {
            let Ok(meta) = serde_json::from_str::<Value>(&rec.body) else {
                return drive_err(StatusCode::BAD_REQUEST, "bad metadata");
            };
            match s.files.get_mut(*id) {
                None => drive_err(StatusCode::NOT_FOUND, "File not found"),
                Some(f) => {
                    if let Some(name) = meta["name"].as_str() {
                        f.name = name.into();
                    }
                    let out = meta_json(id, f);
                    json_resp(StatusCode::OK, out)
                }
            }
        }
        (Method::POST, ["upload", "drive", "v3", "files"]) => {
            if q.get("uploadType").map(String::as_str) != Some("multipart") {
                return drive_err(StatusCode::BAD_REQUEST, "uploadType");
            }
            let Some((meta, media_type, content)) =
                parse_multipart(rec.content_type.as_deref().unwrap_or(""), &rec.body)
            else {
                return drive_err(StatusCode::BAD_REQUEST, "bad multipart");
            };
            s.created += 1;
            let id = format!("created-{}", s.created);
            let f = MockFile {
                name: meta["name"].as_str().unwrap_or_default().into(),
                mime: meta["mimeType"].as_str().unwrap_or(&media_type).into(),
                content,
                parent: meta["parents"][0].as_str().map(Into::into),
                trashed: false,
                modified: None,
            };
            let out = meta_json(&id, &f);
            s.files.insert(id, f);
            json_resp(StatusCode::OK, out)
        }
        (Method::PATCH, ["upload", "drive", "v3", "files", id]) => {
            let ct = rec.content_type.clone().unwrap_or_default();
            match s.files.get_mut(*id) {
                None => drive_err(StatusCode::NOT_FOUND, "File not found"),
                Some(f) => {
                    f.content = format!("[{ct}]{}", rec.body);
                    let out = meta_json(id, f);
                    json_resp(StatusCode::OK, out)
                }
            }
        }
        _ => drive_err(StatusCode::NOT_FOUND, "no such endpoint"),
    }
}

/// `content` (one paragraph per line) as Google exports a Google Doc to
/// `text/plain`: a leading BOM, CRLF line ends, and two blank lines for each
/// empty paragraph (measured on the real API, 2026-12-25).
fn google_doc_plain_text(content: &str) -> String {
    let (body, end) = match content.strip_suffix('\n') {
        Some(body) => (body, "\r\n"),
        None => (content, ""),
    };
    let lines: Vec<&str> = body
        .split('\n')
        .flat_map(|l| std::iter::repeat_n(l, if l.is_empty() { 2 } else { 1 }))
        .collect();
    format!("\u{feff}{}{end}", lines.join("\r\n"))
}

/// Applies [`Mock::bump_modified_after_read`] to file `id`.
fn bump_after_read(s: &mut MockState, id: &str) {
    if s.bump_modified_after_read.remove(id)
        && let Some(f) = s.files.get_mut(id)
    {
        f.modified = Some("2026-12-01T10:00:00.000Z".into());
    }
}

/// Decodes `%XX` escapes of a URL path segment (`+` stays `+`).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn segs_of(path: &str) -> Vec<String> {
    path.split('/').map(percent_decode).collect()
}

/// Sheets API: `spreadsheets.get`, `values.get`, `values:batchGet`.
fn sheets(s: &mut MockState, method: &Method, path: &str, query: &str) -> Response {
    if s.sheets_disabled {
        return json_resp(
            StatusCode::FORBIDDEN,
            json!({ "error": {
                "code": 403,
                "message": "Google Sheets API has not been used in project 987654321 before or \
                            it is disabled.",
                "status": "PERMISSION_DENIED",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "SERVICE_DISABLED",
                    "domain": "googleapis.com",
                }],
            } }),
        );
    }
    if *method != Method::GET {
        return drive_err(StatusCode::NOT_FOUND, "no such endpoint");
    }
    let segments = segs_of(path);
    let segs: Vec<&str> = segments.iter().map(String::as_str).collect();
    let (id, rest) = match segs.as_slice() {
        ["sheets", "v4", "spreadsheets", id, rest @ ..] => (*id, rest),
        _ => return drive_err(StatusCode::NOT_FOUND, "no such endpoint"),
    };
    let sheets = match spreadsheet_of(s, id) {
        Ok(sheets) => sheets,
        Err(resp) => return resp,
    };
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    match rest {
        [] => {
            let sheets: Vec<Value> = sheets
                .iter()
                .enumerate()
                .map(|(i, sh)| {
                    json!({ "properties": {
                        "sheetId": i * 100,
                        "title": sh.title,
                        "index": i,
                        // Grid size, not the data extent (like Google).
                        "gridProperties": { "rowCount": 1000, "columnCount": 26 },
                    } })
                })
                .collect();
            json_resp(
                StatusCode::OK,
                json!({ "spreadsheetId": id, "sheets": sheets }),
            )
        }
        ["values", range] => match value_range(&sheets, range) {
            Some(v) => json_resp(StatusCode::OK, v),
            None => bad_range(range),
        },
        ["values:batchGet"] => {
            let mut out = Vec::new();
            for (_, range) in pairs.iter().filter(|(k, _)| k == "ranges") {
                match value_range(&sheets, range) {
                    Some(v) => out.push(v),
                    None => return bad_range(range),
                }
            }
            json_resp(
                StatusCode::OK,
                json!({ "spreadsheetId": id, "valueRanges": out }),
            )
        }
        _ => drive_err(StatusCode::NOT_FOUND, "no such endpoint"),
    }
}

fn bad_range(range: &str) -> Response {
    drive_err(
        StatusCode::BAD_REQUEST,
        &format!("Unable to parse range: {range}"),
    )
}

/// The sheets of spreadsheet `id`: registered ones, or `Sheet1` parsed from
/// a spreadsheet-typed file's content.
#[allow(clippy::result_large_err)]
fn spreadsheet_of(s: &MockState, id: &str) -> Result<Vec<MockSheet>, Response> {
    if let Some(sheets) = s.spreadsheets.get(id) {
        return Ok(sheets.clone());
    }
    match s.files.get(id) {
        None => Err(drive_err(
            StatusCode::NOT_FOUND,
            "Requested entity was not found.",
        )),
        Some(f) if f.mime != SHEET_MIME => Err(drive_err(
            StatusCode::BAD_REQUEST,
            "This operation is not supported for this document",
        )),
        Some(f) => Ok(vec![MockSheet {
            title: "Sheet1".into(),
            rows: csv_rows(&f.content),
        }]),
    }
}

/// Splits `'ti''tle'!A1:C2` / `title!A1` / `'title'` into the unquoted
/// title and the cell part.
fn split_range(range: &str) -> (String, Option<String>) {
    if let Some(rest) = range.strip_prefix('\'') {
        let mut title = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    title.push('\'');
                    continue;
                }
                let tail: String = chars.collect();
                return (title, tail.strip_prefix('!').map(str::to_owned));
            }
            title.push(c);
        }
        (title, None)
    } else {
        match range.rsplit_once('!') {
            Some((t, cells)) => (t.to_owned(), Some(cells.to_owned())),
            None => (range.to_owned(), None),
        }
    }
}

/// `A`/`AB` → 0-based column; `5` → row 5. Either may be missing.
fn parse_cell(cell: &str) -> (Option<usize>, Option<usize>) {
    let cell = cell.replace('$', "");
    let letters: String = cell.chars().take_while(char::is_ascii_alphabetic).collect();
    let digits = &cell[letters.len()..];
    let col = (!letters.is_empty()).then(|| {
        letters
            .to_ascii_uppercase()
            .bytes()
            .fold(0usize, |acc, b| acc * 26 + usize::from(b - b'A' + 1))
            - 1
    });
    (col, digits.parse().ok())
}

fn col_name(mut col: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (col % 26) as u8);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

/// A `ValueRange` for `range`, shaped like Google's: trailing empty cells
/// and rows trimmed, `range` starting at the requested start row.
fn value_range(sheets: &[MockSheet], range: &str) -> Option<Value> {
    let (title, cells) = split_range(range);
    let sheet = sheets.iter().find(|s| s.title == title)?;
    let (start, end) = match cells.as_deref() {
        None => ("A1".to_owned(), String::new()),
        Some(c) => match c.split_once(':') {
            Some((a, b)) => (a.to_owned(), b.to_owned()),
            None => (c.to_owned(), c.to_owned()),
        },
    };
    let (c1, r1) = parse_cell(&start);
    let (c2, r2) = parse_cell(&end);
    let (c1, r1) = (c1.unwrap_or(0), r1.unwrap_or(1).max(1));
    let width = sheet.rows.iter().map(Vec::len).max().unwrap_or(0);
    let c2 = c2.unwrap_or(width.max(1) - 1);
    let r2 = r2.unwrap_or(sheet.rows.len().max(r1));
    let mut values: Vec<Vec<String>> = (r1..=r2)
        .map(|r| {
            let row = sheet.rows.get(r - 1).cloned().unwrap_or_default();
            let mut cells: Vec<String> = row
                .into_iter()
                .enumerate()
                .filter(|(i, _)| *i >= c1 && *i <= c2)
                .map(|(_, c)| c)
                .collect();
            while cells.last().is_some_and(String::is_empty) {
                cells.pop();
            }
            cells
        })
        .collect();
    while values.last().is_some_and(Vec::is_empty) {
        values.pop();
    }
    let quoted = format!("'{}'", sheet.title.replace('\'', "''"));
    let mut out = json!({
        "range": format!("{quoted}!{}{r1}:{}{r2}", col_name(c1), col_name(c2)),
        "majorDimension": "ROWS",
    });
    if !values.is_empty() {
        out["values"] = json!(values);
    }
    Some(out)
}

fn parse_multipart(content_type: &str, body: &str) -> Option<(Value, String, String)> {
    let boundary = content_type.split("boundary=").nth(1)?;
    let delim = format!("--{boundary}");
    let mut parts = body.split(&delim).skip(1);
    let meta_part = parts.next()?;
    let media_part = parts.next()?;
    let (_, meta) = meta_part.split_once("\r\n\r\n")?;
    let meta: Value = serde_json::from_str(meta.trim_end_matches("\r\n")).ok()?;
    let (head, content) = media_part.split_once("\r\n\r\n")?;
    let media_type = head
        .trim()
        .strip_prefix("Content-Type: ")
        .unwrap_or_default()
        .to_owned();
    Some((
        meta,
        media_type,
        content.strip_suffix("\r\n").unwrap_or(content).to_owned(),
    ))
}

pub async fn start_mock() -> (Mock, Url) {
    let mock = Mock::default();
    mock.state().expires_in = 3600;
    let app = Router::new().fallback(handle).with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (mock, Url::parse(&format!("http://{addr}/g/")).unwrap())
}

pub fn settings(mock_url: &Url) -> GdriveSettings {
    GdriveSettings {
        public_url: Url::parse(PUBLIC_URL).unwrap(),
        client_id: CLIENT_ID.into(),
        client_secret: SecretString::new(CLIENT_SECRET),
        api_key: API_KEY.into(),
        project_number: PROJECT_NUMBER.into(),
        link_signing_key: SecretString::new(LINK_KEY),
        master_key: MasterKey::from_base64(&master_key_b64()).unwrap(),
        endpoints: GoogleEndpoints::under(mock_url),
        link_ttl: GdriveSettings::DEFAULT_LINK_TTL,
        max_file_bytes: 4096,
        max_read_chars: GdriveSettings::DEFAULT_MAX_READ_CHARS,
        http_timeout: Duration::from_secs(10),
    }
}

pub struct Harness {
    pub mock: Mock,
    pub mock_url: Url,
    /// Settings `gdrive` was built with (kept across [`Harness::restart`]).
    pub settings: GdriveSettings,
    pub store: Store,
    pub gdrive: Gdrive,
    pub router: Router,
}

impl Harness {
    pub async fn start() -> Self {
        Self::with_store(Store::open_in_memory().await.unwrap()).await
    }

    /// [`Harness::start`] with adjusted settings, e.g. a larger
    /// `max_file_bytes` (4096 by default here) or a smaller
    /// `max_read_chars` (20,000 by default):
    /// `Harness::start_with(|s| s.max_file_bytes = 1 << 20).await`.
    pub async fn start_with(customize: impl FnOnce(&mut GdriveSettings)) -> Self {
        Self::with_store_and(Store::open_in_memory().await.unwrap(), customize).await
    }

    pub async fn with_store(store: Store) -> Self {
        Self::with_store_and(store, |_| {}).await
    }

    pub async fn with_store_and(store: Store, customize: impl FnOnce(&mut GdriveSettings)) -> Self {
        // Harness agents live in the test tenant.
        let specs: Vec<_> = ["agent-a", "agent-b", "agent-c"]
            .into_iter()
            .map(spec)
            .collect();
        agents_store::testing::register_test_agents(&store, &specs)
            .await
            .unwrap();
        let (mock, mock_url) = start_mock().await;
        let mut settings = settings(&mock_url);
        customize(&mut settings);
        let gdrive = Gdrive::new(settings.clone(), store.clone()).unwrap();
        let router = gdrive.router();
        Self {
            mock,
            mock_url,
            settings,
            store,
            gdrive,
            router,
        }
    }

    /// The same platform after a restart: same store and Google, empty
    /// in-memory token cache.
    pub fn restart(&mut self) {
        self.gdrive = Gdrive::new(self.settings.clone(), self.store.clone()).unwrap();
        self.router = self.gdrive.router();
    }

    pub async fn get(&self, url: &str, cookie: Option<&str>) -> Response {
        let mut req = Request::get(path_and_query(url));
        if let Some(c) = cookie {
            req = req.header(header::COOKIE, c);
        }
        self.router
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    pub async fn post_json(&self, url: &str, body: &Value) -> Response {
        let req = Request::post(path_and_query(url))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.router.clone().oneshot(req).await.unwrap()
    }

    /// Open a `/drive connect` link: returns the Google authorize URL and
    /// the state cookie the browser received.
    pub async fn start_connect(&self, id: &str) -> (Url, String) {
        let link = self
            .gdrive
            .service()
            .connect_link(&spec(id), "discord-user-1")
            .await
            .unwrap();
        let resp = self.get(link.as_str(), None).await;
        assert!(resp.status().is_redirection(), "{}", resp.status());
        let authorize = Url::parse(location(&resp)).unwrap();
        let cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        (authorize, cookie)
    }

    /// Complete the whole OAuth flow for `id` with authorization `code`;
    /// returns the Picker URL the callback redirects to.
    pub async fn connect(&self, id: &str, code: &str) -> String {
        let (authorize, cookie) = self.start_connect(id).await;
        let state = query(&authorize, "state").unwrap();
        let mut cb = Url::parse(PUBLIC_URL)
            .unwrap()
            .join("/drive/callback")
            .unwrap();
        cb.query_pairs_mut()
            .append_pair("state", &state)
            .append_pair("code", code);
        let resp = self.get(cb.as_str(), Some(&cookie)).await;
        assert_eq!(
            resp.status(),
            StatusCode::SEE_OTHER,
            "callback should redirect"
        );
        location(&resp).to_owned()
    }
}

pub fn path_and_query(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) => match u.query() {
            Some(q) => format!("{}?{q}", u.path()),
            None => u.path().to_owned(),
        },
        Err(_) => url.to_owned(),
    }
}

pub fn location(resp: &Response) -> &str {
    resp.headers()
        .get(header::LOCATION)
        .expect("Location header")
        .to_str()
        .unwrap()
}

pub fn query(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

pub fn all_query(url: &Url, key: &str) -> Vec<String> {
    url.query_pairs()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .collect()
}

pub async fn body_string(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// The numbered rows of a `read_file` result as `(number, line)`: the
/// lines after the summary's `---` separator, split at the first `": "`.
pub fn read_rows(result: &str) -> Vec<(usize, String)> {
    let Some((_, body)) = result.split_once("\n---") else {
        panic!("not a read_file result: {result}");
    };
    body.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (n, line) = l.split_once(": ").unwrap_or((l.trim_end_matches(':'), ""));
            (
                n.parse()
                    .unwrap_or_else(|_| panic!("unnumbered line {l:?}")),
                line.to_owned(),
            )
        })
        .collect()
}

/// The content of a `read_file` result without summary and numbers: the
/// returned rows/lines joined by `\n`.
pub fn read_body(result: &str) -> String {
    read_rows(result)
        .into_iter()
        .map(|(_, l)| l)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The summary of a `read_file` result (everything before `---`).
pub fn read_summary(result: &str) -> &str {
    result.split_once("\n---").map_or(result, |(s, _)| s)
}
