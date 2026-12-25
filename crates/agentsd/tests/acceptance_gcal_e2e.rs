//! Blind acceptance (independent tester) for google-calendar-connector,
//! agentsd wiring (design D7, D8). Requirements covered:
//! 「撤銷 Calendar 授權」(不影響 Drive), 「尚未授權與授權失效」(tool offered
//! but unauthorized), and routes/tools following the platform switch.
//!
//! The platform is assembled through `agentsd::app::assemble` (acc3); the
//! Calendar flow is started the way the console does (connectors-to-console:
//! there are no Discord connector commands), and Google is a local mock
//! (OAuth, Calendar and Drive).

mod acc3;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use acc3::*;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_connector_gcal::{
    CALENDAR_APP_CREATED_SCOPE, CALLBACK_PATH, Gcal, GcalSettings, TOOL_NAMES as GCAL_TOOLS,
};
use agents_connector_gdrive::{Gdrive, GdriveSettings};
use agents_core::config::{Config, Secrets};
use agents_core::testing::TEST_TENANT_ID;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{
    DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolFatal, ToolOutput,
};
use agents_core::{AgentSpec, RunId};
use agents_store::{AgentDefinition, DriveFileSource, MasterKey, SecretString, Store};
use agentsd::app::GoogleConnectors;
use agentsd::runner::RunKind;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use url::Url;

const PUBLIC_URL: &str = "https://agents.example.com";
const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const DRIVE_REFRESH: &str = "R-drive-seeded";
const DRIVE_FILE_ID: &str = "file-1";
const DRIVE_TEXT: &str = "hello from drive 你好";

// ------------------------------------------------------------------ Google mock

#[derive(Debug, Clone)]
struct Rec {
    path: String,
    query: String,
    body: String,
}

#[derive(Default)]
struct MockState {
    requests: Vec<Rec>,
    /// Refresh tokens Google considers valid.
    refresh_ok: HashSet<String>,
    revoked: HashSet<String>,
    /// Access token → refresh token.
    access: HashMap<String, String>,
    issued: u64,
    /// Calendar id → summary.
    calendars: BTreeMap<String, String>,
}

#[derive(Clone, Default)]
struct Mock(Arc<Mutex<MockState>>);

impl Mock {
    fn state(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.0.lock().unwrap()
    }
    fn revoke_requests(&self) -> Vec<Rec> {
        self.state()
            .requests
            .iter()
            .filter(|r| r.path.ends_with("/revoke"))
            .cloned()
            .collect()
    }
    fn calendars(&self) -> BTreeMap<String, String> {
        self.state().calendars.clone()
    }
}

fn form(body: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect()
}

fn jr(status: StatusCode, v: Value) -> Response {
    (status, axum::Json(v)).into_response()
}

fn api_err(status: StatusCode, msg: &str) -> Response {
    jr(
        status,
        json!({"error": {"code": status.as_u16(), "message": msg}}),
    )
}

fn scope_of(refresh: &str) -> &'static str {
    if refresh.starts_with("R-drive") {
        DRIVE_SCOPE
    } else {
        CALENDAR_APP_CREATED_SCOPE
    }
}

