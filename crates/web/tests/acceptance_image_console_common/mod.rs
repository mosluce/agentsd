//! (Copy of acceptance_mt3_common with image-generation options.)
//! Shared black-box harness for the console acceptance tests (track F,
//! round 1): a mock Discord API, a fake bot-status source, a recording
//! event sink, a manual clock and a cookie-keeping browser driving the
//! public `agents_web::console::router`.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use agents_channel_discord::{BotConnectionState, BotGuild, BotRegistrar, BotStatusView};
use agents_core::config::TenantsConfig;
use agents_core::{AgentId, AgentSpec, ResourceLimits, TenantId, TenantRole};
use agents_store::{MasterKey, SecretString, Store, StoreError};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agents_web::console::{
    BotStatusSource, Clock, ConsoleDeps, ConsoleEvent, DiscordOAuth, ModelFamily, ModelOption,
    ModelPrice, TenantEventSink, router,
};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::IntoResponse;
use chrono::{DateTime, Duration, Utc};
use tower::ServiceExt;

pub const ORIGIN: &str = "https://console.test";
pub const CLIENT_SECRET: &str = "acc-client-secret-6f1e2d3c4b5a";
pub const SESSION_COOKIE: &str = "__Host-agents_session";
pub const PRE_COOKIE: &str = "__Host-agents_pre";

pub const ALICE: &str = "200000000000000001";
pub const BOB: &str = "200000000000000002";
pub const CAROL: &str = "200000000000000003";
pub const DAVE: &str = "200000000000000004";

/// Fake provider check: keys containing `BAD` are rejected, containing
/// `DOWN` cannot be checked; everything else is valid.
pub struct FakeKeyValidator;

#[async_trait::async_trait]
impl agents_web::console::ModelKeyValidator for FakeKeyValidator {
    async fn validate(
        &self,
        _provider: agents_store::KeyProvider,
        key: &str,
    ) -> agents_web::console::KeyValidation {
        use agents_web::console::KeyValidation;
        if key.contains("BAD") {
            KeyValidation::Invalid("the provider rejected the key (HTTP 401)".into())
        } else if key.contains("DOWN") {
            KeyValidation::Unavailable("the provider answered HTTP 503".into())
        } else {
            KeyValidation::Valid
        }
    }
}

pub const MODEL_A: &str = "claude-opus-5-5";
pub const MODEL_B: &str = "claude-sonnet-5-5";

// ----- fakes -----------------------------------------------------------------

pub struct TestClock(Mutex<DateTime<Utc>>);

impl TestClock {
    pub fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
    pub fn set(&self, t: DateTime<Utc>) {
        *self.0.lock().unwrap() = t;
    }
}

impl Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

#[derive(Default)]
pub struct Bots(pub Mutex<HashMap<TenantId, BotStatusView>>);

impl BotStatusSource for Bots {
    fn status(&self, tenant: TenantId) -> BotStatusView {
        self.0
            .lock()
            .unwrap()
            .get(&tenant)
            .cloned()
            .unwrap_or(BotStatusView {
                state: BotConnectionState::NotRegistered,
                guilds: vec![],
                last_close: None,
                connected_at: None,
            })
    }
}

#[derive(Default)]
pub struct Sink(pub Mutex<Vec<ConsoleEvent>>);

