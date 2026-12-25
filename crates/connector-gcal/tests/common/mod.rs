//! Test harness: a local mock of Google's OAuth and Calendar endpoints, and a
//! `Gcal` instance pointed at it.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use agents_connector_gcal::{CALENDAR_APP_CREATED_SCOPE, Gcal, GcalSettings, GoogleEndpoints};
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
pub const CLIENT_SECRET: &str = "SECRET-CLIENT";
pub const TIME_ZONE: &str = "Asia/Taipei";
pub const DRIVE_FILE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";

/// Agents of the harness that have the `gcal` connector enabled.
pub const GCAL_AGENTS: [&str; 3] = ["agent-a", "agent-b", "agent-c"];

pub fn master_key_b64() -> String {
    STANDARD.encode([7u8; 32])
}

pub fn master_key() -> MasterKey {
    MasterKey::from_base64(&master_key_b64()).unwrap()
}

pub fn agent(id: &str) -> AgentId {
    AgentId::new(id).unwrap()
}

/// Key of a harness agent (test tenant, derived from the slug).
pub fn key_of(id: &str) -> agents_core::AgentKey {
    agents_core::AgentKey::derive(agents_core::testing::TEST_TENANT_ID, &agent(id))
}

/// Display name of a harness agent (contains HTML metacharacters on purpose).
pub fn display_name(id: &str) -> String {
    match id {
        "agent-a" => "Helper <A> & Co".to_owned(),
        other => format!("Agent {other}"),
    }
}

/// Default calendar name of a harness agent (`{product} · {display name}`).
#[allow(dead_code)]
pub fn default_name(id: &str) -> String {
    agents_web::console::default_calendar_name(&display_name(id), id)
}