async fn mock_handle(
    State(mock): State<Mock>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> Response {
    let rec = Rec {
        path: uri.path().to_owned(),
        query: uri.query().unwrap_or_default().to_owned(),
        body,
    };
    let mut s = mock.state();
    s.requests.push(rec.clone());
    let path = rec.path.strip_prefix("/g/").unwrap_or(&rec.path).to_owned();

    if path == "token" && method == Method::POST {
        let f = form(&rec.body);
        let refresh = match f.get("grant_type").map(String::as_str) {
            Some("authorization_code") => {
                let code = f.get("code").cloned().unwrap_or_default();
                if code.starts_with("bad") {
                    return jr(StatusCode::BAD_REQUEST, json!({"error": "invalid_grant"}));
                }
                let r = format!("R-{code}");
                s.refresh_ok.insert(r.clone());
                r
            }
            Some("refresh_token") => {
                let r = f.get("refresh_token").cloned().unwrap_or_default();
                if !s.refresh_ok.contains(&r) || s.revoked.contains(&r) {
                    return jr(
                        StatusCode::BAD_REQUEST,
                        json!({"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
                    );
                }
                r
            }
            _ => {
                return jr(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "unsupported_grant_type"}),
                );
            }
        };
        s.issued += 1;
        let access = format!("ya29.A-{}", s.issued);
        s.access.insert(access.clone(), refresh.clone());
        let mut out = json!({
            "access_token": access,
            "expires_in": 3600,
            "scope": scope_of(&refresh),
            "token_type": "Bearer",
        });
        if f.get("grant_type").map(String::as_str) == Some("authorization_code") {
            out["refresh_token"] = json!(refresh);
        }
        return jr(StatusCode::OK, out);
    }
    if path == "revoke" {
        let t = form(&rec.body).get("token").cloned().unwrap_or_default();
        s.revoked.insert(t.clone());
        s.access.retain(|_, r| *r != t);
        return StatusCode::OK.into_response();
    }

    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|a| a.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_owned();
    if !s.access.contains_key(&bearer) {
        return api_err(StatusCode::UNAUTHORIZED, "Invalid Credentials");
    }

    if let Some(rest) = path.strip_prefix("drive/v3/files/") {
        if rest != DRIVE_FILE_ID {
            return api_err(StatusCode::NOT_FOUND, "File not found");
        }
        if rec.query.contains("alt=media") {
            return (StatusCode::OK, DRIVE_TEXT).into_response();
        }
        return jr(
            StatusCode::OK,
            json!({"id": DRIVE_FILE_ID, "name": "notes.txt", "mimeType": "text/plain", "size": "32"}),
        );
    }

    let Some(rest) = path.strip_prefix("calendar/v3/") else {
        return api_err(StatusCode::NOT_FOUND, "no such endpoint");
    };
    let segs: Vec<String> = rest
        .split('/')
        .map(|p| {
            url::form_urlencoded::parse(format!("x={}", p.replace('+', "%2B")).as_bytes())
                .next()
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        })
        .collect();
    let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
    match (method.clone(), segs.as_slice()) {
        (Method::POST, ["calendars"]) => {
            let v: Value = serde_json::from_str(&rec.body).unwrap_or(Value::Null);
            let summary = v["summary"].as_str().unwrap_or_default().to_owned();
            let id = format!("cal{}@group.calendar.google.com", s.calendars.len() + 1);
            s.calendars.insert(id.clone(), summary.clone());
            jr(
                StatusCode::OK,
                json!({"id": id, "summary": summary, "timeZone": "UTC"}),
            )
        }
        (Method::GET, ["calendars", id]) => match s.calendars.get(*id) {
            Some(summary) => jr(
                StatusCode::OK,
                json!({"id": id, "summary": summary, "timeZone": "UTC"}),
            ),
            None => api_err(StatusCode::NOT_FOUND, "Not Found"),
        },
        (Method::GET, ["calendars", id, "events"]) => {
            if !s.calendars.contains_key(*id) {
                return api_err(StatusCode::NOT_FOUND, "Not Found");
            }
            jr(
                StatusCode::OK,
                json!({"kind": "calendar#events", "timeZone": "UTC", "items": []}),
            )
        }
        _ => api_err(StatusCode::NOT_FOUND, "no such endpoint"),
    }
}

/// Serves `router` on a local port; returns `http://127.0.0.1:port`.
async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

async fn start_mock() -> (Mock, Url) {
    let mock = Mock::default();
    mock.state().refresh_ok.insert(DRIVE_REFRESH.to_owned());
    let base = serve(
        axum::Router::new()
            .fallback(mock_handle)
            .with_state(mock.clone()),
    )
    .await;
    (mock, Url::parse(&format!("{base}/g/")).unwrap())
}

// ------------------------------------------------------------------ connectors

fn master_key() -> MasterKey {
    MasterKey::from_base64(MASTER_KEY).unwrap()
}

fn gcal_settings(mock: &Url) -> GcalSettings {
    GcalSettings {
        public_url: Url::parse(PUBLIC_URL).unwrap(),
        client_id: "cid.apps.googleusercontent.com".into(),
        client_secret: SecretString::new(SECRET_GOOGLE),
        link_signing_key: SecretString::new(SECRET_LINK),
        master_key: master_key(),
        endpoints: agents_connector_gcal::GoogleEndpoints::under(mock),
        link_ttl: GcalSettings::DEFAULT_LINK_TTL,
        default_time_zone: "Asia/Taipei".into(),
        http_timeout: Duration::from_secs(10),
    }
}

fn gdrive_settings(mock: &Url) -> GdriveSettings {
    GdriveSettings {
        public_url: Url::parse(PUBLIC_URL).unwrap(),
        client_id: "cid.apps.googleusercontent.com".into(),
        client_secret: SecretString::new(SECRET_GOOGLE),
        api_key: "key".into(),
        project_number: "1".into(),
        link_signing_key: SecretString::new(SECRET_LINK),
        master_key: master_key(),
        endpoints: agents_connector_gdrive::GoogleEndpoints::under(mock),
        link_ttl: GdriveSettings::DEFAULT_LINK_TTL,
        max_file_bytes: GdriveSettings::DEFAULT_MAX_FILE_BYTES,
        max_read_chars: GdriveSettings::DEFAULT_MAX_READ_CHARS,
        http_timeout: Duration::from_secs(10),
    }
}

/// A tool whose implementation is supplied after the platform is assembled
/// (the connectors need the platform's store). Name and definition come from
/// an identical prototype.
struct LateTool {
    proto: Arc<dyn Tool>,
    real: Arc<OnceLock<Vec<Arc<dyn Tool>>>>,
}

#[async_trait::async_trait]
impl Tool for LateTool {
    fn name(&self) -> &str {
        self.proto.name()
    }
    fn definition(&self) -> Value {
        self.proto.definition()
    }
    fn uses_sandbox(&self) -> bool {
        self.proto.uses_sandbox()
    }
    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        let real = self
            .real
            .get()
            .expect("real tools set")
            .iter()
            .find(|t| t.name() == self.proto.name())
            .expect("same tool set")
            .clone();
        real.call(ctx, input).await
    }
}

