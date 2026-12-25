//! Black-box harness for the security-hardening web acceptance tests: a real
//! bound `WebServer` on 127.0.0.1:0, driven over TCP with reqwest or raw
//! sockets, plus a console built from fakes (mock Discord API) mounted
//! through `PublicRouter`.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_channel_discord::{BotConnectionState, BotRegistrar, BotStatusView};
use agents_core::config::{RateLimitsConfig, TenantsConfig};
use agents_core::{AgentId, AgentSpec, ResourceLimits, TenantId};
use agents_store::{MasterKey, SecretString, Store, StoreError};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agents_web::console::{
    BotStatusSource, ConsoleDeps, ConsoleEvent, DiscordOAuth, ModelFamily, ModelOption, ModelPrice,
    SystemClock, TenantEventSink,
};
use agents_web::{PublicRouter, WebServer, WebSettings};
use async_trait::async_trait;
use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use tokio::sync::oneshot;

pub const ORIGIN: &str = "https://console.test";
pub const CLIENT_SECRET: &str = "sh-client-secret-91ab";
pub const SESSION_COOKIE: &str = "__Host-agents_session";
pub const ALICE: &str = "300000000000000001";
pub const MODEL: &str = "claude-sonnet-5-5";

/// The agentsd prefixes for the unauthenticated per-IP limit.
pub fn agentsd_prefixes() -> Vec<String> {
    vec![
        "/console/login".to_owned(),
        "/console/auth/".to_owned(),
        "/drive/".to_owned(),
        "/calendar/".to_owned(),
    ]
}

// ----- server ----------------------------------------------------------------

pub struct Srv {
    pub addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
}

impl Srv {
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for Srv {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
    }
}

pub async fn spawn(public: PublicRouter, settings: WebSettings) -> Srv {
    spawn_on("127.0.0.1:0", public, settings).await
}

pub async fn spawn_on(listen: &str, public: PublicRouter, settings: WebSettings) -> Srv {
    let server = WebServer::bind(listen, public, settings).await.unwrap();
    let addr = server.public_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .run(async move {
                let _ = rx.await;
            })
            .await
            .unwrap();
    });
    Srv {
        addr,
        stop: Some(tx),
    }
}

/// A manual monotonic clock for `WebSettings::now`.
#[derive(Clone)]
pub struct ManualClock(pub Arc<Mutex<Instant>>);

impl ManualClock {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }
    pub fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
    pub fn hook(&self) -> agents_web::edge::InstantClock {
        let c = self.0.clone();
        Arc::new(move || *c.lock().unwrap())
    }
}

/// A route counter: number of times a handler ran.
#[derive(Clone, Default)]
pub struct Counter(pub Arc<AtomicUsize>);