/// Harness agents (test tenant): `agent-a` has `gcal` and `gdrive`,
/// `agent-b`/`agent-c` have `gcal`; any other id yields a spec without
/// connectors.
pub fn spec(id: &str) -> agents_core::AgentSpec {
    let mut spec = agents_core::testing::agent_spec(id);
    spec.name = display_name(id);
    if id == "agent-a" {
        spec.connectors = vec!["gdrive".to_owned(), "gcal".to_owned()];
    } else if GCAL_AGENTS.contains(&id) {
        spec.connectors = vec!["gcal".to_owned()];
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

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    pub fn is_calendar(&self) -> bool {
        self.path.contains("/calendar/v3/")
    }

    pub fn is_revoke(&self) -> bool {
        self.path.ends_with("/revoke")
    }
}

#[derive(Debug, Clone)]
pub struct MockCalendar {
    pub summary: String,
    pub time_zone: String,
    /// Event id → event resource.
    pub events: BTreeMap<String, Value>,
}

#[derive(Default)]
pub struct MockState {
    pub requests: Vec<Recorded>,
    /// Refresh tokens Google considers revoked (→ `invalid_grant`).
    pub revoked: HashSet<String>,
    /// Live access token → the refresh token (grant) it belongs to.
    pub access: HashMap<String, String>,
    /// Every refresh token ever issued.
    pub refresh_issued: Vec<String>,
    /// Every access token ever issued.
    pub access_issued: Vec<String>,
    /// `expires_in` of issued access tokens.
    pub expires_in: u64,
    pub issued: u64,
    /// Calendar id → calendar.
    pub calendars: BTreeMap<String, MockCalendar>,
    /// Calendars that exist but answer 403 (e.g. created by another
    /// account or OAuth client).
    pub forbidden: HashSet<String>,
    /// Calendars whose every request answers 403 `rateLimitExceeded`.
    pub rate_limited: HashSet<String>,
    pub created_calendars: u64,
    pub created_events: u64,
    /// Every Calendar API call answers 503.
    pub calendar_api_fails: bool,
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

    pub fn calendar_requests(&self) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.is_calendar())
            .collect()
    }

    /// `POST calendars` requests (calendar creations).
    pub fn calendar_inserts(&self) -> Vec<Recorded> {
        self.calendar_requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/calendar/v3/calendars"))
            .collect()
    }

    pub fn revoke_requests(&self) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.is_revoke())
            .collect()
    }

    pub fn token_requests(&self, grant_type: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| {
                r.path.ends_with("/token")
                    && r.form().get("grant_type").map(String::as_str) == Some(grant_type)
            })
            .collect()
    }

    pub fn calendar(&self, id: &str) -> Option<MockCalendar> {
        self.state().calendars.get(id).cloned()
    }

    /// Simulate the user deleting a calendar in Google Calendar.
    pub fn delete_calendar(&self, id: &str) {
        self.state().calendars.remove(id);
    }

    /// Make a calendar answer 403 (another account / client).
    pub fn forbid_calendar(&self, id: &str) {
        self.state().forbidden.insert(id.to_owned());
    }

    /// Make every request on a calendar answer 403 `rateLimitExceeded`.
    pub fn rate_limit_calendar(&self, id: &str) {
        self.state().rate_limited.insert(id.to_owned());
    }

    /// Calendars (`id`, summary) the mock Google account has, by id.
    pub fn calendars(&self) -> Vec<(String, String)> {
        self.state()
            .calendars
            .iter()
            .map(|(id, c)| (id.clone(), c.summary.clone()))
            .collect()
    }

    /// Put a calendar into the mock Google account directly (as if the app
    /// had created it earlier); returns its id.
    pub fn add_calendar(&self, summary: &str) -> String {
        let mut s = self.state();
        s.created_calendars += 1;
        let id = format!("cal{}@group.calendar.google.com", s.created_calendars);
        s.calendars.insert(
            id.clone(),
            MockCalendar {
                summary: summary.to_owned(),
                time_zone: TIME_ZONE.to_owned(),
                events: BTreeMap::new(),
            },
        );
        id
    }

    /// Put an event resource on a mock calendar directly; returns its id.
    pub fn add_event(&self, calendar_id: &str, mut event: Value) -> String {
        let mut s = self.state();
        s.created_events += 1;
        let eid = format!("evt{}", s.created_events);
        event["id"] = json!(eid);
        event["status"] = json!("confirmed");
        s.calendars
            .get_mut(calendar_id)
            .expect("mock calendar exists")
            .events
            .insert(eid.clone(), event);
        eid
    }

    /// Requests that touch the calendar `id` (its own path or its events).
    pub fn requests_on(&self, id: &str) -> Vec<Recorded> {
        self.calendar_requests()
            .into_iter()
            .filter(|r| r.path.split('/').any(|seg| percent_decode(seg) == id))
            .collect()
    }

    /// Every access/refresh token value the mock has handed out, plus the
    /// OAuth client secret: none of these may ever reach a model or agent.
    pub fn all_secrets(&self) -> Vec<String> {
        let s = self.state();
        let mut out: Vec<String> = s
            .access_issued
            .iter()
            .chain(s.refresh_issued.iter())
            .cloned()
            .collect();
        out.push(CLIENT_SECRET.to_owned());
        out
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

fn api_err(status: StatusCode, message: &str) -> Response {
    json_resp(
        status,
        json!({ "error": { "code": status.as_u16(), "message": message } }),
    )
}

/// Google's v3 error format with one `errors[].reason`.
fn api_err_reason(status: StatusCode, message: &str, reason: &str) -> Response {
    json_resp(
        status,
        json!({ "error": {
            "code": status.as_u16(),
            "message": message,
            "errors": [{ "domain": "global", "reason": reason, "message": message }]
        } }),
    )
}

fn calendar_json(id: &str, c: &MockCalendar) -> Value {
    json!({
        "kind": "calendar#calendar",
        "id": id,
        "summary": c.summary,
        "timeZone": c.time_zone,
    })
}

/// Shallow JSON merge (PATCH semantics for the fields the tools send).
fn merge(target: &mut Value, patch: &Value) {
    if let (Some(t), Some(p)) = (target.as_object_mut(), patch.as_object()) {
        for (k, v) in p {
            t.insert(k.clone(), v.clone());
        }
    }
}

/// The token endpoint. Authorization codes steer the response:
/// `bad*` → `invalid_grant`; `noscope*` → only `drive.file` granted;
/// `norefresh*` → no refresh token; `widescope*` → calendar.app.created plus
/// another scope.
fn token_endpoint(s: &mut MockState, rec: &Recorded) -> Response {
    let form = rec.form();
    let (grant, code) = match form.get("grant_type").map(String::as_str) {
        Some("authorization_code") => {
            let code = form.get("code").cloned().unwrap_or_default();
            if code.starts_with("bad") || !form.contains_key("code_verifier") {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "invalid_grant" }));
            }
            (refresh_for(&code), Some(code))
        }
        Some("refresh_token") => {
            let r = form.get("refresh_token").cloned().unwrap_or_default();
            if s.revoked.contains(&r) || !s.refresh_issued.contains(&r) {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "invalid_grant", "error_description": "Token has been expired or revoked." }),
                );
            }
            (r, None)
        }
        _ => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                json!({ "error": "unsupported_grant_type" }),
            );
        }
    };
    if form.get("client_secret").map(String::as_str) != Some(CLIENT_SECRET)
        || form.get("client_id").map(String::as_str) != Some(CLIENT_ID)
    {
        return json_resp(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "invalid_client" }),
        );
    }
    let code = code.unwrap_or_default();
    let scope = if code.starts_with("noscope") {
        DRIVE_FILE_SCOPE.to_owned()
    } else if code.starts_with("widescope") {
        format!("{CALENDAR_APP_CREATED_SCOPE} {DRIVE_FILE_SCOPE}")
    } else {
        CALENDAR_APP_CREATED_SCOPE.to_owned()
    };
    s.issued += 1;
    let access = format!("ya29.ACCESS-{}", s.issued);
    s.access.insert(access.clone(), grant.clone());
    s.access_issued.push(access.clone());
    let mut out = json!({
        "access_token": access,
        "expires_in": s.expires_in,
        "scope": scope,
        "token_type": "Bearer",
    });
    if form["grant_type"] == "authorization_code" && !code.starts_with("norefresh") {
        if !s.refresh_issued.contains(&grant) {
            s.refresh_issued.push(grant.clone());
        }
        out["refresh_token"] = json!(grant);
    }
    json_resp(StatusCode::OK, out)
}