type Cell = Arc<OnceLock<Vec<Arc<dyn Tool>>>>;

fn late(proto: Vec<Arc<dyn Tool>>) -> (Vec<Arc<dyn Tool>>, Cell) {
    let cell: Cell = Arc::new(OnceLock::new());
    let tools = proto
        .into_iter()
        .map(|p| {
            Arc::new(LateTool {
                proto: p,
                real: cell.clone(),
            }) as Arc<dyn Tool>
        })
        .collect();
    (tools, cell)
}

// ------------------------------------------------------------------ rig

struct Rig {
    plat: Plat,
    mock: Mock,
    gcal: Gcal,
    web: String,
    http: reqwest::Client,
}

impl Rig {
    async fn new(agents: String) -> Self {
        let (mock, mock_url) = start_mock().await;
        let proto_store = Store::open_in_memory().await.unwrap();
        let (gcal_tools, gcal_cell) = late(
            Gcal::new(gcal_settings(&mock_url), proto_store.clone())
                .unwrap()
                .tools(),
        );
        let (gdrive_tools, gdrive_cell) = late(
            Gdrive::new(gdrive_settings(&mock_url), proto_store)
                .unwrap()
                .tools(),
        );
        let plat = Plat::with(Opts {
            agents,
            gcal_tools: Some(gcal_tools),
            github_tools: None,
            gdrive_tools: Some(gdrive_tools),
            ..Opts::default()
        })
        .await;
        let gcal = Gcal::new(gcal_settings(&mock_url), plat.store.clone()).unwrap();
        let gdrive = Gdrive::new(gdrive_settings(&mock_url), plat.store.clone()).unwrap();
        assert!(gcal_cell.set(gcal.tools()).is_ok());
        assert!(gdrive_cell.set(gdrive.tools()).is_ok());
        let web = serve(gcal.router()).await;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self {
            plat,
            mock,
            gcal,
            web,
            http,
        }
    }