impl Counter {
    pub fn get(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
    pub fn hit(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

pub fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap()
}

#[derive(Debug, Clone)]
pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl Resp {
    pub async fn of(r: reqwest::Response) -> Self {
        let status = StatusCode::from_u16(r.status().as_u16()).unwrap();
        let mut headers = HeaderMap::new();
        for (k, v) in r.headers() {
            headers.append(
                header::HeaderName::from_bytes(k.as_str().as_bytes()).unwrap(),
                header::HeaderValue::from_bytes(v.as_bytes()).unwrap(),
            );
        }
        let body = r.text().await.unwrap_or_default();
        Self {
            status,
            headers,
            body,
        }
    }

    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .map(|v| v.to_str().unwrap().to_owned())
    }

    pub fn all(&self, name: &str) -> Vec<String> {
        self.headers
            .get_all(name)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect()
    }

    pub fn location(&self) -> String {
        self.header("location").unwrap_or_default()
    }

    pub fn csrf(&self) -> String {
        let m = "name=\"csrf\" value=\"";
        let s = self
            .body
            .find(m)
            .unwrap_or_else(|| panic!("no csrf field in page (status {})", self.status))
            + m.len();
        let e = self.body[s..].find('"').unwrap();
        self.body[s..s + e].to_owned()
    }
}

// ----- header checks ----------------------------------------------------------

/// Asserts the edge headers every public response must carry.
pub fn assert_edge_headers(r: &Resp, what: &str) {
    let hsts = r
        .header("strict-transport-security")
        .unwrap_or_else(|| panic!("{what}: no Strict-Transport-Security"));
    let lower = hsts.to_ascii_lowercase();
    let max_age: u64 = lower
        .split(';')
        .map(str::trim)
        .find_map(|d| d.strip_prefix("max-age="))
        .unwrap_or_else(|| panic!("{what}: HSTS without max-age: {hsts}"))
        .trim_matches('"')
        .parse()
        .unwrap_or_else(|_| panic!("{what}: HSTS max-age not a number: {hsts}"));
    assert!(
        max_age >= 31_536_000,
        "{what}: HSTS max-age {max_age} < 1 year"
    );
    assert!(
        lower.split(';').any(|d| d.trim() == "includesubdomains"),
        "{what}: HSTS without includeSubDomains: {hsts}"
    );
    assert_eq!(
        r.header("x-content-type-options")
            .map(|v| v.to_ascii_lowercase())
            .as_deref(),
        Some("nosniff"),
        "{what}: X-Content-Type-Options"
    );
    let rp = r
        .header("referrer-policy")
        .unwrap_or_else(|| panic!("{what}: no Referrer-Policy"));
    assert!(!rp.trim().is_empty(), "{what}: empty Referrer-Policy");
    let csps = r.all("content-security-policy");
    assert!(
        csps.iter()
            .any(|c| directive(c, "frame-ancestors")
                .is_some_and(|v| v.len() == 1 && v[0] == "'none'")),
        "{what}: no CSP with frame-ancestors 'none': {csps:?}"
    );
}

/// Sources of `name` in CSP `csp`, if the directive is present.
pub fn directive(csp: &str, name: &str) -> Option<Vec<String>> {
    csp.split(';').find_map(|d| {
        let mut parts = d.split_whitespace();
        let n = parts.next()?;
        n.eq_ignore_ascii_case(name)
            .then(|| parts.map(str::to_owned).collect())
    })
}

// ----- console ----------------------------------------------------------------

struct NoBots;
impl BotStatusSource for NoBots {
    fn status(&self, _tenant: TenantId) -> BotStatusView {
        BotStatusView {
            state: BotConnectionState::NotRegistered,
            guilds: vec![],
            last_close: None,
            connected_at: None,
        }
    }
}

struct NoEvents;
#[async_trait]
impl TenantEventSink for NoEvents {
    async fn emit(&self, _event: ConsoleEvent) -> Result<(), StoreError> {
        Ok(())
    }
}

struct NoEgress;
impl agents_core::sandbox::EgressStatusSource for NoEgress {
    fn egress_status(&self) -> agents_core::sandbox::EgressStatus {
        agents_core::sandbox::EgressStatus::default()
    }
}

struct OkKeys;
#[async_trait]
impl agents_web::console::ModelKeyValidator for OkKeys {
    async fn validate(
        &self,
        _provider: agents_store::KeyProvider,
        _key: &str,
    ) -> agents_web::console::KeyValidation {
        agents_web::console::KeyValidation::Valid
    }
}

/// Mock Discord OAuth: code → (user id, name).
#[derive(Clone, Default)]
pub struct Discord {
    pub codes: Arc<Mutex<HashMap<String, (String, String)>>>,
    pub token_calls: Arc<AtomicUsize>,
}

async fn d_token(
    axum::extract::State(d): axum::extract::State<Discord>,
    body: String,
) -> axum::response::Response {
    d.token_calls.fetch_add(1, Ordering::SeqCst);
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    let code = form.get("code").cloned().unwrap_or_default();
    if !d.codes.lock().unwrap().contains_key(&code) {
        return (StatusCode::BAD_REQUEST, "{\"error\":\"invalid_grant\"}").into_response();
    }
    axum::Json(serde_json::json!({
        "access_token": format!("sh-access-{code}"),
        "token_type": "Bearer",
        "expires_in": 604800,
        "refresh_token": format!("sh-refresh-{code}"),
        "scope": "identify",
    }))
    .into_response()
}

async fn d_me(
    axum::extract::State(d): axum::extract::State<Discord>,
    h: HeaderMap,
) -> axum::response::Response {
    let auth = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(code) = auth.strip_prefix("Bearer sh-access-") else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match d.codes.lock().unwrap().get(code) {
        Some((id, name)) => axum::Json(serde_json::json!({
            "id": id, "username": name.to_lowercase(), "global_name": name,
        }))
        .into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn spawn_discord(d: Discord) -> String {
    let app = Router::new()
        .route("/oauth2/token", axum::routing::post(d_token))
        .route("/users/@me", axum::routing::get(d_me))
        .with_state(d);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.unwrap();
    });
    format!("http://{addr}")
}

pub struct Console {
    pub router: Router,
    pub store: Store,
    pub directory: Arc<AgentDirectory>,
    pub discord: Discord,
    pub data: tempfile::TempDir,
}

impl Console {
    /// A console whose per-session write limit is `rate_limits`.
    pub async fn new(rate_limits: RateLimitsConfig) -> Self {
        let store = Store::open_in_memory().await.unwrap();
        let data = tempfile::tempdir().unwrap();
        let directory = Arc::new(
            AgentDirectory::load(
                store.clone(),
                DirectoryConfig {
                    data_dir: data.path().to_path_buf(),
                    default_resources: ResourceLimits::default(),
                },
            )
            .await
            .unwrap(),
        );
        let discord = Discord::default();
        let api = spawn_discord(discord.clone()).await;
        let clock: Arc<dyn agents_web::console::Clock> = Arc::new(SystemClock);
        let scheduler = agents_web::console::standalone::scheduler(
            store.clone(),
            directory.clone(),
            clock.clone(),
            agents_scheduler::SchedulerSettings::default(),
        );
        let mut oauth = DiscordOAuth::new("sh-client-id", SecretString::new(CLIENT_SECRET));
        oauth.api_base = api.clone();
        let registrar =
            BotRegistrar::new(store.clone(), MasterKey::from_bytes(&[5u8; 32]).unwrap())
                .with_api_base(api);
        let deps = ConsoleDeps {
            store: store.clone(),
            public_url: ORIGIN.parse().unwrap(),
            oauth,
            line_login: None,
            support_url: None,
            tenants: TenantsConfig {
                max_resources: ResourceLimits {
                    cpus: 2.0,
                    memory_mb: 2048,
                    pids: 512,
                },
                ..TenantsConfig::default()
            },
            models: vec![ModelOption {
                id: MODEL.into(),
                family: ModelFamily::Claude,
                platform_price: Some(ModelPrice {
                    input_per_mtok_micros: 3_000_000,
                    output_per_mtok_micros: 15_000_000,
                }),
            }],
            platform: agents_core::PlatformModel {
                model: MODEL.into(),
                effort: agents_core::agent::Effort::Medium,
            },
            master_key: MasterKey::from_bytes(&[5u8; 32]).unwrap(),
            key_validator: Arc::new(OkKeys),
            gdrive_enabled: false,
            gcal_enabled: false,
            github: None,
            image_platform_key: false,
            google: None,
            line: None,
            directory: directory.clone(),
            bot_status: Arc::new(NoBots),
            registrar: Arc::new(registrar),
            events: Arc::new(NoEvents),
            clock,
            egress: Arc::new(NoEgress),
            scheduler,
            rate_limits,
            security_log: None,
            testing_sessions: false,
            chat: None,
        };
        Self {
            router: agents_web::console::router(deps),
            store,
            directory,
            discord,
            data,
        }
    }