fn calendar_api(s: &mut MockState, method: &Method, segs: &[&str], rec: &Recorded) -> Response {
    let q = rec.query_map();
    match (method.clone(), segs) {
        (Method::POST, ["calendars"]) => {
            let body = rec.json();
            let Some(summary) = body["summary"].as_str() else {
                return api_err(StatusCode::BAD_REQUEST, "Missing summary.");
            };
            s.created_calendars += 1;
            let id = format!("cal{}@group.calendar.google.com", s.created_calendars);
            let cal = MockCalendar {
                summary: summary.to_owned(),
                time_zone: body["timeZone"].as_str().unwrap_or("UTC").to_owned(),
                events: BTreeMap::new(),
            };
            let out = calendar_json(&id, &cal);
            s.calendars.insert(id, cal);
            json_resp(StatusCode::OK, out)
        }
        (_, ["calendars", id, ..]) if s.rate_limited.contains(*id) => api_err_reason(
            StatusCode::FORBIDDEN,
            "Rate Limit Exceeded",
            "rateLimitExceeded",
        ),
        (_, ["calendars", id, ..]) if s.forbidden.contains(*id) => {
            api_err_reason(StatusCode::FORBIDDEN, "Forbidden", "forbidden")
        }
        (Method::GET, ["calendars", id]) => match s.calendars.get(*id) {
            Some(c) => json_resp(StatusCode::OK, calendar_json(id, c)),
            None => api_err(StatusCode::NOT_FOUND, "Not Found"),
        },
        (Method::PATCH, ["calendars", id]) => {
            let summary = rec.json()["summary"].as_str().map(str::to_owned);
            match s.calendars.get_mut(*id) {
                Some(c) => {
                    if let Some(summary) = summary {
                        c.summary = summary;
                    }
                    let out = calendar_json(id, c);
                    json_resp(StatusCode::OK, out)
                }
                None => api_err(StatusCode::NOT_FOUND, "Not Found"),
            }
        }
        (Method::GET, ["calendars", id, "events"]) => {
            let Some(c) = s.calendars.get(*id) else {
                return api_err(StatusCode::NOT_FOUND, "Not Found");
            };
            let needle = q.get("q").map(|n| n.to_lowercase());
            let items: Vec<Value> = c
                .events
                .values()
                .filter(|e| match &needle {
                    Some(n) => e["summary"]
                        .as_str()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(n),
                    None => true,
                })
                .cloned()
                .collect();
            let mut out =
                json!({ "kind": "calendar#events", "timeZone": c.time_zone, "items": items });
            // Honour maxResults like Google: more → a nextPageToken.
            if let Some(max) = q.get("maxResults").and_then(|m| m.parse::<usize>().ok())
                && items.len() > max
            {
                out["items"] = json!(items[..max].to_vec());
                out["nextPageToken"] = json!("next");
            }
            json_resp(StatusCode::OK, out)
        }
        (Method::POST, ["calendars", id, "events"]) => {
            s.created_events += 1;
            let eid = format!("evt{}", s.created_events);
            let Some(c) = s.calendars.get_mut(*id) else {
                return api_err(StatusCode::NOT_FOUND, "Not Found");
            };
            let mut ev = rec.json();
            if !ev.is_object() {
                return api_err(StatusCode::BAD_REQUEST, "Invalid event.");
            }
            ev["id"] = json!(eid);
            ev["htmlLink"] = json!(format!("https://calendar.google.com/event?eid={eid}"));
            ev["status"] = json!("confirmed");
            c.events.insert(eid, ev.clone());
            json_resp(StatusCode::OK, ev)
        }
        (Method::PATCH, ["calendars", id, "events", eid]) => {
            let Some(c) = s.calendars.get_mut(*id) else {
                return api_err(StatusCode::NOT_FOUND, "Not Found");
            };
            let Some(ev) = c.events.get_mut(*eid) else {
                return api_err(StatusCode::NOT_FOUND, "Not Found");
            };
            merge(ev, &rec.json());
            let out = ev.clone();
            json_resp(StatusCode::OK, out)
        }
        (Method::DELETE, ["calendars", id, "events", eid]) => {
            let Some(c) = s.calendars.get_mut(*id) else {
                return api_err(StatusCode::NOT_FOUND, "Not Found");
            };
            match c.events.remove(*eid) {
                Some(_) => StatusCode::NO_CONTENT.into_response(),
                None => api_err(StatusCode::GONE, "Resource has been deleted"),
            }
        }
        _ => api_err(StatusCode::NOT_FOUND, "no such endpoint"),
    }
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
    let mut s = mock.state();
    s.requests.push(rec.clone());
    let path = rec.path.strip_prefix("/g/").unwrap_or(&rec.path).to_owned();

    if path == "authorize" {
        return StatusCode::OK.into_response();
    }
    if path == "token" && method == Method::POST {
        return token_endpoint(&mut s, &rec);
    }
    if path == "revoke" && method == Method::POST {
        let token = rec.form().get("token").cloned().unwrap_or_default();
        s.revoked.insert(token.clone());
        s.access.retain(|_, r| *r != token);
        return StatusCode::OK.into_response();
    }

    // Calendar API: bearer access token required.
    let bearer = auth
        .as_deref()
        .and_then(|a| a.strip_prefix("Bearer "))
        .unwrap_or_default();
    if !s.access.contains_key(bearer) {
        return api_err(StatusCode::UNAUTHORIZED, "Invalid Credentials");
    }
    if s.calendar_api_fails {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "Backend Error");
    }
    let Some(rest) = path.strip_prefix("calendar/v3/") else {
        return api_err(StatusCode::NOT_FOUND, "no such endpoint");
    };
    let segments: Vec<String> = rest.split('/').map(percent_decode).collect();
    let segs: Vec<&str> = segments.iter().map(String::as_str).collect();
    calendar_api(&mut s, &method, &segs, &rec)
}