    async fn stored(&self, slug: &str) -> AgentDefinition {
        self.plat
            .store
            .tenant(TEST_TENANT_ID)
            .agent_record_by_slug(&aid(slug))
            .await
            .unwrap()
            .unwrap()
            .definition
    }

    async fn agent_store(&self, slug: &str) -> agents_store::AgentStore {
        let key = self.plat.spec(slug).key;
        self.plat
            .store
            .tenant(TEST_TENANT_ID)
            .agent(key)
            .await
            .unwrap()
    }

    async fn has_calendar_credential(&self, slug: &str) -> bool {
        self.agent_store(slug)
            .await
            .has_calendar_credential()
            .await
            .unwrap()
    }

    /// Calls a tool the runner offers to `slug` (panics when not offered).
    async fn call(&self, slug: &str, tool: &str, input: Value) -> ToolOutput {
        let spec: AgentSpec = self.plat.spec(slug);
        let tools = self
            .plat
            .asm
            .runner
            .tools_for(&spec, &RunKind::Scheduled)
            .await;
        let t = tools
            .iter()
            .find(|t| t.name() == tool)
            .unwrap_or_else(|| panic!("{tool} not offered to {slug}"));
        let fake = FakeToolSandbox::new();
        let lazy = LazySandbox::new(
            Arc::new(fake),
            spec.clone(),
            RunId::new(),
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent: &spec,
            run_id: RunId::new(),
            conversation_id: None,
            sandbox: &lazy,
            max_result_bytes: 1 << 20,
        };
        t.call(&ctx, input).await.unwrap()
    }

    /// Follows a console connect `link` through Google (mock) with
    /// authorization `code`; returns the callback status and its Location.
    async fn complete(&self, link: &Url, code: &str) -> (StatusCode, String) {
        let local = format!(
            "{}{}?{}",
            self.web,
            link.path(),
            link.query().unwrap_or_default()
        );
        let resp = self.http.get(&local).send().await.unwrap();
        assert!(
            resp.status().is_redirection(),
            "connect link → Google: {}",
            resp.status()
        );
        let authorize = Url::parse(
            resp.headers()
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
        )
        .unwrap();
        let scope = q(&authorize, "scope").unwrap_or_default();
        assert!(scope.contains(CALENDAR_APP_CREATED_SCOPE), "{scope}");
        assert!(!scope.contains("drive"), "{scope}");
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
        let state = q(&authorize, "state").expect("state");
        let mut cb = Url::parse(&format!("{}{CALLBACK_PATH}", self.web)).unwrap();
        cb.query_pairs_mut()
            .append_pair("state", &state)
            .append_pair("code", code);
        let resp = self
            .http
            .get(cb)
            .header(header::COOKIE, cookie)
            .send()
            .await
            .unwrap();
        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
        let location = resp
            .headers()
            .get(header::LOCATION)
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        (status, location)
    }

    /// Connects `slug` (whose `gcal` connector is enabled) the way the
    /// console does, then runs the OAuth flow; asserts it returns to the
    /// console reporting success.
    async fn connect_ok(&self, slug: &str, code: &str) {
        let back = format!("/console/w/{TEST_TENANT_ID}/agents/{slug}/google");
        let link = self
            .gcal
            .service()
            .console_connect_link(&self.plat.spec(slug), "member-9", &back)
            .await
            .unwrap();
        let (status, location) = self.complete(&link, code).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{location}");
        assert_eq!(location, format!("{back}?google=calendar-connected"));
    }
}