    pub async fn ws(&self, name: &str, owner: &str) -> TenantId {
        self.store
            .operator()
            .create_tenant(name, owner)
            .await
            .unwrap()
            .id
    }

    pub fn agent(&self, ws: TenantId, slug: &str) -> Option<AgentSpec> {
        self.directory.by_slug(ws, &AgentId::new(slug).unwrap())
    }
}

/// A cookie-keeping browser talking to a real server over TCP.
pub struct Browser {
    pub http: reqwest::Client,
    pub base: String,
    pub cookies: BTreeMap<String, String>,
    /// Extra headers on every request (e.g. `CF-Connecting-IP`).
    pub extra: Vec<(String, String)>,
}

impl Browser {
    pub fn new(srv: &Srv) -> Self {
        Self {
            http: http(),
            base: srv.url(""),
            cookies: BTreeMap::new(),
            extra: Vec::new(),
        }
    }

    fn absorb(&mut self, r: &Resp) {
        for c in r.all("set-cookie") {
            let first = c.split(';').next().unwrap();
            let (k, v) = first.split_once('=').unwrap();
            if v.is_empty() || c.contains("Max-Age=0") {
                self.cookies.remove(k.trim());
            } else {
                self.cookies.insert(k.trim().to_owned(), v.to_owned());
            }
        }
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut b = self.http.request(method, format!("{}{}", self.base, path));
        if !self.cookies.is_empty() {
            let c = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            b = b.header("cookie", c);
        }
        for (k, v) in &self.extra {
            b = b.header(k.as_str(), v.as_str());
        }
        b
    }