pub fn percent_decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", s.replace('+', "%2B")).as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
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

pub fn settings(mock_url: &Url) -> GcalSettings {
    GcalSettings {
        public_url: Url::parse(PUBLIC_URL).unwrap(),
        client_id: CLIENT_ID.into(),
        client_secret: SecretString::new(CLIENT_SECRET),
        link_signing_key: SecretString::new(LINK_KEY),
        master_key: master_key(),
        endpoints: GoogleEndpoints::under(mock_url),
        link_ttl: GcalSettings::DEFAULT_LINK_TTL,
        default_time_zone: TIME_ZONE.into(),
        http_timeout: Duration::from_secs(10),
    }
}

pub struct Harness {
    pub mock: Mock,
    pub mock_url: Url,
    pub store: Store,
    pub gcal: Gcal,
    pub router: Router,
}

impl Harness {
    pub async fn start() -> Self {
        Self::with_store(Store::open_in_memory().await.unwrap()).await
    }

    pub async fn with_store(store: Store) -> Self {
        let specs: Vec<_> = GCAL_AGENTS.into_iter().map(spec).collect();
        agents_store::testing::register_test_agents(&store, &specs)
            .await
            .unwrap();
        let (mock, mock_url) = start_mock().await;
        let gcal = Gcal::new(settings(&mock_url), store.clone()).unwrap();
        let router = gcal.router();
        Self {
            mock,
            mock_url,
            store,
            gcal,
            router,
        }
    }