fn q(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn assert_no_secrets(text: &str) {
    for s in all_secrets() {
        assert!(!text.contains(s), "secret leaked: {text}");
    }
}

/// The `gcal_` tool names among `names`, sorted.
fn gcal_names(names: &[String]) -> Vec<String> {
    let mut v: Vec<String> = names
        .iter()
        .filter(|n| n.starts_with("gcal_"))
        .cloned()
        .collect();
    v.sort();
    v
}

fn sorted(v: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = v.iter().map(|s| (*s).to_owned()).collect();
    v.sort();
    v
}

// ------------------------------------------------------------------ config

const GOOGLE_NO_CAL: &str =
    "\n[google]\nclient_id = \"cid\"\napi_key = \"key\"\nproject_number = \"1\"\n";
const GOOGLE_CAL: &str =
    "\n[google]\nclient_id = \"cid\"\napi_key = \"key\"\nproject_number = \"1\"\ncalendar = true\n";

fn secrets(google: bool) -> Secrets {
    Secrets {
        discord_client_secret: None,
        google_client_secret: google.then(|| SECRET_GOOGLE.to_owned()),
        master_key: MASTER_KEY.into(),
        link_signing_key: SECRET_LINK.into(),
    }
}

/// The platform's Google connectors for a config with `extra` appended.
async fn connectors(extra: &str) -> GoogleConnectors {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    std::fs::write(
        &path,
        config_text(dir.path(), "run_timeout_secs = 30", extra, ""),
    )
    .unwrap();
    let config = Config::load(&path).unwrap();
    let store = Store::open_in_memory().await.unwrap();
    GoogleConnectors::from_config(&config, &secrets(config.google.is_some()), &store).unwrap()
}

async fn status_of(base: &str, path: &str) -> u16 {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(format!("{base}{path}"))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

// ================================================================== tests

// ------------------------------------------- D7: routes and tools follow the switch

#[tokio::test]
async fn calendar_false_mounts_no_calendar_routes_and_offers_no_gcal_tools() {
    for extra in ["", GOOGLE_NO_CAL] {
        let google = connectors(extra).await;
        assert!(google.gcal.is_none());
        let base = serve(google.public_router().into_router()).await;
        assert_eq!(
            status_of(&base, "/calendar/connect?t=x").await,
            404,
            "{extra:?}"
        );
        assert_eq!(
            status_of(&base, "/calendar/callback?state=x&code=y").await,
            404
        );
        if !extra.is_empty() {
            // Drive is still mounted with [google].
            assert_ne!(status_of(&base, "/drive/connect?t=x").await, 404);
        }

        let p = Plat::with(Opts {
            agents: format!(
                "{}{}",
                agent("alpha", "connectors = [\"gcal\"]"),
                agent("beta", "connectors = [\"gcal\", \"gdrive\"]")
            ),
            gcal_tools: google.gcal.as_ref().map(Gcal::tools),
            github_tools: None,
            gdrive_tools: google.gdrive.as_ref().map(Gdrive::tools),
            ..Opts::default()
        })
        .await;
        for slug in ["alpha", "beta"] {
            let names: Vec<String> = p
                .asm
                .runner
                .tools_for(&p.spec(slug), &RunKind::Scheduled)
                .await
                .iter()
                .map(|t| t.name().to_owned())
                .collect();
            assert!(gcal_names(&names).is_empty(), "{slug}: {names:?}");
        }
        // Nor in what the model is sent.
        p.bind("c", "alpha").await;
        p.fake.push_response(text_response("ok"));
        p.say("c", "t", "remind me tomorrow").await;
        assert!(gcal_names(&tool_names(&p.requests()[0])).is_empty());
    }
}

#[tokio::test]
async fn calendar_true_mounts_routes_and_offers_gcal_tools_only_to_gcal_agents() {
    let google = connectors(GOOGLE_CAL).await;
    assert!(google.gcal.is_some() && google.gdrive.is_some());
    let base = serve(google.public_router().into_router()).await;
    assert_ne!(status_of(&base, "/calendar/connect?t=x").await, 404);
    assert_ne!(status_of(&base, "/drive/connect?t=x").await, 404);

    let p = Plat::with(Opts {
        agents: format!(
            "{}{}{}",
            agent("alpha", "connectors = [\"gcal\"]"),
            agent("beta", ""),
            agent("gamma", "connectors = [\"gdrive\"]")
        ),
        gcal_tools: google.gcal.as_ref().map(Gcal::tools),
        github_tools: None,
        gdrive_tools: google.gdrive.as_ref().map(Gdrive::tools),
        ..Opts::default()
    })
    .await;
    let names = |slug: &'static str| {
        let p = &p;
        async move {
            p.asm
                .runner
                .tools_for(&p.spec(slug), &RunKind::Scheduled)
                .await
                .iter()
                .map(|t| t.name().to_owned())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(gcal_names(&names("alpha").await), sorted(&GCAL_TOOLS));
    assert!(gcal_names(&names("beta").await).is_empty());
    let gamma = names("gamma").await;
    assert!(gcal_names(&gamma).is_empty(), "{gamma:?}");
    assert!(gamma.iter().any(|n| n.starts_with("gdrive_")), "{gamma:?}");

    p.bind("ca", "alpha").await;
    p.bind("cb", "beta").await;
    p.fake.push_response(text_response("ok"));
    p.fake.push_response(text_response("ok"));
    p.say("ca", "t", "hi").await;
    p.say("cb", "t", "hi").await;
    let reqs = p.requests();
    assert_eq!(gcal_names(&tool_names(&reqs[0])).len(), GCAL_TOOLS.len());
    assert!(gcal_names(&tool_names(&reqs[1])).is_empty());
}

// ------------------------------------------- 撤銷 Calendar 授權 (不影響 Drive)

#[tokio::test]
async fn calendar_disconnect_keeps_drive_working_and_never_revokes_at_google() {
    let r = Rig::new(agent("both", "connectors = [\"gdrive\", \"gcal\"]")).await;
    // Drive was authorized earlier and has one file.
    let st = r.agent_store("both").await;
    st.save_drive_credential(
        &master_key(),
        &SecretString::new(DRIVE_REFRESH),
        &[DRIVE_SCOPE.to_owned()],
    )
    .await
    .unwrap();
    st.add_drive_file(
        DRIVE_FILE_ID,
        "notes.txt",
        "text/plain",
        DriveFileSource::Picked,
    )
    .await
    .unwrap();

    r.connect_ok("both", "cal-both").await;
    assert!(r.has_calendar_credential("both").await);
    // Connecting creates no calendar (gcal-multi-calendar D2); the agent
    // creates one when it needs it.
    assert!(st.agent_calendars().await.unwrap().is_empty());
    let made = r
        .call("both", "gcal_create_calendar", json!({"name": "Both"}))
        .await;
    assert!(!made.is_error, "{}", made.content);
    let cal = st.default_calendar().await.unwrap().unwrap();
    let ok = r.call("both", "gcal_list_events", json!({})).await;
    assert!(!ok.is_error, "{}", ok.content);
    let read = r
        .call(
            "both",
            "gdrive_read_file",
            json!({"file_id": DRIVE_FILE_ID}),
        )
        .await;
    assert!(
        !read.is_error && read.content.contains(DRIVE_TEXT),
        "{}",
        read.content
    );

    // The service-level disconnect (the console also turns the connector
    // off; that is the console backend's job, tested there).
    let before_def = r.stored("both").await;
    let done = r
        .gcal
        .service()
        .disconnect(&r.plat.spec("both"))
        .await
        .unwrap();
    assert!(done.had_credential);

    // Calendar credential gone, calendars kept (DB record and Google).
    assert!(!r.has_calendar_credential("both").await);
    assert_eq!(
        st.agent_calendars()
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.calendar_id)
            .collect::<Vec<_>>(),
        std::slice::from_ref(&cal.calendar_id)
    );
    assert!(r.mock.calendars().contains_key(&cal.calendar_id));
    // No revoke request reached Google.
    assert!(
        r.mock.revoke_requests().is_empty(),
        "{:?}",
        r.mock.revoke_requests()
    );
    // The connector setting itself is unchanged.
    assert_eq!(r.stored("both").await, before_def);

    // Calendar tools now point to the console search.
    let no = r.call("both", "gcal_list_events", json!({})).await;
    assert!(no.is_error, "{}", no.content);
    assert!(no.content.contains("Google services"), "{}", no.content);
    assert!(!no.content.contains("/calendar"), "{}", no.content);

    // Drive still works: credential, allow-list, and a live API call.
    assert!(st.has_drive_credential().await.unwrap());
    let list = r.call("both", "gdrive_list_files", json!({})).await;
    assert!(
        !list.is_error && list.content.contains(DRIVE_FILE_ID),
        "{}",
        list.content
    );
    let read = r
        .call(
            "both",
            "gdrive_read_file",
            json!({"file_id": DRIVE_FILE_ID}),
        )
        .await;
    assert!(
        !read.is_error && read.content.contains(DRIVE_TEXT),
        "{}",
        read.content
    );
    assert!(r.mock.revoke_requests().is_empty());

    // Disconnecting again reports there is nothing connected.
    let again = r
        .gcal
        .service()
        .disconnect(&r.plat.spec("both"))
        .await
        .unwrap();
    assert!(!again.had_credential);
    assert!(st.has_drive_credential().await.unwrap());
}

// ------------------------------------------- 尚未授權 (tool offered but unauthorized)

#[tokio::test]
async fn enabled_but_unauthorized_agent_calling_gcal_tool_is_pointed_to_the_console() {
    let r = Rig::new(agent("alpha", "connectors = [\"gcal\"]")).await;
    // Every gcal tool, called directly.
    for (tool, input) in [
        ("gcal_list_events", json!({})),
        (
            "gcal_create_event",
            json!({"summary": "繳電話費", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00"}),
        ),
        (
            "gcal_update_event",
            json!({"event_id": "evt1", "summary": "x"}),
        ),
        ("gcal_delete_event", json!({"event_id": "evt1"})),
    ] {
        let out = r.call("alpha", tool, input).await;
        assert!(out.is_error, "{tool}: {}", out.content);
        assert!(
            out.content.contains("Google services") && !out.content.contains("/calendar"),
            "{tool}: {}",
            out.content
        );
        assert_no_secrets(&out.content);
    }
    assert!(r.mock.calendars().is_empty(), "nothing created at Google");

    // Through a real chat run: the model sees the hint in the tool result.
    r.plat.bind("c", "alpha").await;
    r.plat
        .fake
        .push_response(tool_use_response(&[("tu1", "gcal_list_events", json!({}))]));
    r.plat
        .fake
        .push_response(text_response("please ask an admin"));
    r.plat.say("c", "t", "what is on my calendar?").await;
    let reqs = r.plat.requests();
    assert_eq!(reqs.len(), 2);
    assert!(tool_names(&reqs[0]).contains(&"gcal_list_events".to_owned()));
    let results = last_tool_results(&reqs[1]);
    assert_eq!(results.len(), 1);
    let text = tool_result_text(&results[0]);
    assert!(text.contains("Google services"), "{text}");
    assert_eq!(results[0]["is_error"], json!(true), "{}", results[0]);
}