    pub async fn get(&mut self, path: &str) -> Resp {
        let r = Resp::of(self.req(reqwest::Method::GET, path).send().await.unwrap()).await;
        self.absorb(&r);
        r
    }

    /// POST a urlencoded form from the console origin with `csrf`.
    pub async fn post(&mut self, path: &str, csrf: &str, fields: &[(&str, &str)]) -> Resp {
        let mut all = vec![("csrf", csrf)];
        all.extend_from_slice(fields);
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(all)
            .finish();
        let r = Resp::of(
            self.req(reqwest::Method::POST, path)
                .header("content-type", "application/x-www-form-urlencoded")
                .header("origin", ORIGIN)
                .body(body)
                .send()
                .await
                .unwrap(),
        )
        .await;
        self.absorb(&r);
        r
    }

    pub async fn submit(&mut self, page: &str, path: &str, fields: &[(&str, &str)]) -> Resp {
        let p = self.get(page).await;
        assert_eq!(p.status, StatusCode::OK, "GET {page}: {}", p.body);
        let csrf = p.csrf();
        self.post(path, &csrf, fields).await
    }

    /// Full sign-in through the mock Discord.
    pub async fn sign_in(&mut self, c: &Console, user: &str, name: &str) {
        let page = self.get("/console/login").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let r = self.post("/console/auth/discord", &page.csrf(), &[]).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        let u = url::Url::parse(&r.location()).unwrap();
        let state = u
            .query_pairs()
            .find(|(k, _)| k == "state")
            .expect("state in authorize URL")
            .1
            .into_owned();
        let code = format!("sh-code-{}", uuid::Uuid::new_v4().simple());
        c.discord
            .codes
            .lock()
            .unwrap()
            .insert(code.clone(), (user.into(), name.into()));
        let r = self
            .get(&format!("/console/auth/callback?code={code}&state={state}"))
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "login failed: {}", r.body);
        assert!(
            self.cookies.contains_key(SESSION_COOKIE),
            "no session cookie"
        );
    }
}

pub fn agent_form<'a>(
    name: &'a str,
    slug: &'a str,
    instructions: &'a str,
) -> Vec<(&'a str, &'a str)> {
    vec![
        ("name", name),
        ("slug", slug),
        ("model", MODEL),
        ("effort", "medium"),
        ("instructions", instructions),
        ("network", "none"),
    ]
}