#[async_trait]
impl TenantEventSink for Sink {
    async fn emit(&self, event: ConsoleEvent) -> Result<(), StoreError> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

#[derive(Clone)]
pub struct FakeBot {
    pub user_id: String,
    pub username: String,
    pub app_id: String,
    pub intent: bool,
}

/// Mock Discord REST API.
#[derive(Clone, Default)]
pub struct Discord {
    /// OAuth code → (user id, display name).
    pub codes: Arc<Mutex<HashMap<String, (String, String)>>>,
    /// Bodies of token exchange requests.
    pub token_calls: Arc<Mutex<Vec<String>>>,
    /// Bot token → bot.
    pub bots: Arc<Mutex<HashMap<String, FakeBot>>>,
}

impl Discord {
    fn bot_of(&self, h: &HeaderMap) -> Option<FakeBot> {
        let v = h.get(header::AUTHORIZATION)?.to_str().ok()?;
        self.bots
            .lock()
            .unwrap()
            .get(v.strip_prefix("Bot ")?)
            .cloned()
    }
}

/// Access tokens handed out by the mock are derived from the code like this.
pub fn access_token_for(code: &str) -> String {
    format!("acc-oauth-access-{code}")
}

async fn d_token(
    axum::extract::State(d): axum::extract::State<Discord>,
    body: String,
) -> axum::response::Response {
    d.token_calls.lock().unwrap().push(body.clone());
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    let code = form.get("code").cloned().unwrap_or_default();
    let ok = form.get("client_secret").map(String::as_str) == Some(CLIENT_SECRET)
        && d.codes.lock().unwrap().contains_key(&code);
    if !ok {
        return (StatusCode::BAD_REQUEST, "{\"error\":\"invalid_grant\"}").into_response();
    }
    axum::Json(serde_json::json!({
        "access_token": access_token_for(&code),
        "token_type": "Bearer",
        "expires_in": 604800,
        "refresh_token": format!("acc-refresh-{code}"),
        "scope": "identify",
    }))
    .into_response()
}

async fn d_me(
    axum::extract::State(d): axum::extract::State<Discord>,
    h: HeaderMap,
) -> axum::response::Response {
    if let Some(b) = d.bot_of(&h) {
        return axum::Json(
            serde_json::json!({"id": b.user_id, "username": b.username, "bot": true}),
        )
        .into_response();
    }
    let auth = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(code) = auth.strip_prefix("Bearer acc-oauth-access-") else {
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

async fn d_app(
    axum::extract::State(d): axum::extract::State<Discord>,
    h: HeaderMap,
) -> axum::response::Response {
    match d.bot_of(&h) {
        Some(b) => axum::Json(serde_json::json!({
            "id": b.app_id,
            "flags": if b.intent { 1u64 << 19 } else { 0 },
        }))
        .into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn spawn_discord(d: Discord) -> String {
    let app = Router::new()
        .route("/oauth2/token", axum::routing::post(d_token))
        .route("/users/@me", axum::routing::get(d_me))
        .route("/applications/@me", axum::routing::get(d_app))
        .with_state(d);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.unwrap();
    });
    format!("http://{addr}")
}

// ----- harness ---------------------------------------------------------------

pub struct H {
    pub router: Router,
    pub store: Store,
    pub clock: Arc<TestClock>,
    pub bots: Arc<Bots>,
    pub discord: Discord,
    pub directory: Arc<AgentDirectory>,
    pub sink: Arc<Sink>,
    /// The platform's egress status the console sees (gvisor-sandbox D7);
    /// `Unchecked` unless a test changes it.
    pub egress: Arc<SwitchEgress>,
    /// The scheduler handed to the console (agent-schedules D6).
    pub scheduler: agents_scheduler::Scheduler,
    pub data: tempfile::TempDir,
}

/// Builds the console's scheduler from the harness parts.
pub type MakeScheduler =
    Box<dyn FnOnce(Store, Arc<AgentDirectory>, Arc<TestClock>) -> agents_scheduler::Scheduler>;

/// An egress status a test can change while the console runs.
#[derive(Default)]
pub struct SwitchEgress(pub Mutex<agents_core::sandbox::EgressStatus>);

impl SwitchEgress {
    pub fn set(&self, status: agents_core::sandbox::EgressStatus) {
        *self.0.lock().unwrap() = status;
    }
}

impl agents_core::sandbox::EgressStatusSource for SwitchEgress {
    fn egress_status(&self) -> agents_core::sandbox::EgressStatus {
        self.0.lock().unwrap().clone()
    }
}

/// Platform image-generation settings seen by the console.
#[derive(Default)]
pub struct ImageOpts {
    pub gdrive: bool,
    pub image_platform_key: bool,
    pub google: Option<Arc<dyn agents_web::console::GoogleConnectors>>,
}

pub struct Opts<'a> {
    pub db_file: Option<&'a Path>,
    pub support_url: Option<&'a str>,
}

impl H {
    /// Registers a model key of `provider` for `ws` straight in the store
    /// (platform-fixed-model: keys decide which models a workspace may
    /// choose); `invalid` marks it as rejected by the provider.
    pub async fn add_key(&self, ws: TenantId, provider: agents_store::KeyProvider, invalid: bool) {
        let tenant = self.store.tenant(ws);
        let info = tenant
            .set_model_key(
                &MasterKey::from_bytes(&[3u8; 32]).unwrap(),
                &agents_store::NewModelKey {
                    provider,
                    key: SecretString::new("sk-fixture-0000000000000000"),
                    created_by: "100000000000000001".into(),
                },
            )
            .await
            .unwrap();
        if invalid {
            tenant
                .set_model_key_status(
                    provider,
                    info.version,
                    agents_store::KeyStatus::Invalid,
                    Some("rejected"),
                )
                .await
                .unwrap();
        }
    }

    pub async fn new() -> Self {
        Self::with(Opts {
            db_file: None,
            support_url: None,
        })
        .await
    }

    pub async fn with(o: Opts<'_>) -> Self {
        Self::build(o, None, ImageOpts::default()).await
    }

    /// A harness whose console uses the scheduler built by `make`.
    pub async fn with_scheduler(make: MakeScheduler) -> Self {
        Self::build(
            Opts {
                db_file: None,
                support_url: None,
            },
            Some(make),
            ImageOpts::default(),
        )
        .await
    }

    /// A harness with the platform's Drive / image settings.
    pub async fn with_image(io: ImageOpts) -> Self {
        Self::build(
            Opts {
                db_file: None,
                support_url: None,
            },
            None,
            io,
        )
        .await
    }

    async fn build(o: Opts<'_>, make: Option<MakeScheduler>, io: ImageOpts) -> Self {
        let store = match o.db_file {
            Some(p) => Store::open(p).await.unwrap(),
            None => Store::open_in_memory().await.unwrap(),
        };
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
        let clock = Arc::new(TestClock(Mutex::new(Utc::now())));
        let bots = Arc::new(Bots::default());
        let sink = Arc::new(Sink::default());
        let egress = Arc::new(SwitchEgress::default());
        let scheduler = match make {
            Some(make) => make(store.clone(), directory.clone(), clock.clone()),
            None => agents_web::console::standalone::scheduler(
                store.clone(),
                directory.clone(),
                clock.clone(),
                agents_scheduler::SchedulerSettings::default(),
            ),
        };
        let mut oauth = DiscordOAuth::new("acc-client-id", SecretString::new(CLIENT_SECRET));
        oauth.api_base = api.clone();
        let registrar =
            BotRegistrar::new(store.clone(), MasterKey::from_bytes(&[3u8; 32]).unwrap())
                .with_api_base(api);
        let deps = ConsoleDeps {
            store: store.clone(),
            public_url: ORIGIN.parse().unwrap(),
            oauth,
            line_login: None,
            support_url: o.support_url.map(str::to_owned),
            tenants: TenantsConfig {
                max_resources: ResourceLimits {
                    cpus: 2.0,
                    memory_mb: 2048,
                    pids: 512,
                },
                ..TenantsConfig::default()
            },
            models: vec![
                ModelOption {
                    id: MODEL_A.into(),
                    family: ModelFamily::Claude,
                    platform_price: Some(ModelPrice {
                        input_per_mtok_micros: 15000000,
                        output_per_mtok_micros: 75000000,
                    }),
                },
                ModelOption {
                    id: MODEL_B.into(),
                    family: ModelFamily::Claude,
                    platform_price: Some(ModelPrice {
                        input_per_mtok_micros: 3000000,
                        output_per_mtok_micros: 15000000,
                    }),
                },
                ModelOption {
                    id: "gpt-6.1-sol".into(),
                    family: ModelFamily::OpenAi,
                    platform_price: None,
                },
            ],
            platform: agents_core::PlatformModel {
                model: MODEL_B.into(),
                effort: agents_core::agent::Effort::Medium,
            },
            master_key: MasterKey::from_bytes(&[3u8; 32]).unwrap(),
            key_validator: Arc::new(FakeKeyValidator),
            gdrive_enabled: io.gdrive,
            gcal_enabled: false,
            github: None,
            image_platform_key: io.image_platform_key,
            google: io.google,
            line: None,
            directory: directory.clone(),
            bot_status: bots.clone(),
            registrar: Arc::new(registrar),
            events: sink.clone(),
            clock: clock.clone(),
            egress: egress.clone(),
            scheduler: scheduler.clone(),
            // Some tests send many forms from one session in a burst; the
            // per-session limit has its own tests.
            rate_limits: agents_core::config::RateLimitsConfig {
                console_write_burst: 10_000,
                ..Default::default()
            },
            security_log: None,
            testing_sessions: false,
            chat: None,
        };
        Self {
            router: router(deps),
            store,
            clock,
            bots,
            discord,
            directory,
            sink,
            egress,
            scheduler,
            data,
        }
    }

    pub fn browser(&self) -> B {
        B {
            router: self.router.clone(),
            cookies: BTreeMap::new(),
            accept_language: None,
            bodies: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub async fn login(&self, user: &str, name: &str) -> B {
        let mut b = self.browser();
        let r = b.sign_in(self, user, name).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "login failed: {}", r.body);
        assert!(b.cookies.contains_key(SESSION_COOKIE), "no session cookie");
        b
    }

    pub async fn ws(&self, name: &str, owner: &str) -> TenantId {
        self.store
            .operator()
            .create_tenant(name, owner)
            .await
            .unwrap()
            .id
    }

    pub async fn add_admin(&self, ws: TenantId, user: &str) {
        self.store
            .tenant(ws)
            .add_member(user, TenantRole::Admin)
            .await
            .unwrap();
    }

    pub fn events(&self) -> Vec<ConsoleEvent> {
        self.sink.0.lock().unwrap().clone()
    }

    pub fn agent(&self, ws: TenantId, slug: &str) -> Option<AgentSpec> {
        self.directory.by_slug(ws, &AgentId::new(slug).unwrap())
    }

    pub fn fake_bot(&self, token: &str, user_id: &str, name: &str, intent: bool) {
        self.discord.bots.lock().unwrap().insert(
            token.to_owned(),
            FakeBot {
                user_id: user_id.into(),
                username: name.into(),
                app_id: format!("8{}", &user_id[1..]),
                intent,
            },
        );
    }

    pub fn set_bot_state(&self, ws: TenantId, state: BotConnectionState, guilds: &[(&str, &str)]) {
        self.bots.0.lock().unwrap().insert(
            ws,
            BotStatusView {
                state,
                guilds: guilds
                    .iter()
                    .map(|(id, n)| BotGuild {
                        id: (*id).into(),
                        name: (*n).into(),
                    })
                    .collect(),
                last_close: None,
                connected_at: None,
            },
        );
    }
}

/// A 70-character plausible bot token ending in `last4`.
pub fn bot_token(last4: &str) -> String {
    format!("MTEy{}{last4}", "Xk2Pq".repeat(12) + "ab")
}

// ----- browser ---------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct R {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl R {
    pub fn location(&self) -> String {
        self.headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    }

    pub fn set_cookies(&self) -> Vec<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect()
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

    /// The `lang` attribute of the `<html>` element.
    pub fn html_lang(&self) -> String {
        let m = "<html lang=\"";
        let s = self.body.find(m).expect("html lang attribute") + m.len();
        let e = self.body[s..].find('"').unwrap();
        self.body[s..s + e].to_owned()
    }
}

#[derive(Clone)]
pub struct B {
    pub router: Router,
    pub cookies: BTreeMap<String, String>,
    pub accept_language: Option<String>,
    /// Every response body this browser received (for leak checks).
    pub bodies: Arc<Mutex<Vec<String>>>,
}

impl B {
    pub fn all_bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }

    fn absorb(&mut self, r: &R) {
        for c in r.set_cookies() {
            let first = c.split(';').next().unwrap();
            let (k, v) = first.split_once('=').unwrap();
            if v.is_empty() || c.contains("Max-Age=0") {
                self.cookies.remove(k.trim());
            } else {
                self.cookies.insert(k.trim().to_owned(), v.to_owned());
            }
        }
    }

    pub fn req(&self, method: &str, path: &str) -> axum::http::request::Builder {
        let mut b = Request::builder().method(method).uri(path);
        if !self.cookies.is_empty() {
            let c = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            b = b.header(header::COOKIE, c);
        }
        if let Some(al) = &self.accept_language {
            b = b.header(header::ACCEPT_LANGUAGE, al);
        }
        b
    }

    pub async fn send(&mut self, req: Request<Body>) -> R {
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let r = R {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        };
        self.bodies.lock().unwrap().push(r.body.clone());
        self.absorb(&r);
        r
    }

    pub async fn get(&mut self, path: &str) -> R {
        let req = self.req("GET", path).body(Body::empty()).unwrap();
        self.send(req).await
    }

    /// POST a urlencoded form with arbitrary headers.
    pub async fn post_with(
        &mut self,
        path: &str,
        fields: &[(&str, &str)],
        extra: &[(header::HeaderName, &str)],
    ) -> R {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        let mut b = self
            .req("POST", path)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        for (k, v) in extra {
            b = b.header(k, *v);
        }
        self.send(b.body(Body::from(body)).unwrap()).await
    }

    /// POST from the console origin with the given CSRF token.
    pub async fn post(&mut self, path: &str, csrf: &str, fields: &[(&str, &str)]) -> R {
        let mut all = vec![("csrf", csrf)];
        all.extend_from_slice(fields);
        self.post_with(path, &all, &[(header::ORIGIN, ORIGIN)])
            .await
    }

    /// Fetches `page` for a CSRF token, then POSTs `fields` to `path`.
    pub async fn submit(&mut self, page: &str, path: &str, fields: &[(&str, &str)]) -> R {
        let csrf = self.get(page).await.csrf();
        self.post(path, &csrf, fields).await
    }

    /// Starts sign-in; returns the OAuth `state`.
    pub async fn begin_login(&mut self) -> String {
        let page = self.get("/console/login").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let r = self.post("/console/auth/discord", &page.csrf(), &[]).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        let u = url::Url::parse(&r.location()).unwrap();
        u.query_pairs()
            .find(|(k, _)| k == "state")
            .expect("state in authorize URL")
            .1
            .into_owned()
    }

    /// Full sign-in through the mock Discord; returns the callback response.
    pub async fn sign_in(&mut self, h: &H, user: &str, name: &str) -> R {
        let state = self.begin_login().await;
        let code = format!("acc-code-{user}-{}", rand_suffix());
        h.discord
            .codes
            .lock()
            .unwrap()
            .insert(code.clone(), (user.into(), name.into()));
        self.get(&format!("/console/auth/callback?code={code}&state={state}"))
            .await
    }

    pub fn session(&self) -> Option<String> {
        self.cookies.get(SESSION_COOKIE).cloned()
    }
}

pub fn rand_suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Askama escaping, for finding translated text in pages.
pub fn esc(text: &str) -> String {
    text.replace('&', "&#38;")
        .replace('"', "&#34;")
        .replace('\'', "&#39;")
        .replace('<', "&#60;")
        .replace('>', "&#62;")
}

pub fn shows(body: &str, text: &str) -> bool {
    body.contains(&esc(text)) || body.contains(text)
}

// ----- log capture -----------------------------------------------------------

#[derive(Clone, Default)]
pub struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Logs {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// Installs a TRACE-level subscriber for the current thread.
    pub fn install(&self) -> LogsGuard {
        let s = tracing_subscriber::fmt()
            .with_writer(self.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        agents_core::testing::ensure_log_capture();
        let guard = tracing::subscriber::set_default(s);
        // With exactly one registered dispatcher, tracing-core resolves the
        // interest of callsites first hit on *other* test threads against
        // that thread's (empty) default and caches "never", so this thread
        // would miss them. A second live dispatcher forces per-event
        // filtering instead.
        let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        LogsGuard {
            _guard: guard,
            _second: second,
        }
    }
}

/// Keeps the capture subscriber installed while alive.
pub struct LogsGuard {
    _guard: tracing::subscriber::DefaultGuard,
    _second: tracing::Dispatch,
}

// ----- agent helpers ---------------------------------------------------------

pub fn agent_form<'a>(name: &'a str, slug: &'a str, model: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("name", name),
        ("slug", slug),
        ("model", model),
        ("effort", "medium"),
        ("instructions", "Answer briefly."),
        ("network", "none"),
    ]
}

pub async fn make_agent(b: &mut B, ws: TenantId, name: &str, slug: &str) -> R {
    b.submit(
        &format!("/console/w/{ws}/agents/new"),
        &format!("/console/w/{ws}/agents"),
        &agent_form(name, slug, MODEL_B),
    )
    .await
}