    /// The same platform after a restart: same store and Google, empty
    /// in-memory token cache.
    pub fn restart(&mut self) {
        self.gcal = Gcal::new(settings(&self.mock_url), self.store.clone()).unwrap();
        self.router = self.gcal.router();
    }

    /// `id`'s own store (test tenant).
    pub async fn agent_store(&self, id: &str) -> agents_store::AgentStore {
        self.store
            .tenant(agents_core::testing::TEST_TENANT_ID)
            .agent(key_of(id))
            .await
            .unwrap()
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

    /// A calendar `summary` that exists in the mock Google account and is
    /// recorded for agent `id` (as if the agent had created it); returns its
    /// id.
    pub async fn record_calendar(&self, id: &str, summary: &str) -> String {
        let cal = self.mock.add_calendar(summary);
        let out = self
            .agent_store(id)
            .await
            .insert_agent_calendar(&cal, summary)
            .await
            .unwrap();
        assert!(
            matches!(out, agents_store::CalendarInsert::Inserted { .. }),
            "{out:?}"
        );
        cal
    }

    /// `id`'s recorded calendars, oldest first.
    pub async fn calendars_of(&self, id: &str) -> Vec<agents_store::AgentCalendar> {
        self.agent_store(id).await.agent_calendars().await.unwrap()
    }

    /// A fresh `/calendar connect` link for `id`.
    pub async fn connect_link(&self, id: &str) -> Url {
        self.gcal
            .service()
            .connect_link(&spec(id), "discord-user-1")
            .await
            .unwrap()
    }

    /// Open a `/calendar connect` link: returns the Google authorize URL and
    /// the state cookie (`name=value`) the browser received.
    pub async fn start_connect(&self, id: &str) -> (Url, String) {
        let link = self.connect_link(id).await;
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

    /// The callback URL Google would redirect to.
    pub fn callback_url(state: &str, code: &str) -> Url {
        let mut cb = Url::parse(PUBLIC_URL)
            .unwrap()
            .join("/calendar/callback")
            .unwrap();
        cb.query_pairs_mut()
            .append_pair("state", state)
            .append_pair("code", code);
        cb
    }

    /// Run the whole OAuth flow for `id` with authorization `code`; returns
    /// the callback response.
    pub async fn connect(&self, id: &str, code: &str) -> Response {
        let (authorize, cookie) = self.start_connect(id).await;
        let state = query(&authorize, "state").unwrap();
        self.get(Self::callback_url(&state, code).as_str(), Some(&cookie))
            .await
    }

    /// Like [`Self::connect`], asserting success; returns the done page.
    pub async fn connect_ok(&self, id: &str, code: &str) -> String {
        let resp = self.connect(id, code).await;
        let status = resp.status();
        let body = body_string(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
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
