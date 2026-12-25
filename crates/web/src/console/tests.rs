//! HTTP-level tests of the console with a mock Discord API, an in-memory
//! store and fake runtime services.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use agents_channel_discord::{BotConnectionState, BotGuild, BotRegistrar, BotStatusView};
use agents_core::ResourceLimits;
use agents_core::config::TenantsConfig;
use agents_core::{TenantId, TenantRole};
use agents_store::{MasterKey, SecretString, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use chrono::{DateTime, Duration, Utc};
use tower::ServiceExt;

/// Fake provider check: keys containing `BAD` are rejected, containing
/// `DOWN` cannot be checked; everything else is valid.
pub struct FakeKeyValidator;

#[async_trait::async_trait]
impl super::ModelKeyValidator for FakeKeyValidator {
    async fn validate(
        &self,
        _provider: agents_store::KeyProvider,
        key: &str,
    ) -> super::KeyValidation {
        use super::KeyValidation;
        if key.contains("BAD") {
            KeyValidation::Invalid("the provider rejected the key (HTTP 401)".into())
        } else if key.contains("DOWN") {
            KeyValidation::Unavailable("the provider answered HTTP 503".into())
        } else {
            KeyValidation::Valid
        }
    }
}

use super::i18n::{Lang, Tr};
use super::*;

const ORIGIN: &str = "https://console.test";
/// The LINE Login channel id of harnesses with LINE sign-in.
const LINE_CHANNEL_ID: &str = "2000000001";

const CLIENT_SECRET: &str = "client-secret-value";

// ----- fakes ------------------------------------------------------------------

struct ManualClock(Mutex<DateTime<Utc>>);

impl ManualClock {
    fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

/// Fake bot supervisor: per-tenant states (`.0`), the shared bot (`.1`)
/// and the guilds the shared bot was asked to leave if unclaimed (`.2`).
/// With a source in `.3` (e.g. [`StoreBotStatus`]), everything goes there
/// instead.
#[derive(Default)]
struct FakeBots(
    Mutex<HashMap<TenantId, BotStatusView>>,
    Mutex<Option<SharedBotStatus>>,
    Mutex<Vec<String>>,
    Mutex<Option<Arc<dyn BotStatusSource>>>,
);

impl FakeBots {
    fn delegate(&self) -> Option<Arc<dyn BotStatusSource>> {
        self.3.lock().unwrap().clone()
    }
}

impl BotStatusSource for FakeBots {
    fn shared(&self) -> Option<SharedBotStatus> {
        if let Some(d) = self.delegate() {
            return d.shared();
        }
        self.1.lock().unwrap().clone()
    }

    fn leave_if_unclaimed(&self, guild_id: &str) {
        if let Some(d) = self.delegate() {
            return d.leave_if_unclaimed(guild_id);
        }
        self.2.lock().unwrap().push(guild_id.to_owned());
    }

    fn status_unknown(&self, tenant: TenantId) -> bool {
        self.delegate().is_some_and(|d| d.status_unknown(tenant))
    }

    fn status(&self, tenant: TenantId) -> BotStatusView {
        if let Some(d) = self.delegate() {
            return d.status(tenant);
        }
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
struct RecordingSink(Mutex<Vec<ConsoleEvent>>);

#[async_trait]
impl TenantEventSink for RecordingSink {
    async fn emit(&self, event: ConsoleEvent) -> Result<(), StoreError> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

/// A bot known to the mock Discord API, by token.
#[derive(Clone)]
struct MockBot {
    user_id: String,
    username: String,
    application_id: String,
    /// Message Content Intent enabled.
    intent: bool,
}

/// Mock Discord: `/oauth2/token`, `/users/@me` (OAuth bearer tokens and
/// bot tokens) and `/applications/@me`. Codes map to users.
#[derive(Clone, Default)]
struct MockDiscord {
    users: Arc<Mutex<HashMap<String, (String, String)>>>,
    /// Install codes (shared-discord-bot): code → (guild id, guild name).
    installs: Arc<Mutex<HashMap<String, (String, String)>>>,
    token_requests: Arc<Mutex<Vec<String>>>,
    bots: Arc<Mutex<HashMap<String, MockBot>>>,
}

impl MockDiscord {
    fn bot(&self, headers: &HeaderMap) -> Option<MockBot> {
        let auth = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let token = auth.strip_prefix("Bot ")?;
        self.bots.lock().unwrap().get(token).cloned()
    }
}

async fn mock_app(
    axum::extract::State(m): axum::extract::State<MockDiscord>,
    headers: HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    match m.bot(&headers) {
        Some(b) => axum::Json(serde_json::json!({
            "id": b.application_id,
            "flags": if b.intent { 1u64 << 19 } else { 0 },
        }))
        .into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn mock_token(
    axum::extract::State(m): axum::extract::State<MockDiscord>,
    body: String,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    m.token_requests.lock().unwrap().push(body.clone());
    let code = form.get("code").cloned().unwrap_or_default();
    if let Some((id, name)) = m.installs.lock().unwrap().get(&code).cloned() {
        let ok = form.get("client_secret").map(String::as_str) == Some(CLIENT_SECRET)
            && form.get("grant_type").map(String::as_str) == Some("authorization_code")
            && form.get("client_id").map(String::as_str) == Some("client-1")
            && form.get("redirect_uri").map(String::as_str)
                == Some("https://console.test/console/discord/install/callback");
        if !ok {
            return (StatusCode::BAD_REQUEST, "{\"error\":\"invalid_grant\"}").into_response();
        }
        return axum::Json(serde_json::json!({
            "access_token": format!("install-access-{code}"),
            "token_type": "Bearer",
            "expires_in": 604800,
            "scope": "bot applications.commands",
            "guild": { "id": id, "name": name, "owner_id": "1" }
        }))
        .into_response();
    }
    let ok = form.get("client_secret").map(String::as_str) == Some(CLIENT_SECRET)
        && form.get("grant_type").map(String::as_str) == Some("authorization_code")
        && form.get("redirect_uri").map(String::as_str)
            == Some("https://console.test/console/auth/callback")
        && m.users.lock().unwrap().contains_key(&code);
    if !ok {
        return (StatusCode::BAD_REQUEST, "{\"error\":\"invalid_grant\"}").into_response();
    }
    axum::Json(serde_json::json!({
        "access_token": format!("access-{code}"),
        "token_type": "Bearer",
        "expires_in": 604800,
        "scope": "identify"
    }))
    .into_response()
}

async fn mock_me(
    axum::extract::State(m): axum::extract::State<MockDiscord>,
    headers: HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if let Some(b) = m.bot(&headers) {
        return axum::Json(serde_json::json!({
            "id": b.user_id,
            "username": b.username,
            "bot": true,
        }))
        .into_response();
    }
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let code = auth.strip_prefix("Bearer access-").unwrap_or("");
    match m.users.lock().unwrap().get(code) {
        Some((id, name)) => axum::Json(serde_json::json!({
            "id": id,
            "username": name.to_lowercase().replace(' ', ""),
            "global_name": name,
        }))
        .into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn spawn_mock(m: MockDiscord) -> String {
    let app = Router::new()
        .route("/oauth2/token", axum::routing::post(mock_token))
        .route("/users/@me", axum::routing::get(mock_me))
        .route("/applications/@me", axum::routing::get(mock_app))
        .with_state(m);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// Askama's HTML escaping, to look for translated text in pages.
fn esc(text: &str) -> String {
    text.replace('&', "&#38;")
        .replace('"', "&#34;")
        .replace('\'', "&#39;")
        .replace('<', "&#60;")
        .replace('>', "&#62;")
}

/// Whether the page shows `text` (escaped as in templates).
fn has(body: &str, text: &str) -> bool {
    body.contains(&esc(text))
}

// ----- harness ----------------------------------------------------------------

struct Harness {
    router: Router,
    store: Store,
    clock: Arc<ManualClock>,
    bots: Arc<FakeBots>,
    discord: MockDiscord,
    directory: Arc<AgentDirectory>,
    events: Arc<RecordingSink>,
    egress: Arc<SwitchEgress>,
    dir: tempfile::TempDir,
    scheduler: agents_scheduler::Scheduler,
    /// The fake Google connectors (when the platform offers Drive or
    /// Calendar).
    google: Option<Arc<google_tab::FakeGoogle>>,
    /// The fake GitHub connector (when `[github]` is configured).
    github: Option<Arc<github_tab::FakeGithub>>,
    /// The fake LINE token and verify endpoints (when the platform offers
    /// LINE sign-in; console-line-login).
    line_mock: Option<super::line_login::mock::MockLine>,
}

/// Egress status the test can change.
#[derive(Default)]
struct SwitchEgress(Mutex<agents_core::sandbox::EgressStatus>);

impl agents_core::sandbox::EgressStatusSource for SwitchEgress {
    fn egress_status(&self) -> agents_core::sandbox::EgressStatus {
        self.0.lock().unwrap().clone()
    }
}

/// Platform settings beyond the Google connectors (landing-b1-positioning).
#[derive(Default, Clone, Copy)]
struct PlatformExtras {
    image_platform_key: bool,
    line: bool,
    /// LINE sign-in (`[line_login]`) against a mock LINE.
    line_login: bool,
    /// The GitHub connector (`[github]`), as a fake.
    github: bool,
}

/// A shared LINE official account that only exists (the landing needs
/// nothing else from it).
struct PlatformLine;

impl LineConsole for PlatformLine {
    fn oa_name(&self) -> String {
        "Agents OA".into()
    }

    fn add_friend_url(&self) -> String {
        "https://line.me/R/ti/p/@agents-oa".into()
    }

    fn group_limits(&self) -> (u32, u32) {
        (100, 10)
    }

    fn wake_departures(&self) {}
}

impl Harness {
    async fn new() -> Self {
        Self::with_support(None).await
    }

    /// A harness whose platform has Google Calendar enabled.
    async fn with_gcal() -> Self {
        Self::build(None, true, true).await
    }

    /// A harness whose platform offers exactly these Google connectors.
    async fn with_google(gdrive_enabled: bool, gcal_enabled: bool) -> Self {
        Self::build(None, gdrive_enabled, gcal_enabled).await
    }

    async fn with_support(support_url: Option<&str>) -> Self {
        Self::build(support_url, true, false).await
    }

    async fn build(support_url: Option<&str>, gdrive_enabled: bool, gcal_enabled: bool) -> Self {
        Self::build_with(
            support_url,
            gdrive_enabled,
            gcal_enabled,
            agents_core::config::RateLimitsConfig::default(),
            false,
        )
        .await
    }

    /// A harness with these console rate limits; `security_log` records
    /// security events into the harness store.
    async fn build_with(
        support_url: Option<&str>,
        gdrive_enabled: bool,
        gcal_enabled: bool,
        rate_limits: agents_core::config::RateLimitsConfig,
        security_log: bool,
    ) -> Self {
        Self::build_platform(
            support_url,
            gdrive_enabled,
            gcal_enabled,
            rate_limits,
            security_log,
            PlatformExtras::default(),
        )
        .await
    }

    /// A harness whose platform has these settings (landing-b1-positioning):
    /// the Google connectors, the platform image key and the shared LINE
    /// official account. The shared Discord bot is set with
    /// [`Harness::set_shared_bot`].
    async fn with_platform(
        gdrive_enabled: bool,
        gcal_enabled: bool,
        image_platform_key: bool,
        line: bool,
    ) -> Self {
        Self::build_platform(
            None,
            gdrive_enabled,
            gcal_enabled,
            agents_core::config::RateLimitsConfig::default(),
            false,
            PlatformExtras {
                image_platform_key,
                line,
                line_login: false,
                github: false,
            },
        )
        .await
    }

    /// A harness offering LINE sign-in (`[line_login]`, against a mock
    /// LINE) and, with `line`, the shared LINE official account
    /// (console-line-login).
    async fn with_line_login(line: bool) -> Self {
        Self::build_platform(
            None,
            false,
            false,
            agents_core::config::RateLimitsConfig::default(),
            true,
            PlatformExtras {
                image_platform_key: false,
                line,
                line_login: true,
                github: false,
            },
        )
        .await
    }

    /// A harness whose platform has `[github]` configured (a fake
    /// connector) and, with `google`, Google Drive.
    async fn with_github(google: bool) -> Self {
        Self::build_platform(
            None,
            google,
            false,
            agents_core::config::RateLimitsConfig::default(),
            true,
            PlatformExtras {
                github: true,
                ..PlatformExtras::default()
            },
        )
        .await
    }

    /// Sets the platform shared Discord bot: `None` runs none; otherwise
    /// its connection state, how many guilds it is in and its capacity.
    fn set_shared_bot(&self, state: Option<BotConnectionState>, guilds: usize, max_guilds: u32) {
        *self.bots.1.lock().unwrap() = state.map(|state| SharedBotStatus {
            view: BotStatusView {
                state,
                guilds: (0..guilds)
                    .map(|i| BotGuild {
                        id: format!("{}", 400000000000000000u64 + i as u64),
                        name: format!("Guild {i}"),
                    })
                    .collect(),
                last_close: None,
                connected_at: None,
            },
            max_guilds,
            unknown: false,
        });
    }

    async fn build_platform(
        support_url: Option<&str>,
        gdrive_enabled: bool,
        gcal_enabled: bool,
        rate_limits: agents_core::config::RateLimitsConfig,
        security_log: bool,
        extras: PlatformExtras,
    ) -> Self {
        let store = Store::open_in_memory().await.unwrap();
        let security_log = security_log.then(|| agents_store::SecurityLog::new(&store));
        let line_mock = extras
            .line_login
            .then(super::line_login::mock::MockLine::default);
        let line_login = match &line_mock {
            Some(m) => {
                let mut ll = super::line_login::LineLogin::new(
                    LINE_CHANNEL_ID,
                    SecretString::new("line-channel-secret"),
                );
                ll.api_base = super::line_login::mock::spawn(m.clone()).await;
                Some(ll)
            }
            None => None,
        };
        let dir = tempfile::tempdir().unwrap();
        let directory = AgentDirectory::load(
            store.clone(),
            DirectoryConfig {
                data_dir: dir.path().to_path_buf(),
                default_resources: ResourceLimits::default(),
            },
        )
        .await
        .unwrap();
        let discord = MockDiscord::default();
        let api = spawn_mock(discord.clone()).await;
        let clock = Arc::new(ManualClock(Mutex::new(
            "2026-11-10T09:00:00Z".parse().unwrap(),
        )));
        let bots = Arc::new(FakeBots::default());
        let mut oauth = DiscordOAuth::new("client-1", SecretString::new(CLIENT_SECRET));
        oauth.api_base = api.clone();
        let registrar =
            BotRegistrar::new(store.clone(), MasterKey::from_bytes(&[7u8; 32]).unwrap())
                .with_api_base(api);
        let directory = Arc::new(directory);
        let events = Arc::new(RecordingSink::default());
        let egress = Arc::new(SwitchEgress::default());
        let scheduler = standalone::scheduler(
            store.clone(),
            directory.clone(),
            clock.clone(),
            agents_scheduler::SchedulerSettings::default(),
        );
        let google = (gdrive_enabled || gcal_enabled).then(|| {
            Arc::new(google_tab::FakeGoogle::new(
                gdrive_enabled,
                gcal_enabled,
                directory.clone(),
            ))
        });
        let github = extras
            .github
            .then(|| Arc::new(github_tab::FakeGithub::new(directory.clone())));
        let deps = ConsoleDeps {
            store: store.clone(),
            public_url: ORIGIN.parse().unwrap(),
            oauth,
            line_login,
            support_url: support_url.map(str::to_owned),
            tenants: TenantsConfig {
                max_resources: ResourceLimits {
                    cpus: 2.0,
                    memory_mb: 4096,
                    pids: 1024,
                },
                ..TenantsConfig::default()
            },
            models: vec![
                ModelOption {
                    id: "claude-opus-5-5".into(),
                    family: ModelFamily::Claude,
                    platform_price: Some(ModelPrice {
                        input_per_mtok_micros: 15000000,
                        output_per_mtok_micros: 75000000,
                    }),
                },
                ModelOption {
                    id: "claude-sonnet-5-5".into(),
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
                model: "claude-sonnet-5-5".into(),
                effort: agents_core::agent::Effort::Medium,
            },
            master_key: MasterKey::from_bytes(&[9u8; 32]).unwrap(),
            key_validator: Arc::new(FakeKeyValidator),
            gdrive_enabled,
            gcal_enabled,
            image_platform_key: extras.image_platform_key,
            google: google
                .clone()
                .map(|g| g as Arc<dyn super::GoogleConnectors>),
            github: github.clone().map(|g| g as Arc<dyn super::GithubConsole>),
            line: extras
                .line
                .then(|| Arc::new(PlatformLine) as Arc<dyn LineConsole>),
            directory: directory.clone(),
            bot_status: bots.clone(),
            registrar: Arc::new(registrar),
            events: events.clone(),
            clock: clock.clone(),
            egress: egress.clone(),
            scheduler: scheduler.clone(),
            rate_limits,
            security_log,
            testing_sessions: false,
            chat: None,
        };
        Self {
            scheduler,
            router: router(deps),
            store,
            clock,
            bots,
            discord,
            directory,
            events,
            egress,
            dir,
            google,
            github,
            line_mock,
        }
    }

    /// The mock LINE answers the next sign-in or binding with this user.
    fn line_will_return(&self, line_user: &str, name: &str) {
        let mock = self
            .line_mock
            .as_ref()
            .expect("harness without LINE sign-in");
        let mut s = mock.0.lock().unwrap();
        s.sub = Some(line_user.to_owned());
        s.name = Some(name.to_owned());
    }

    fn browser(&self) -> Browser {
        Browser {
            router: self.router.clone(),
            cookies: BTreeMap::new(),
            accept_language: None,
        }
    }

    /// A browser signed in as `user_id`.
    async fn signed_in(&self, user_id: &str, name: &str) -> Browser {
        let mut b = self.browser();
        let resp = b.login(self, user_id, name).await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
        b
    }

    /// A workspace owned by `owner`.
    async fn workspace(&self, name: &str, owner: &str) -> TenantId {
        self.store
            .operator()
            .create_tenant(name, owner)
            .await
            .unwrap()
            .id
    }
}

#[derive(Debug)]
struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Resp {
    fn location(&self) -> &str {
        self.headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }

    fn set_cookies(&self) -> Vec<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect()
    }

    /// The CSRF token embedded in the page's forms.
    fn csrf(&self) -> String {
        let marker = "name=\"csrf\" value=\"";
        let start = self.body.find(marker).expect("page has a CSRF field") + marker.len();
        let end = self.body[start..].find('"').unwrap();
        self.body[start..start + end].to_owned()
    }
}

#[derive(Clone)]
struct Browser {
    router: Router,
    cookies: BTreeMap<String, String>,
    accept_language: Option<String>,
}

impl Browser {
    fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn store_cookies(&mut self, resp: &Resp) {
        for c in resp.set_cookies() {
            let first = c.split(';').next().unwrap();
            let (k, v) = first.split_once('=').unwrap();
            if v.is_empty() || c.contains("Max-Age=0") {
                self.cookies.remove(k);
            } else {
                self.cookies.insert(k.to_owned(), v.to_owned());
            }
        }
    }

    async fn send(&mut self, req: Request<Body>) -> Resp {
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let resp = Resp {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        };
        self.store_cookies(&resp);
        resp
    }

    fn builder(&self, method: &str, path: &str) -> axum::http::request::Builder {
        let mut b = Request::builder().method(method).uri(path);
        if !self.cookies.is_empty() {
            b = b.header(header::COOKIE, self.cookie_header());
        }
        if let Some(al) = &self.accept_language {
            b = b.header(header::ACCEPT_LANGUAGE, al);
        }
        b
    }

    async fn get(&mut self, path: &str) -> Resp {
        let req = self.builder("GET", path).body(Body::empty()).unwrap();
        self.send(req).await
    }

    /// POST a form with the given Origin (None: no Origin header).
    async fn post_raw(
        &mut self,
        path: &str,
        fields: &[(&str, &str)],
        origin: Option<&str>,
    ) -> Resp {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        let mut b = self
            .builder("POST", path)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(o) = origin {
            b = b.header(header::ORIGIN, o);
        }
        self.send(b.body(Body::from(body)).unwrap()).await
    }

    /// POST a form from the console's origin with `csrf` added.
    async fn post(&mut self, path: &str, csrf: &str, fields: &[(&str, &str)]) -> Resp {
        let mut all = vec![("csrf", csrf)];
        all.extend_from_slice(fields);
        self.post_raw(path, &all, Some(ORIGIN)).await
    }

    /// Starts a login; returns the `state` from the authorize redirect.
    async fn start_login(&mut self) -> (Resp, String) {
        let page = self.get("/console/login").await;
        assert_eq!(page.status, StatusCode::OK);
        let resp = self.post("/console/auth/discord", &page.csrf(), &[]).await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
        let url = url::Url::parse(resp.location()).unwrap();
        let state = url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        (resp, state)
    }

    /// The `state` of the provider redirect `resp` (a 303 to Discord or
    /// LINE).
    fn redirect_state(resp: &Resp) -> String {
        let url = url::Url::parse(resp.location()).unwrap();
        url.query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned()
    }

    /// Signs in with LINE user `line_user` (display name `name`) through the
    /// login page and the mock LINE; returns the callback response.
    async fn login_line(&mut self, h: &Harness, line_user: &str, name: &str) -> Resp {
        let page = self.get("/console/login").await;
        assert_eq!(page.status, StatusCode::OK);
        let resp = self.post("/console/auth/line", &page.csrf(), &[]).await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
        let state = Self::redirect_state(&resp);
        h.line_will_return(line_user, name);
        self.get(&format!(
            "/console/auth/line/callback?code=c0de&state={state}"
        ))
        .await
    }

    /// Binds an identity on the account page: `kind` is `discord` or
    /// `line`; the provider returns `ext_id` / `name`. Returns the callback
    /// response.
    async fn bind(&mut self, h: &Harness, kind: &str, ext_id: &str, name: &str) -> Resp {
        let page = self.get("/console/account").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let resp = self
            .post(&format!("/console/account/bind/{kind}"), &page.csrf(), &[])
            .await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
        let state = Self::redirect_state(&resp);
        match kind {
            "line" => {
                h.line_will_return(ext_id, name);
                self.get(&format!(
                    "/console/auth/line/callback?code=c0de&state={state}"
                ))
                .await
            }
            _ => {
                let code = format!("code-{ext_id}-{}", super::security::random_token());
                h.discord
                    .users
                    .lock()
                    .unwrap()
                    .insert(code.clone(), (ext_id.to_owned(), name.to_owned()));
                self.get(&format!("/console/auth/callback?code={code}&state={state}"))
                    .await
            }
        }
    }

    async fn login(&mut self, h: &Harness, user_id: &str, name: &str) -> Resp {
        let (_, state) = self.start_login().await;
        let code = format!("code-{user_id}-{}", super::security::random_token());
        h.discord
            .users
            .lock()
            .unwrap()
            .insert(code.clone(), (user_id.to_owned(), name.to_owned()));
        self.get(&format!("/console/auth/callback?code={code}&state={state}"))
            .await
    }

    fn session_cookie(&self) -> Option<String> {
        self.cookies.get(security::SESSION_COOKIE).cloned()
    }
}

const OWNER: &str = "100000000000000001";
const ADMIN: &str = "100000000000000002";
const OTHER: &str = "100000000000000003";

// ----- 7.1 sign-in and sessions -------------------------------------------------

#[tokio::test]
async fn login_flow_sets_secure_session_cookie() {
    let h = Harness::new().await;
    let mut b = h.browser();
    let (redirect, state) = b.start_login().await;
    let url = url::Url::parse(redirect.location()).unwrap();
    assert!(redirect.location().starts_with(DISCORD_AUTHORIZE_URL));
    let q: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(q["scope"], "identify");
    assert_eq!(q["client_id"], "client-1");
    assert_eq!(q["response_type"], "code");
    assert_eq!(
        q["redirect_uri"],
        "https://console.test/console/auth/callback"
    );
    assert_eq!(state.len(), 43);
    // The pre-session cookie binds the state.
    let pre = b.cookies.get(security::PRE_COOKIE).cloned().unwrap();

    let code = "code-a";
    h.discord
        .users
        .lock()
        .unwrap()
        .insert(code.into(), (OWNER.into(), "Mei Chen".into()));
    let resp = b
        .get(&format!("/console/auth/callback?code={code}&state={state}"))
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), "/console");
    let cookie = resp
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("__Host-agents_session="))
        .unwrap();
    for attr in ["HttpOnly", "Secure", "SameSite=Lax", "Path=/"] {
        assert!(cookie.contains(attr), "{cookie}");
    }
    assert!(!cookie.contains("Domain"));
    assert!(
        !b.cookies.contains_key(security::PRE_COOKIE),
        "pre-session cookie cleared"
    );

    // The database stores only the hash of the session id, and neither the
    // access token nor the client secret appears anywhere.
    let session = b.session_cookie().unwrap();
    assert!(
        h.store
            .console()
            .session(session.as_bytes())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        h.store
            .console()
            .session(&security::sha256(session.as_bytes()))
            .await
            .unwrap()
            .is_some()
    );
    assert_ne!(session, pre);

    // No workspace yet → invite page.
    let home = b.get("/console").await;
    assert_eq!(home.location(), "/console/workspaces/new");
    let page = b.get("/console/workspaces/new").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Mei Chen"));
    assert!(!page.body.contains("access-code-a"));
}

#[tokio::test]
async fn forged_state_is_rejected() {
    let h = Harness::new().await;
    let mut b = h.browser();
    b.start_login().await;
    h.discord
        .users
        .lock()
        .unwrap()
        .insert("c".into(), (OWNER.into(), "Mei".into()));
    let resp = b
        .get("/console/auth/callback?code=c&state=forgedforgedforgedforgedforgedforgedforgedf")
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(has(&resp.body, &Tr::new(Lang::En).t("auth-error-state")));
    assert!(b.session_cookie().is_none());
    let resp = b.get("/console/auth/callback?code=c").await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(b.session_cookie().is_none());
    // Discord was never asked to exchange the code.
    assert!(h.discord.token_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replayed_state_is_rejected() {
    let h = Harness::new().await;
    let mut b = h.browser();
    let (_, state) = b.start_login().await;
    h.discord
        .users
        .lock()
        .unwrap()
        .insert("c1".into(), (OWNER.into(), "Mei".into()));
    let pre = b.cookies.get(security::PRE_COOKIE).cloned().unwrap();
    let ok = b
        .get(&format!("/console/auth/callback?code=c1&state={state}"))
        .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    // Replay with a fresh browser carrying the old pre-session cookie.
    let mut attacker = h.browser();
    attacker.cookies.insert(security::PRE_COOKIE.into(), pre);
    let replay = attacker
        .get(&format!("/console/auth/callback?code=c1&state={state}"))
        .await;
    assert_eq!(replay.status, StatusCode::BAD_REQUEST);
    assert!(attacker.session_cookie().is_none());
}

#[tokio::test]
async fn state_bound_to_another_browser_is_rejected_and_consumed() {
    let h = Harness::new().await;
    let mut victim = h.browser();
    let (_, state) = victim.start_login().await;
    h.discord
        .users
        .lock()
        .unwrap()
        .insert("c".into(), (OWNER.into(), "Mei".into()));
    let mut other = h.browser();
    other.get("/console/login").await; // its own pre-session cookie
    let resp = other
        .get(&format!("/console/auth/callback?code=c&state={state}"))
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(other.session_cookie().is_none());
    // The state is gone after the failed attempt.
    let resp = victim
        .get(&format!("/console/auth/callback?code=c&state={state}"))
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn expired_state_is_rejected() {
    let h = Harness::new().await;
    let mut b = h.browser();
    let (_, state) = b.start_login().await;
    h.discord
        .users
        .lock()
        .unwrap()
        .insert("c".into(), (OWNER.into(), "Mei".into()));
    h.clock.advance(Duration::minutes(11));
    let resp = b
        .get(&format!("/console/auth/callback?code=c&state={state}"))
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn cancelled_login_and_discord_failure() {
    let h = Harness::new().await;
    let mut b = h.browser();
    let (_, state) = b.start_login().await;
    let resp = b
        .get(&format!(
            "/console/auth/callback?error=access_denied&state={state}"
        ))
        .await;
    assert_eq!(resp.location(), "/console/login?reason=denied");
    let page = b.get(resp.location()).await;
    assert!(has(&page.body, &Tr::new(Lang::En).t("auth-reason-denied")));

    // Unknown code: Discord refuses the exchange.
    let (_, state) = b.start_login().await;
    let resp = b
        .get(&format!(
            "/console/auth/callback?code=unknown&state={state}"
        ))
        .await;
    assert_eq!(resp.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(has(&resp.body, &Tr::new(Lang::En).t("auth-error-discord")));
    assert!(b.session_cookie().is_none());
}

#[tokio::test]
async fn old_cookie_is_invalid_after_logout() {
    let h = Harness::new().await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let old = b.session_cookie().unwrap();
    let page = b.get("/console/workspaces/new").await;
    let resp = b.post("/console/logout", &page.csrf(), &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), "/console/login?reason=signed-out");
    assert!(b.session_cookie().is_none());
    assert!(
        h.store
            .console()
            .session(&security::sha256(old.as_bytes()))
            .await
            .unwrap()
            .is_none()
    );
    let mut replay = h.browser();
    replay
        .cookies
        .insert(security::SESSION_COOKIE.into(), old.clone());
    let resp = replay.get("/console/workspaces").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(resp.location().starts_with("/console/login"));
    // The stale cookie is cleared.
    assert!(replay.session_cookie().is_none());
}

#[tokio::test]
async fn idle_timeout() {
    let h = Harness::new().await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    h.clock.advance(Duration::hours(11));
    assert_eq!(
        b.get("/console/workspaces/new").await.status,
        StatusCode::OK
    );
    // Activity reset the idle timer.
    h.clock.advance(Duration::hours(11));
    assert_eq!(
        b.get("/console/workspaces/new").await.status,
        StatusCode::OK
    );
    h.clock.advance(Duration::hours(12));
    let resp = b.get("/console/workspaces/new").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), "/console/login?reason=expired");
    let page = b.get(resp.location()).await;
    assert!(has(&page.body, &Tr::new(Lang::En).t("auth-reason-expired")));
}

#[tokio::test]
async fn absolute_timeout() {
    let h = Harness::new().await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    for _ in 0..14 {
        h.clock.advance(Duration::hours(11) + Duration::minutes(59));
        assert_eq!(
            b.get("/console/workspaces/new").await.status,
            StatusCode::OK
        );
    }
    // 14 × 11h59m = 167h46m of continuous activity; cross the 7-day mark.
    h.clock.advance(Duration::hours(1));
    let resp = b.get("/console/workspaces/new").await;
    assert_eq!(resp.location(), "/console/login?reason=expired");
}

#[tokio::test]
async fn new_login_replaces_previous_session() {
    let h = Harness::new().await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let first = b.session_cookie().unwrap();
    b.cookies.remove(security::PRE_COOKIE);
    // Sign in again from the same browser (session still valid): /login
    // redirects, so start over after logging out the cookie jar's pre
    // cookie only.
    let mut fresh = b.clone();
    fresh.cookies.remove(security::SESSION_COOKIE);
    fresh.login(&h, OWNER, "Mei").await;
    let second = fresh.session_cookie().unwrap();
    assert_ne!(first, second);
}

// ----- 7.2 request guard ------------------------------------------------------

#[tokio::test]
async fn removed_member_loses_access_immediately() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let mut admin = h.signed_in(ADMIN, "Ken").await;
    let path = format!("/console/w/{ws}");
    assert_eq!(admin.get(&path).await.status, StatusCode::OK);

    let mut owner = h.signed_in(OWNER, "Mei").await;
    let page = owner
        .get(&format!("/console/w/{ws}/members/{ADMIN}/remove"))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let resp = owner
        .post(
            &format!("/console/w/{ws}/members/{ADMIN}/remove"),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);

    // Same (still valid) session, no access any more.
    let resp = admin.get(&path).await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(
        admin.get(&format!("/console/w/{ws}/members")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn other_workspaces_look_like_missing_ones() {
    let h = Harness::new().await;
    let mine = h.workspace("Mine", OWNER).await;
    let theirs = h.workspace("Secret Corp", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    assert_eq!(
        b.get(&format!("/console/w/{mine}")).await.status,
        StatusCode::OK
    );
    let foreign = b.get(&format!("/console/w/{theirs}/members")).await;
    let missing = b
        .get(&format!("/console/w/{}/members", TenantId::random()))
        .await;
    let malformed = b.get("/console/w/not-a-uuid/members").await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(malformed.status, StatusCode::NOT_FOUND);
    assert_eq!(foreign.body, missing.body);
    assert_eq!(foreign.body, malformed.body);
    assert!(!foreign.body.contains("Secret Corp"));

    // Writes to another workspace change nothing.
    let csrf = b.get(&format!("/console/w/{mine}/members")).await.csrf();
    let resp = b
        .post(
            &format!("/console/w/{theirs}/members"),
            &csrf,
            &[("user_id", ADMIN)],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(resp.body, missing.body);
    let resp = b
        .post(
            &format!("/console/w/{theirs}/settings"),
            &csrf,
            &[("name", "Pwned")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(h.store.tenant(theirs).members().await.unwrap().len(), 1);
    assert_eq!(
        h.store.tenant(theirs).info().await.unwrap().unwrap().name,
        "Secret Corp"
    );
}

#[tokio::test]
async fn csrf_and_origin_are_enforced() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let path = format!("/console/w/{ws}/members");
    let csrf = b.get(&path).await.csrf();
    let members = || async { h.store.tenant(ws).members().await.unwrap().len() };

    // Missing token.
    let resp = b.post_raw(&path, &[("user_id", ADMIN)], Some(ORIGIN)).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(has(&resp.body, &Tr::new(Lang::En).t("error-csrf-title")));
    // Wrong token.
    let resp = b
        .post_raw(
            &path,
            &[("csrf", "x".repeat(43).as_str()), ("user_id", ADMIN)],
            Some(ORIGIN),
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    // Another session's token.
    let other = h.signed_in(OTHER, "Eve").await;
    let mut other_b = other.clone();
    let other_csrf = other_b.get("/console/workspaces/new").await.csrf();
    let resp = b
        .post_raw(
            &path,
            &[("csrf", other_csrf.as_str()), ("user_id", ADMIN)],
            Some(ORIGIN),
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    // Right token, wrong Origin.
    let resp = b
        .post_raw(
            &path,
            &[("csrf", csrf.as_str()), ("user_id", ADMIN)],
            Some("https://evil.example"),
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    // Right token, no Origin or Referer.
    let resp = b
        .post_raw(&path, &[("csrf", csrf.as_str()), ("user_id", ADMIN)], None)
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    // Right token, wrong content type.
    let req = b
        .builder("POST", &path)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(format!("csrf={csrf}&user_id={ADMIN}")))
        .unwrap();
    assert_eq!(b.send(req).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(members().await, 1, "no rejected request changed anything");

    // Everything right.
    let resp = b.post(&path, &csrf, &[("user_id", ADMIN)]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(members().await, 2);

    // Logout without a token keeps the session.
    let resp = b.post_raw("/console/logout", &[], Some(ORIGIN)).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(b.get(&path).await.status, StatusCode::OK);
}

#[tokio::test]
async fn state_changes_only_via_post() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let mut b = h.signed_in(OWNER, "Mei").await;
    // GET of a remove URL only shows the confirmation page.
    let resp = b
        .get(&format!("/console/w/{ws}/members/{ADMIN}/remove"))
        .await;
    assert_eq!(resp.status, StatusCode::OK);
    assert!(h.store.tenant(ws).member(ADMIN).await.unwrap().is_some());
    // GET on POST-only endpoints changes nothing.
    let resp = b
        .get(&format!("/console/w/{ws}/members/{ADMIN}/role?role=owner"))
        .await;
    assert_ne!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.store
            .tenant(ws)
            .member(ADMIN)
            .await
            .unwrap()
            .unwrap()
            .role,
        TenantRole::Admin
    );
    let resp = b.get("/console/logout").await;
    assert_ne!(resp.status, StatusCode::SEE_OTHER);
    assert!(b.session_cookie().is_some());
    assert_eq!(
        b.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn post_redirect_get_with_one_time_flash() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let path = format!("/console/w/{ws}/members");
    let csrf = b.get(&path).await.csrf();
    let resp = b.post(&path, &csrf, &[("user_id", ADMIN)]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), path);
    let flash = Tr::new(Lang::En).t("members-flash-added");
    let page = b.get(&path).await;
    assert!(has(&page.body, &flash));
    assert!(page.body.contains("role=\"status\""));
    let again = b.get(&path).await;
    assert!(!has(&again.body, &flash));
}

#[tokio::test]
async fn suspended_workspace_shows_only_suspension() {
    let h = Harness::with_support(Some("mailto:ops@example.com")).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{ws}/settings")).await.csrf();
    h.store.operator().suspend(ws).await.unwrap();
    let tr = Tr::new(Lang::En);
    for path in ["", "/members", "/settings", "/setup"] {
        let resp = b.get(&format!("/console/w/{ws}{path}")).await;
        assert_eq!(resp.status, StatusCode::OK, "{path}");
        assert!(has(&resp.body, &tr.t("suspended-title")));
        assert!(resp.body.contains("mailto:ops@example.com"));
        assert!(!has(&resp.body, &tr.t("nav-label")));
    }
    let resp = b
        .post(
            &format!("/console/w/{ws}/settings"),
            &csrf,
            &[("name", "New")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::CONFLICT);
    assert_eq!(
        h.store.tenant(ws).info().await.unwrap().unwrap().name,
        "Acme"
    );
    // The workspace list marks it.
    h.workspace("Other", OWNER).await;
    let list = b.get("/console/workspaces").await;
    assert!(has(&list.body, &tr.t("workspaces-suspended")));
}

// ----- 7.3 workspaces and members ---------------------------------------------

#[tokio::test]
async fn create_workspace_with_valid_invite() {
    let h = Harness::new().await;
    let invite = h.store.operator().create_invite(None).await.unwrap();
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get("/console/workspaces/new").await.csrf();
    // Pasted with surrounding whitespace.
    let code = format!("  {} \n", invite.code.expose());
    let resp = b
        .post(
            "/console/workspaces",
            &csrf,
            &[("code", &code), ("name", "Acme Studio")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let memberships = h.store.operator().tenants_of_user(OWNER).await.unwrap();
    assert_eq!(memberships.len(), 1);
    assert_eq!(memberships[0].role, TenantRole::Owner);
    assert_eq!(memberships[0].tenant.name, "Acme Studio");
    let ws = memberships[0].tenant.id;
    assert_eq!(resp.location(), format!("/console/w/{ws}/setup"));
    let invites = h.store.operator().list_invites().await.unwrap();
    assert!(invites[0].used_at.is_some());
    assert_eq!(invites[0].used_by.as_deref(), Some(OWNER));
    let page = b.get(resp.location()).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(
        &page.body,
        &Tr::new(Lang::En).t1("workspaces-flash-created", "name", "Acme Studio")
    ));
    // Single workspace: the home page goes straight to it.
    assert_eq!(
        b.get("/console").await.location(),
        format!("/console/w/{ws}")
    );
}

#[tokio::test]
async fn used_or_expired_invite_is_rejected() {
    let h = Harness::new().await;
    let used = h.store.operator().create_invite(None).await.unwrap();
    h.store
        .operator()
        .redeem_invite(used.code.expose(), "Secret Corp", OTHER)
        .await
        .unwrap();
    let expired = h
        .store
        .operator()
        .create_invite(Some(Utc::now() - Duration::hours(1)))
        .await
        .unwrap();
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get("/console/workspaces/new").await.csrf();
    let msg = Tr::new(Lang::En).t("workspaces-error-code-invalid");
    for code in [used.code.expose(), expired.code.expose(), "nonsense"] {
        let resp = b
            .post(
                "/console/workspaces",
                &csrf,
                &[("code", code), ("name", "Mine")],
            )
            .await;
        assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(has(&resp.body, &msg));
        assert!(!resp.body.contains("Secret Corp"));
        // The code is never echoed back.
        assert!(!resp.body.contains(code));
        // The name is kept.
        assert!(resp.body.contains("value=\"Mine\""));
    }
    assert!(
        h.store
            .operator()
            .tenants_of_user(OWNER)
            .await
            .unwrap()
            .is_empty()
    );
    // Validation errors without touching the invite.
    let resp = b
        .post("/console/workspaces", &csrf, &[("code", ""), ("name", " ")])
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    let tr = Tr::new(Lang::En);
    assert!(has(&resp.body, &tr.t("workspaces-error-code-required")));
    assert!(has(&resp.body, &tr.t("workspaces-error-name-required")));
    let long = "x".repeat(61);
    let resp = b
        .post(
            "/console/workspaces",
            &csrf,
            &[("code", "abc"), ("name", &long)],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &tr.n("workspaces-error-name-length", "max", 60)
    ));
}

#[tokio::test]
async fn invite_lockout_after_five_failures() {
    let h = Harness::new().await;
    let invite = h.store.operator().create_invite(None).await.unwrap();
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get("/console/workspaces/new").await.csrf();
    let tr = Tr::new(Lang::En);
    for i in 1..=5 {
        let resp = b
            .post(
                "/console/workspaces",
                &csrf,
                &[("code", "wrong"), ("name", "Mine")],
            )
            .await;
        assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
        if i == 5 {
            assert!(has(
                &resp.body,
                &tr.n("workspaces-error-rate-limited", "minutes", 15)
            ));
        }
    }
    // Locked: even a valid code is refused, and the invite stays unused.
    let resp = b
        .post(
            "/console/workspaces",
            &csrf,
            &[("code", invite.code.expose()), ("name", "Mine")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &tr.n("workspaces-error-rate-limited", "minutes", 15)
    ));
    assert!(
        h.store.operator().list_invites().await.unwrap()[0]
            .used_at
            .is_none()
    );
    // Another user is not affected.
    let mut other = h.signed_in(OTHER, "Ken").await;
    let csrf2 = other.get("/console/workspaces/new").await.csrf();
    let resp = other
        .post(
            "/console/workspaces",
            &csrf2,
            &[("code", "wrong"), ("name", "X")],
        )
        .await;
    assert!(has(&resp.body, &tr.t("workspaces-error-code-invalid")));
    // After 15 minutes the valid code works.
    h.clock.advance(Duration::minutes(15));
    let resp = b
        .post(
            "/console/workspaces",
            &csrf,
            &[("code", invite.code.expose()), ("name", "Mine")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
}

#[tokio::test]
async fn owner_adds_admin_who_can_then_sign_in() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let path = format!("/console/w/{ws}/members");
    let csrf = owner.get(&path).await.csrf();
    let tr = Tr::new(Lang::En);
    // Validation.
    let resp = owner.post(&path, &csrf, &[("user_id", "")]).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &tr.t("members-error-id-required")));
    let resp = owner.post(&path, &csrf, &[("user_id", "12ab")]).await;
    assert!(has(&resp.body, &tr.t("members-error-id-format")));
    let resp = owner.post(&path, &csrf, &[("user_id", OWNER)]).await;
    assert!(has(&resp.body, &tr.t("members-error-already-member")));

    let resp = owner.post(&path, &csrf, &[("user_id", ADMIN)]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let member = h.store.tenant(ws).member(ADMIN).await.unwrap().unwrap();
    assert_eq!(member.role, TenantRole::Admin);
    let page = owner.get(&path).await;
    assert!(has(&page.body, &tr.t("members-not-signed-in")));

    // The new admin signs in and can manage the workspace, read-only members.
    let mut admin = h.signed_in(ADMIN, "Ken").await;
    assert_eq!(
        admin.get("/console").await.location(),
        format!("/console/w/{ws}")
    );
    assert_eq!(
        admin.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::OK
    );
    let page = admin.get(&path).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(&page.body, &tr.t("members-admin-readonly")));
    assert!(!has(&page.body, &tr.t("members-add-title")));
    // Owner now sees Ken's name.
    assert!(owner.get(&path).await.body.contains("Ken"));

    // Promote, then the former sole owner may step down.
    let resp = owner
        .post(&format!("{path}/{ADMIN}/role"), &csrf, &[("role", "owner")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let page = owner.get(&path).await;
    assert!(has(
        &page.body,
        &tr.t2(
            "members-flash-role-changed",
            "name",
            "Ken",
            "role",
            tr.t("members-role-owner")
        )
    ));
    // billing-accounts: the former owner pays; Ken takes over paying first.
    h.store
        .billing()
        .take_over_payment(ws, &agents_store::PersonId::from_stored(ADMIN))
        .await
        .unwrap()
        .unwrap();
    let resp = owner
        .post(&format!("{path}/{OWNER}/role"), &csrf, &[("role", "admin")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.store
            .tenant(ws)
            .member(OWNER)
            .await
            .unwrap()
            .unwrap()
            .role,
        TenantRole::Admin
    );
}

#[tokio::test]
async fn last_owner_cannot_leave_or_step_down() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let path = format!("/console/w/{ws}/members");
    let page = owner.get(&path).await;
    let tr = Tr::new(Lang::En);
    assert!(has(&page.body, &tr.t("members-last-owner-note")));
    let csrf = page.csrf();
    let msg = tr.t("members-error-last-owner");
    let resp = owner
        .post(&format!("{path}/{OWNER}/role"), &csrf, &[("role", "admin")])
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &msg));
    let confirm = owner.get(&format!("{path}/{OWNER}/remove")).await;
    assert!(has(&confirm.body, &msg));
    assert!(!has(&confirm.body, &tr.t("members-remove-submit")));
    let resp = owner
        .post(&format!("{path}/{OWNER}/remove"), &csrf, &[])
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &msg));
    let m = h.store.tenant(ws).member(OWNER).await.unwrap().unwrap();
    assert_eq!(m.role, TenantRole::Owner);
}

#[tokio::test]
async fn admin_cannot_manage_members() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let mut admin = h.signed_in(ADMIN, "Ken").await;
    let path = format!("/console/w/{ws}/members");
    let csrf = admin.get(&path).await.csrf();
    let owner_only = Tr::new(Lang::En).t("common-error-owner-only");
    let attempts = [
        (path.clone(), vec![("user_id", OTHER)]),
        (format!("{path}/{OWNER}/remove"), vec![]),
        (format!("{path}/{OWNER}/role"), vec![("role", "admin")]),
        (format!("{path}/{ADMIN}/role"), vec![("role", "owner")]),
        (format!("{path}/{ADMIN}/remove"), vec![]),
    ];
    for (p, fields) in attempts {
        let resp = admin.post(&p, &csrf, &fields).await;
        assert_eq!(resp.status, StatusCode::FORBIDDEN, "{p}");
        assert!(has(&resp.body, &owner_only), "{p}");
    }
    let resp = admin.get(&format!("{path}/{OWNER}/remove")).await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    let members = h.store.tenant(ws).members().await.unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(
        h.store
            .tenant(ws)
            .member(ADMIN)
            .await
            .unwrap()
            .unwrap()
            .role,
        TenantRole::Admin
    );
}

#[tokio::test]
async fn owner_renames_workspace_admin_cannot() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let path = format!("/console/w/{ws}/settings");
    let tr = Tr::new(Lang::En);
    let mut admin = h.signed_in(ADMIN, "Ken").await;
    let page = admin.get(&path).await;
    assert!(has(&page.body, &tr.t("settings-delete-owner-only")));
    assert!(page.body.contains("$50.00"));
    let resp = admin.post(&path, &page.csrf(), &[("name", "Hacked")]).await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN);

    let mut owner = h.signed_in(OWNER, "Mei").await;
    let csrf = owner.get(&path).await.csrf();
    let resp = owner.post(&path, &csrf, &[("name", "")]).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    let resp = owner
        .post(&path, &csrf, &[("name", "  Acme Studio ")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.store.tenant(ws).info().await.unwrap().unwrap().name,
        "Acme Studio"
    );
    let page = owner.get(&path).await;
    assert!(has(&page.body, &tr.t("settings-flash-saved")));
}

#[tokio::test]
async fn overview_reflects_bot_and_quota() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(&page.body, &tr.t("setup-card-title")));
    assert!(has(&page.body, &tr.t("bot-status-none")));
    assert!(has(
        &page.body,
        &tr.n2("setup-progress", "done", 0, "total", 6)
    ));
    // Live connection state flows into the badge.
    h.bots.0.lock().unwrap().insert(
        ws,
        BotStatusView {
            state: BotConnectionState::Connected,
            guilds: vec![],
            last_close: None,
            connected_at: None,
        },
    );
    // Without a stored registration it is still "not registered".
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(has(&page.body, &tr.t("bot-status-none")));
}

/// gvisor-sandbox D7: when the platform's egress probe failed, the overview
/// (only for workspaces with an enabled internet agent) and the agent form
/// say that internet access is off.
#[tokio::test]
async fn egress_unavailable_notice_on_overview_and_agent_form() {
    use agents_core::sandbox::EgressStatus;
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let title = tr.t("alert-egress-unavailable-title");
    let form_text = tr.t("agents-network-egress-unavailable");
    *h.egress.0.lock().unwrap() = EgressStatus::Unavailable {
        reason: "SECRET-REASON 169.254.169.254:80 connected".into(),
    };
    // No internet agent yet: no overview banner, but the network setting
    // (the "tools and permissions" tab) explains.
    create_agent(&mut b, ws, "Plain", "plain").await;
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(!has(&page.body, &title), "{}", page.body);
    let form = b.get(&format!("/console/w/{ws}/agents/plain/tools")).await;
    assert!(has(&form.body, &form_text));
    let csrf = form.csrf();
    let mut fields = agent_fields("Researcher", "research", "claude-sonnet-5-5");
    fields.retain(|(k, _)| *k != "network");
    fields.push(("network", "egress"));
    let resp = b
        .post(&format!("/console/w/{ws}/agents"), &csrf, &fields)
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(has(&page.body, &title), "{}", page.body);
    assert!(has(
        &page.body,
        &tr.n("alert-egress-unavailable", "count", 1)
    ));
    // The operator's reason never reaches tenants.
    assert!(!page.body.contains("SECRET-REASON"));
    let edit = b
        .get(&format!("/console/w/{ws}/agents/research/tools"))
        .await;
    assert!(has(&edit.body, &form_text));
    assert!(!edit.body.contains("SECRET-REASON"));
    for status in [EgressStatus::Available, EgressStatus::Unchecked] {
        *h.egress.0.lock().unwrap() = status;
        let page = b.get(&format!("/console/w/{ws}")).await;
        assert!(!has(&page.body, &title));
        let edit = b
            .get(&format!("/console/w/{ws}/agents/research/tools"))
            .await;
        assert!(!has(&edit.body, &form_text));
    }
}

#[tokio::test]
async fn static_css_is_served() {
    let h = Harness::new().await;
    let mut b = h.browser();
    let resp = b.get("/console/static/console.css").await;
    assert_eq!(resp.status, StatusCode::OK);
    assert!(resp.body.contains("--paper"));
    assert!(
        resp.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/css")
    );
    // The display font is self-hosted; nothing points to another host.
    assert!(
        resp.body
            .contains("url(\"/console/static/fonts/bricolage-grotesque.woff2\")")
    );
    assert!(!resp.body.contains("http:") && !resp.body.contains("https:"));
    assert!(!resp.body.contains("//"));
    // The versioned URL the templates use answers the same stylesheet.
    let versioned = b.get("/console/static/console.css?v=x").await;
    assert_eq!(versioned.status, StatusCode::OK);
    assert_eq!(versioned.body, resp.body);
}

#[tokio::test]
async fn display_font_is_served_with_immutable_cache() {
    let h = Harness::new().await;
    let mut b = h.browser();
    let req = b
        .builder("GET", "/console/static/fonts/bricolage-grotesque.woff2")
        .body(Body::empty())
        .unwrap();
    let resp = b.send(req).await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.headers[header::CONTENT_TYPE], "font/woff2");
    assert_eq!(
        resp.headers[header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );
    // No session is needed, and the console's security headers still apply.
    assert!(resp.headers.contains_key(header::CONTENT_SECURITY_POLICY));
}

/// The `<link>` stylesheet URLs of a page.
fn stylesheet_links(body: &str) -> Vec<String> {
    body.split("<link rel=\"stylesheet\" href=\"")
        .skip(1)
        .map(|p| p.split('"').next().unwrap_or("").to_owned())
        .collect()
}

#[tokio::test]
async fn pages_link_the_stylesheet_with_the_version() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    // The content hash of the static files, not the package version: a
    // deploy that changes the CSS must change the URL (it is cached).
    let v = super::asset_version();
    assert_eq!(v.len(), 12);
    assert!(v.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(v, env!("CARGO_PKG_VERSION"));
    let expected = format!("/console/static/console.css?v={v}");
    let landing = h.browser().get("/").await;
    assert_eq!(stylesheet_links(&landing.body), vec![expected.clone()]);
    let login = h.browser().get("/console/login").await;
    assert_eq!(stylesheet_links(&login.body), vec![expected.clone()]);
    let mut b = h.signed_in(OWNER, "Mei").await;
    let overview = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(overview.status, StatusCode::OK);
    assert_eq!(stylesheet_links(&overview.body), vec![expected]);
}

/// The CSP directives of a response, by name.
fn csp_directives(resp: &Resp) -> std::collections::BTreeMap<String, String> {
    resp.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .split(';')
        .filter_map(|d| {
            let d = d.trim();
            let (name, value) = d.split_once(' ').unwrap_or((d, ""));
            (!name.is_empty()).then(|| (name.to_owned(), value.trim().to_owned()))
        })
        .collect()
}

#[tokio::test]
async fn console_pages_allow_only_same_origin_styles_and_fonts() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let overview = b.get(&format!("/console/w/{ws}")).await;
    let landing = h.browser().get("/").await;
    let login = h.browser().get("/console/login").await;
    for (name, page) in [
        ("overview", &overview),
        ("landing", &landing),
        ("login", &login),
    ] {
        let csp = csp_directives(page);
        assert_eq!(csp["default-src"], "'none'", "{name}");
        assert_eq!(csp["font-src"], "'self'", "{name}");
        assert_eq!(csp["style-src"], "'self' 'unsafe-inline'", "{name}");
        assert_eq!(csp["img-src"], "'self'", "{name}");
        // console-search: signed-in workspace pages may run same-origin
        // script files (never inline); the landing and login pages none.
        if name == "overview" {
            assert_eq!(csp["script-src"], "'self'", "{name}");
            assert_eq!(csp["connect-src"], "'self'", "{name}");
            assert_only_search_script(&page.body);
        } else {
            assert!(!csp.contains_key("script-src"), "{name}");
            assert!(!csp.contains_key("connect-src"), "{name}");
            assert!(!page.body.contains(" src=\""), "{name}");
            assert!(!page.body.contains("<script"), "{name}");
        }
        // Only form-action names another origin: the OAuth authorize page.
        for (directive, value) in &csp {
            if directive != "form-action" {
                assert!(
                    !value.contains("http") && !value.contains('*') && !value.contains("data:"),
                    "{name}: {directive} {value}"
                );
            }
        }
        // Stylesheets and other loaded resources stay on this origin.
        for url in stylesheet_links(&page.body) {
            assert!(
                url.starts_with('/') && !url.starts_with("//"),
                "{name}: {url}"
            );
        }
    }
}

/// The page's only script is the same-origin search dialog file, loaded
/// with `src` and no inline code (console-search).
fn assert_only_search_script(body: &str) {
    let scripts: Vec<&str> = body.split("<script").skip(1).collect();
    assert_eq!(scripts.len(), 1, "exactly one script element");
    let tag = scripts[0];
    assert!(
        tag.starts_with(" src=\"/console/static/search.js?v="),
        "same-origin search.js: {}",
        &tag[..tag.len().min(80)]
    );
    let end = tag.find('>').expect("script tag closes");
    assert!(
        tag[end + 1..].starts_with("</script>"),
        "no inline script code"
    );
    // No other element loads anything through `src`.
    assert_eq!(body.matches(" src=\"").count(), 1);
}

/// The account menu of a page, from its `<details>` to the first
/// `</details>` after it.
fn account_menu(body: &str) -> &str {
    let start = body
        .find("<details class=\"menu menu--account\">")
        .expect("account menu");
    let rest = &body[start..];
    let end = rest.find("</details>").expect("account menu end");
    &rest[..end]
}

#[tokio::test]
async fn account_menu_holds_language_and_sign_out() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let path = format!("/console/w/{ws}");
    let page = b.get(&path).await;
    assert_eq!(page.status, StatusCode::OK);
    let menu = account_menu(&page.body);
    assert!(menu.contains("action=\"/console/logout\""), "{menu}");
    assert!(menu.contains("action=\"/console/lang\""), "{menu}");
    assert!(menu.contains(&format!("name=\"csrf\" value=\"{}\"", page.csrf())));
    assert!(menu.contains(&format!("name=\"next\" value=\"{path}\"")));
    for lang in Lang::ALL {
        assert!(
            menu.contains(&format!("name=\"lang\" value=\"{}\"", lang.code())),
            "{}",
            lang.code()
        );
    }
    // The page has exactly one of each form: nothing hides a second copy
    // for some screen widths.
    assert_eq!(page.body.matches("action=\"/console/logout\"").count(), 1);
    assert_eq!(page.body.matches("action=\"/console/lang\"").count(), 1);
    // Sidebar: wordmark, workspace switcher, navigation with the current
    // page marked, members and settings after the separator.
    assert!(
        page.body
            .contains("<span class=\"oh\">oh</span>&nbsp;my agent")
    );
    assert!(page.body.contains("<details class=\"menu ws\">"));
    assert!(
        page.body
            .contains(&format!("<a href=\"{path}\" aria-current=\"page\">"))
    );
    let sep = page.body.find("class=\"nav-sep\"").expect("separator");
    let members = page.body.find(&format!("href=\"{path}/members\"")).unwrap();
    let settings = page
        .body
        .find(&format!("href=\"{path}/settings\""))
        .unwrap();
    let agents = page.body.find(&format!("href=\"{path}/agents\"")).unwrap();
    assert!(agents < sep && sep < members && members < settings);
    assert!(!page.body.contains("app-header"));
}

#[tokio::test]
async fn pages_without_a_workspace_keep_language_and_sign_out() {
    let h = Harness::new().await;
    h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let page = b.get("/console/workspaces").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("<header class=\"topbar\">"));
    assert!(page.body.contains("class=\"center-page\""));
    assert!(account_menu(&page.body).contains("action=\"/console/logout\""));
    assert!(page.body.contains("action=\"/console/lang\""));
    assert!(
        page.body
            .contains("name=\"next\" value=\"/console/workspaces\"")
    );
    // Signed out: language only.
    let login = h.browser().get("/console/login").await;
    assert!(login.body.contains("action=\"/console/lang\""));
    assert!(!login.body.contains("action=\"/console/logout\""));
}

#[tokio::test]
async fn unauthenticated_requests_go_to_login() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.browser();
    for p in [
        "/console".to_owned(),
        "/console/workspaces".to_owned(),
        "/console/workspaces/new".to_owned(),
        format!("/console/w/{ws}"),
    ] {
        let resp = b.get(&p).await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{p}");
        assert_eq!(resp.location(), "/console/login", "{p}");
    }
    let resp = b.get("/console/login").await;
    assert!(resp.headers[header::CACHE_CONTROL] == "no-store");
    assert!(resp.headers.contains_key(header::CONTENT_SECURITY_POLICY));
    assert_eq!(resp.headers[header::X_FRAME_OPTIONS], "DENY");
}

// ----- landing page (/) -----------------------------------------------------------

/// Every `src`, `href` and `action` value of a page.
fn resource_urls(body: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for attr in ["src=\"", "href=\"", "action=\""] {
        for part in body.split(attr).skip(1) {
            urls.push(part.split('"').next().unwrap_or("").to_owned());
        }
    }
    urls
}

#[tokio::test]
async fn landing_is_public_and_follows_accept_language() {
    let h = Harness::new().await;
    for (accept, lang) in [
        ("en-US,en;q=0.9", Lang::En),
        ("zh-TW,zh;q=0.9", Lang::ZhHant),
        ("ja-JP,ja;q=0.9,en;q=0.8", Lang::Ja),
    ] {
        let mut b = h.browser();
        b.accept_language = Some(accept.into());
        let page = b.get("/").await;
        assert_eq!(page.status, StatusCode::OK, "{accept}");
        let tr = Tr::new(lang);
        assert!(
            page.body
                .contains(&format!("<html lang=\"{}\">", lang.code())),
            "{accept}"
        );
        for key in [
            "landing-hero-title",
            "landing-cta-invite",
            "landing-signin-note",
            "landing-security-title",
        ] {
            assert!(has(&page.body, &tr.t(key)), "{accept}: {key}");
        }
        assert!(
            page.body
                .contains(&format!("<title>{}</title>", esc(&tr.t("landing-title"))))
        );
        assert!(tr.t("landing-title").starts_with(PRODUCT_NAME));
        assert!(page.body.contains("href=\"/console\""), "{accept}");
    }
}

#[tokio::test]
async fn landing_language_cookie_wins_over_accept_language() {
    let h = Harness::new().await;
    for lang in Lang::ALL {
        let mut b = h.browser();
        b.accept_language = Some("en-US,en;q=0.9".into());
        b.cookies.insert("lang".into(), lang.code().into());
        let page = b.get("/").await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(
            page.body
                .contains(&format!("<html lang=\"{}\">", lang.code()))
        );
        assert!(has(&page.body, &Tr::new(lang).t("landing-hero-title")));
    }
}

#[tokio::test]
async fn landing_has_console_security_headers_and_no_external_resources() {
    let h = Harness::new().await;
    let mut b = h.browser();
    let page = b.get("/").await;
    let login = h.browser().get("/console/login").await;
    for name in [
        header::CONTENT_SECURITY_POLICY,
        header::X_FRAME_OPTIONS,
        header::X_CONTENT_TYPE_OPTIONS,
        header::REFERRER_POLICY,
        header::CACHE_CONTROL,
    ] {
        assert_eq!(page.headers.get(&name), login.headers.get(&name), "{name}");
        assert!(page.headers.contains_key(&name), "{name}");
    }
    let urls = resource_urls(&page.body);
    assert!(urls.len() >= 4, "{urls:?}");
    for url in &urls {
        assert!(
            (url.starts_with('/') && !url.starts_with("//")) || url.starts_with('#'),
            "external or unexpected URL {url:?}"
        );
    }
    assert!(!page.body.contains("http://") && !page.body.contains("https://"));
    assert!(!page.body.contains("<script"));
}

#[tokio::test]
async fn landing_answers_head() {
    let h = Harness::new().await;
    let mut b = h.browser();
    let req = b.builder("HEAD", "/").body(Body::empty()).unwrap();
    let resp = b.send(req).await;
    assert_eq!(resp.status, StatusCode::OK);
    assert!(resp.body.is_empty());
    assert!(resp.headers.contains_key(header::CONTENT_SECURITY_POLICY));
}

#[tokio::test]
async fn language_switch_from_landing_returns_to_landing() {
    let h = Harness::new().await;
    let mut b = h.browser();
    b.accept_language = Some("ja-JP,ja;q=0.9".into());
    let page = b.get("/").await;
    // A first visit issues the pre-session cookie backing the form's token.
    assert!(b.cookies.contains_key(security::PRE_COOKIE));
    assert!(page.body.contains("name=\"next\" value=\"/\""));
    let resp = b
        .post(
            "/console/lang",
            &page.csrf(),
            &[("lang", "zh-Hant"), ("next", "/")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), "/");
    let page = b.get("/").await;
    assert!(page.body.contains("<html lang=\"zh-Hant\">"));
    assert!(has(
        &page.body,
        &Tr::new(Lang::ZhHant).t("landing-hero-title")
    ));
    // A second visit keeps the existing cookie.
    assert!(page.set_cookies().is_empty(), "{:?}", page.set_cookies());
}

#[tokio::test]
async fn landing_does_not_require_or_echo_a_session() {
    let h = Harness::new().await;
    let mut b = h.signed_in(OWNER, "Mei Chen").await;
    let page = b.get("/").await;
    assert_eq!(page.status, StatusCode::OK);
    let tr = Tr::new(Lang::En);
    assert!(has(&page.body, &tr.t("landing-open-console")));
    assert!(!has(&page.body, &tr.t("landing-cta-invite")));
    assert!(!page.body.contains("Mei Chen"));
    // The switcher uses the session's token; no pre-session cookie is set.
    assert!(page.set_cookies().is_empty(), "{:?}", page.set_cookies());
    let resp = b
        .post(
            "/console/lang",
            &page.csrf(),
            &[("lang", "ja"), ("next", "/")],
        )
        .await;
    assert_eq!(resp.location(), "/");
}

#[tokio::test]
async fn landing_renders_the_thread_demo_in_each_language() {
    let h = Harness::new().await;
    for lang in Lang::ALL {
        let mut b = h.browser();
        b.cookies.insert("lang".into(), lang.code().into());
        let page = b.get("/").await;
        assert_eq!(page.status, StatusCode::OK, "{lang:?}");
        let tr = Tr::new(lang);
        for key in [
            "landing-demo-label",
            "landing-demo-channel",
            "landing-demo-thread",
            "landing-demo-ask",
            "landing-demo-run",
            "landing-demo-net",
            "landing-demo-reply",
            "landing-demo-item-1",
            "landing-demo-item-2",
            "landing-demo-item-3",
            "landing-demo-schedule",
            "landing-specimen-chat",
            "landing-specimen-schedule",
            "landing-specimen-files-value",
            "landing-specimen-skills-value",
            "landing-security-lead",
            "landing-security-isolation-title",
            "landing-security-signin-title",
        ] {
            assert!(has(&page.body, &tr.t(key)), "{lang:?}: {key}");
        }
        // The demo is this language's copy, not another one's.
        for other in Lang::ALL.into_iter().filter(|o| *o != lang) {
            let ask = Tr::new(other).t("landing-demo-ask");
            assert!(!has(&page.body, &ask), "{lang:?} shows {other:?} demo");
        }
        // Fixed content: the mention names the product, the cron is literal.
        assert!(page.body.contains(&format!("@{PRODUCT_NAME}")));
        assert!(page.body.contains("0 9 * * 1"));
        assert!(page.body.contains("class=\"thread demo--discord\""));
        assert!(page.body.contains("class=\"msg play\""));
    }
}

/// The landing in `lang` on a platform offering these Google connectors.
async fn landing_with_google(gdrive: bool, gcal: bool, lang: Lang) -> String {
    let h = Harness::with_google(gdrive, gcal).await;
    let mut b = h.browser();
    b.cookies.insert("lang".into(), lang.code().into());
    let page = b.get("/").await;
    assert_eq!(page.status, StatusCode::OK);
    page.body
}

#[tokio::test]
async fn landing_without_google_never_mentions_google() {
    for lang in Lang::ALL {
        let body = landing_with_google(false, false, lang).await;
        for word in [
            "Google",
            "drive.file",
            "calendar.app.created",
            "/drive",
            "/calendar",
        ] {
            assert!(!body.contains(word), "{lang:?} mentions {word}");
        }
        // The basic demo: the sandbox run and its progress summary.
        let tr = Tr::new(lang);
        for key in [
            "landing-demo-ask",
            "landing-demo-run",
            "landing-demo-progress",
            "landing-demo-progress-steps",
            "landing-feature-cost-title",
        ] {
            assert!(has(&body, &tr.t(key)), "{lang:?}: {key}");
        }
        assert!(!has(&body, &tr.t("landing-security-scopes-title")));
    }
}

#[tokio::test]
async fn landing_lists_only_the_enabled_google_connector() {
    for lang in Lang::ALL {
        let tr = Tr::new(lang);
        let body = landing_with_google(true, false, lang).await;
        assert!(has(&body, &tr.t("landing-feature-drive-title")), "{lang:?}");
        assert!(
            has(&body, &tr.t("landing-security-scopes-drive")),
            "{lang:?}"
        );
        assert!(!body.contains("/drive"), "{lang:?}");
        assert!(
            !has(&body, &tr.t("landing-feature-calendar-title")),
            "{lang:?}"
        );
        assert!(!body.contains("calendar.app.created"), "{lang:?}");
        // One connector is not enough for the Google demo.
        assert!(!has(&body, &tr.t("landing-demo-google-ask")), "{lang:?}");
        assert!(has(&body, &tr.t("landing-demo-ask")), "{lang:?}");

        let body = landing_with_google(false, true, lang).await;
        assert!(
            has(&body, &tr.t("landing-feature-calendar-title")),
            "{lang:?}"
        );
        assert!(
            has(&body, &tr.t("landing-security-scopes-calendar")),
            "{lang:?}"
        );
        assert!(
            !has(&body, &tr.t("landing-feature-drive-title")),
            "{lang:?}"
        );
        assert!(!body.contains("drive.file"), "{lang:?}");
        assert!(!has(&body, &tr.t("landing-demo-google-ask")), "{lang:?}");
    }
}

#[tokio::test]
async fn landing_with_both_google_connectors_shows_the_google_demo() {
    for lang in Lang::ALL {
        let tr = Tr::new(lang);
        let body = landing_with_google(true, true, lang).await;
        for key in [
            "landing-feature-drive-title",
            "landing-feature-calendar-title",
            "landing-security-scopes-both",
            "landing-demo-google-ask",
            "landing-demo-google-progress",
            "landing-demo-google-progress-steps",
            "landing-demo-google-booked",
            "landing-demo-schedule",
        ] {
            assert!(has(&body, &tr.t(key)), "{lang:?}: {key}");
        }
        assert!(body.contains("drive.file") && body.contains("calendar.app.created"));
        // The Google demo has no sandbox run block and not the basic ask.
        assert!(!has(&body, &tr.t("landing-demo-ask")), "{lang:?}");
        assert!(!body.contains("class=\"run\""), "{lang:?}");
        assert_eq!(
            body.matches("<li class=\"feature\">").count(),
            7,
            "{lang:?}"
        );
    }
}

#[tokio::test]
async fn landing_explains_models_and_own_keys() {
    let body = landing_with_google(false, false, Lang::En).await;
    let tr = Tr::new(Lang::En);
    let models = tr.t("landing-feature-cost-body");
    for word in ["Claude", "OpenAI", "API key", "quota"] {
        assert!(models.contains(word), "{word}");
    }
    assert!(has(&body, &models));
    assert!(has(&body, &tr.t("landing-feature-chat-body")));
    assert!(tr.t("landing-feature-chat-body").contains("progress"));
}

/// The page's `<main>`, where the features, demo and guarantees live.
fn landing_main(body: &str) -> &str {
    let start = body.find("<main").expect("main");
    let end = body.find("</main>").expect("/main");
    &body[start..end]
}

#[tokio::test]
async fn landing_content_is_the_same_signed_in_or_not() {
    let h = Harness::with_google(true, true).await;
    let anon = h.browser().get("/").await;
    let mut member = h.signed_in(OWNER, "Mei Chen").await;
    let signed_in = member.get("/").await;
    let tr = Tr::new(Lang::En);
    let open = esc(&tr.t("landing-open-console"));
    let invite = esc(&tr.t("landing-cta-invite"));
    assert!(landing_main(&signed_in.body).contains(&open));
    assert!(!landing_main(&anon.body).contains(&open));
    assert_eq!(
        landing_main(&signed_in.body).replace(&open, &invite),
        landing_main(&anon.body),
        "only the calls to action differ"
    );
}

#[tokio::test]
async fn landing_hero_title_breaks_only_between_phrases() {
    let h = Harness::new().await;
    for lang in Lang::ALL {
        let tr = Tr::new(lang);
        let phrases = super::landing::hero_phrases(&tr);
        assert!(phrases.len() >= 2, "{lang:?}");
        let joined: String = phrases
            .iter()
            .map(|p| format!("{}{}", p.text, if p.space { " " } else { "" }))
            .collect();
        assert_eq!(joined.trim_end(), tr.t("landing-hero-title"), "{lang:?}");

        let mut b = h.browser();
        b.cookies.insert("lang".into(), lang.code().into());
        let page = b.get("/").await;
        for p in &phrases {
            assert!(
                page.body
                    .contains(&format!("<span class=\"phrase\">{}</span>", esc(&p.text))),
                "{lang:?}: {}",
                p.text
            );
        }
    }
}

// ----- 7.7 i18n -----------------------------------------------------------------

#[tokio::test]
async fn japanese_browser_gets_japanese() {
    let h = Harness::new().await;
    let mut b = h.browser();
    b.accept_language = Some("ja-JP,ja;q=0.9,en;q=0.8".into());
    let page = b.get("/console/login").await;
    assert!(page.body.contains("<html lang=\"ja\">"));
    assert!(has(&page.body, &Tr::new(Lang::Ja).t("auth-submit")));
}

#[tokio::test]
async fn chinese_variant_gets_traditional_chinese() {
    let h = Harness::new().await;
    let mut b = h.browser();
    b.accept_language = Some("zh-CN".into());
    let page = b.get("/console/login").await;
    assert!(page.body.contains("<html lang=\"zh-Hant\">"));
    assert!(has(&page.body, &Tr::new(Lang::ZhHant).t("auth-submit")));
}

#[tokio::test]
async fn unsupported_language_falls_back_to_english() {
    let h = Harness::new().await;
    let mut b = h.browser();
    b.accept_language = Some("fr-FR, de".into());
    let page = b.get("/console/login").await;
    assert!(page.body.contains("<html lang=\"en\">"));
    assert!(has(&page.body, &Tr::new(Lang::En).t("auth-submit")));
}

#[tokio::test]
async fn manual_language_choice_wins_and_persists() {
    let h = Harness::new().await;
    let mut b = h.browser();
    b.accept_language = Some("ja-JP,ja;q=0.9".into());
    let page = b.get("/console/login").await;
    // Before sign-in, protected by the pre-session token.
    let resp = b
        .post(
            "/console/lang",
            &page.csrf(),
            &[("lang", "en"), ("next", "/console/login")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), "/console/login");
    let lang_cookie = resp
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("lang="))
        .unwrap();
    assert!(lang_cookie.contains("Max-Age=31536000"));
    let page = b.get("/console/login").await;
    assert!(page.body.contains("<html lang=\"en\">"));
    assert!(has(&page.body, &Tr::new(Lang::En).t("auth-submit")));
    // Open redirects are refused.
    let resp = b
        .post(
            "/console/lang",
            &page.csrf(),
            &[("lang", "ja"), ("next", "https://evil.example/")],
        )
        .await;
    assert_eq!(resp.location(), "/console");
    // Without the token nothing changes.
    let resp = b
        .post_raw("/console/lang", &[("lang", "zh-Hant")], Some(ORIGIN))
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(b.cookies.get("lang").map(String::as_str), Some("ja"));
}

#[tokio::test]
async fn form_errors_follow_the_language() {
    let h = Harness::new().await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    b.accept_language = Some("zh-TW".into());
    let csrf = b.get("/console/workspaces/new").await.csrf();
    let resp = b
        .post(
            "/console/workspaces",
            &csrf,
            &[("code", "wrong"), ("name", "團隊")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    let zh = Tr::new(Lang::ZhHant);
    assert!(has(&resp.body, &zh.t("workspaces-error-code-invalid")));
    assert!(has(&resp.body, &zh.n("common-error-summary", "count", 1)));
    assert!(!has(
        &resp.body,
        &Tr::new(Lang::En).t("workspaces-error-code-invalid")
    ));
    // Members page errors too.
    let ws = h.workspace("Acme", OWNER).await;
    let path = format!("/console/w/{ws}/members");
    let resp = b.post(&path, &csrf, &[("user_id", "x")]).await;
    assert!(has(&resp.body, &zh.t("members-error-id-format")));
}

/// Message ids (and terms) of a `.ftl` file, with the variables each uses.
fn ftl_messages(src: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in src.lines() {
        let starts_entry = line
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '-');
        if starts_entry && let Some((id, _)) = line.split_once(" =") {
            current = Some(id.trim().to_owned());
            out.entry(id.trim().to_owned()).or_default();
        } else if line.starts_with('#') || line.trim().is_empty() {
            if line.starts_with('#') {
                current = None;
            }
            if line.trim().is_empty() {
                current = None;
            }
            continue;
        }
        if let Some(id) = &current {
            let mut rest = line;
            while let Some(i) = rest.find('$') {
                let var: String = rest[i + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                out.get_mut(id).unwrap().insert(var);
                rest = &rest[i + 1..];
            }
        }
    }
    out
}

fn locale_file(lang: &str) -> String {
    let path = format!("{}/locales/{lang}/console.ftl", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn locales_have_identical_keys_and_variables() {
    let en = ftl_messages(&locale_file("en"));
    assert!(en.len() > 400, "parsed {} keys", en.len());
    for lang in ["zh-Hant", "ja"] {
        let other = ftl_messages(&locale_file(lang));
        let a: BTreeSet<_> = en.keys().collect();
        let b: BTreeSet<_> = other.keys().collect();
        assert_eq!(
            a.symmetric_difference(&b).collect::<Vec<_>>(),
            Vec::<&&String>::new(),
            "key sets differ for {lang}"
        );
        for (k, vars) in &en {
            assert_eq!(vars, &other[k], "variables of {k} differ in {lang}");
        }
    }
}

#[test]
fn product_name_matches_the_term() {
    for lang in ["en", "zh-Hant", "ja"] {
        let src = locale_file(lang);
        let line = src
            .lines()
            .find(|l| l.starts_with("-product-name ="))
            .unwrap();
        assert_eq!(
            line.split_once('=').unwrap().1.trim(),
            PRODUCT_NAME,
            "{lang}"
        );
    }
}

#[test]
fn locales_match_the_ux_copy_deck() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/console-ux/locales");
    for lang in ["en", "zh-Hant", "ja"] {
        let docs = std::fs::read_to_string(format!("{root}/{lang}/console.ftl")).unwrap();
        assert_eq!(docs, locale_file(lang), "{lang} copy differs from docs");
    }
}

/// Every string literal that looks like a console message id, in templates
/// and in the console sources.
fn referenced_keys() -> BTreeSet<String> {
    const PREFIXES: &[&str] = &[
        "common-",
        "nav-",
        "auth-",
        "workspaces-",
        "overview-",
        "setup-",
        "alert-",
        "agents-",
        "bot-",
        "servers-",
        "roles-",
        "usage-",
        "members-",
        "settings-",
        "delete-",
        "suspended-",
        "error-",
        "landing-",
        "schedules-",
        "proposals-",
        "search-",
        "skills-",
        "chat-",
    ];
    let mut files = Vec::new();
    for dir in ["templates/console", "src/console", "src/console/chat"] {
        let path = format!("{}/{dir}", env!("CARGO_MANIFEST_DIR"));
        for entry in std::fs::read_dir(path).unwrap() {
            let p = entry.unwrap().path();
            // Test files hold fixtures, not references (e.g. a skill named
            // `chat-made`).
            if p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with("tests"))
            {
                files.push(p);
            }
        }
    }
    let mut keys = BTreeSet::new();
    for f in files {
        let src = std::fs::read_to_string(&f).unwrap();
        for part in src.split('"').skip(1).step_by(2) {
            if PREFIXES.iter().any(|p| part.starts_with(p))
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                && !part.ends_with('-')
            {
                keys.insert(part.to_owned());
            }
        }
    }
    keys
}

#[test]
fn every_referenced_key_exists() {
    let en = ftl_messages(&locale_file("en"));
    let keys = referenced_keys();
    assert!(keys.len() > 80, "found only {} keys", keys.len());
    // Literal ids that are not message keys (element ids, CSS hooks).
    let not_keys: BTreeSet<&str> = [
        "setup-h",
        "bot-h",
        "agents-h",
        "usage-h",
        "roles-h",
        "error-summary",
        "alert-body",
        "alert-icon",
        "alert-title",
        "nav-sep",
        "schedules-h",
        "proposals-h",
    ]
    .into_iter()
    .collect();
    let missing: Vec<_> = keys
        .iter()
        .filter(|k| !en.contains_key(*k) && !not_keys.contains(k.as_str()))
        .collect();
    assert!(missing.is_empty(), "missing translations: {missing:?}");
}

#[test]
fn templates_use_translations_not_literal_copy() {
    // A rough guard: no English sentence copied into a template.
    for entry in
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/templates/console")).unwrap()
    {
        let p = entry.unwrap().path();
        let src = std::fs::read_to_string(&p).unwrap();
        for phrase in ["Sign in", "Workspace", "Members", "Overview", "Settings"] {
            assert!(
                !src.contains(&format!(">{phrase}")),
                "{p:?} hard-codes {phrase:?}"
            );
        }
    }
}

// ----- stage B helpers ------------------------------------------------------------

impl ManualClock {
    fn set(&self, at: DateTime<Utc>) {
        *self.0.lock().unwrap() = at;
    }
}

impl Harness {
    /// Registers a model key of `provider` for `ws` (platform-fixed-model:
    /// keys decide which models a workspace may choose); `invalid` marks it
    /// as failed.
    async fn add_key(&self, ws: TenantId, provider: agents_store::KeyProvider, invalid: bool) {
        let tenant = self.store.tenant(ws);
        let info = tenant
            .set_model_key(
                &MasterKey::from_bytes(&[9u8; 32]).unwrap(),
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

    fn events(&self) -> Vec<ConsoleEvent> {
        self.events.0.lock().unwrap().clone()
    }

    fn set_live(&self, ws: TenantId, state: BotConnectionState, guilds: &[(&str, &str)]) {
        self.bots.0.lock().unwrap().insert(
            ws,
            BotStatusView {
                state,
                guilds: guilds
                    .iter()
                    .map(|(id, name)| BotGuild {
                        id: (*id).to_owned(),
                        name: (*name).to_owned(),
                    })
                    .collect(),
                last_close: None,
                connected_at: None,
            },
        );
    }

    /// Makes `token` a valid bot token for the mock Discord API.
    fn discord_bot(&self, token: &str, user_id: &str, name: &str, intent: bool) {
        self.discord.bots.lock().unwrap().insert(
            token.to_owned(),
            MockBot {
                user_id: user_id.to_owned(),
                username: name.to_owned(),
                application_id: format!("9{}", &user_id[1..]),
                intent,
            },
        );
    }

    fn agent(&self, ws: TenantId, slug: &str) -> Option<agents_core::AgentSpec> {
        self.directory
            .by_slug(ws, &agents_core::AgentId::new(slug).unwrap())
    }
}

/// A plausible bot token (68 characters) ending in `last4`.
fn bot_token(last4: &str) -> String {
    format!("MTA4{}{last4}", "Zq7".repeat(20))
}

/// Captures log output of the current thread (the tests' runtime is
/// single-threaded, so the console and the mock server log here).
#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl LogBuf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// Fields of a valid agent form.
fn agent_fields<'a>(name: &'a str, slug: &'a str, model: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("name", name),
        ("slug", slug),
        ("model", model),
        ("effort", "high"),
        ("instructions", "Be brief."),
        ("network", "none"),
    ]
}

async fn create_agent(b: &mut Browser, ws: TenantId, name: &str, slug: &str) -> Resp {
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    b.post(
        &format!("/console/w/{ws}/agents"),
        &csrf,
        &agent_fields(name, slug, "claude-sonnet-5-5"),
    )
    .await
}

fn usage(key: agents_core::AgentKey, cost: u64, input: u64) -> agents_store::UsageRecord {
    agents_store::UsageRecord {
        agent_key: key,
        conversation_id: None,
        run_id: agents_core::RunId::new(),
        provider: "anthropic".into(),
        model: "claude-sonnet-5-5".into(),
        input_tokens: input,
        output_tokens: 100,
        cache_creation_tokens: 10,
        cache_read_tokens: 1_000,
        cost_micros: cost,
    }
}

// ----- 7.4 agents -------------------------------------------------------------------

#[tokio::test]
async fn agent_form_validation() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}/agents/new")).await;
    assert_eq!(page.status, StatusCode::OK);
    // A workspace without keys is offered the platform model only.
    assert!(page.body.contains("value=\"claude-sonnet-5-5\""));
    assert!(!page.body.contains("value=\"claude-opus-5-5\""));
    assert!(!page.body.contains("value=\"claude-haiku-5-5\""));
    assert!(!page.body.contains("value=\"gpt-6.1-sol\""));
    assert!(has(
        &page.body,
        &tr.t2("agents-model-price", "input", "3", "output", "15")
    ));
    let csrf = page.csrf();
    let path = format!("/console/w/{ws}/agents");

    let resp = b.post(&path, &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    for key in [
        "agents-error-name-required",
        "agents-error-slug-required",
        "agents-error-model-required",
    ] {
        assert!(has(&resp.body, &tr.t(key)), "{key}");
    }

    let long = "x".repeat(agents::INSTRUCTIONS_MAX + 1);
    let long_name = "n".repeat(81);
    let resp = b
        .post(
            &path,
            &csrf,
            &[
                ("name", long_name.as_str()),
                ("slug", "Bad Slug"),
                ("model", "claude-haiku-5-5"),
                ("instructions", long.as_str()),
                ("cpus", "3"),
                ("memory_mb", "abc"),
                ("pids", "0"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &tr.msg(&Message::new("agents-error-name-length").num("max", 80))
    ));
    assert!(has(&resp.body, &tr.t("agents-error-slug-format")));
    assert!(has(
        &resp.body,
        &tr.t1(
            "agents-error-model-unavailable",
            "model",
            "claude-haiku-5-5"
        )
    ));
    assert!(has(
        &resp.body,
        &tr.t2(
            "agents-error-instructions-length",
            "count",
            "32,001",
            "max",
            "32,000"
        )
    ));
    assert!(has(
        &resp.body,
        &tr.t2(
            "agents-error-resource-max",
            "field",
            tr.t("agents-field-cpus"),
            "max",
            "2.0"
        )
    ));
    assert!(has(&resp.body, &tr.t("agents-error-resource-invalid")));
    // Input is kept.
    assert!(resp.body.contains("value=\"Bad Slug\""));
    // A catalog model the workspace has no key for names the key it needs.
    let resp = b
        .post(
            &path,
            &csrf,
            &[("name", "Ok"), ("slug", "ok"), ("model", "claude-opus-5-5")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &tr.t2(
            "agents-error-model-no-credential",
            "model",
            "claude-opus-5-5",
            "provider",
            "Anthropic"
        )
    ));
    assert!(h.directory.list(ws).is_empty());
    assert!(h.events().is_empty());
}

#[tokio::test]
async fn agent_create_is_visible_to_the_next_directory_lookup() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    // With an Anthropic key the effort is the member's to choose.
    h.add_key(ws, agents_store::KeyProvider::Anthropic, false)
        .await;
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    let mut fields = agent_fields("Writing Helper", "writer", "claude-sonnet-5-5");
    fields.extend([
        ("connectors", "gdrive"),
        ("cpus", "2"),
        ("memory_mb", ""),
        ("pids", "1024"),
        ("network", "egress"),
    ]);
    let resp = b
        .post(&format!("/console/w/{ws}/agents"), &csrf, &fields)
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    // Created: on to the new agent's page (console-visual-redesign D11).
    assert_eq!(resp.location(), format!("/console/w/{ws}/agents/writer"));
    let spec = h.agent(ws, "writer").expect("directory sees the new agent");
    assert_eq!(spec.name, "Writing Helper");
    assert_eq!(spec.model, "claude-sonnet-5-5");
    assert_eq!(spec.effort, agents_core::agent::Effort::High);
    assert_eq!(spec.network, agents_core::sandbox::NetworkMode::Egress);
    // Connectors are set on the Google services tab only.
    assert!(spec.connectors.is_empty());
    assert_eq!(
        (
            spec.resources.cpus,
            spec.resources.memory_mb,
            spec.resources.pids
        ),
        (2.0, 2048, 1024)
    );
    assert_eq!(
        h.events(),
        vec![ConsoleEvent::Tenant(
            agents_tenancy::TenantEvent::AgentChanged {
                tenant_id: ws,
                key: spec.key
            }
        )]
    );
    let agent_page = b.get(resp.location()).await;
    assert!(has(
        &agent_page.body,
        &tr.t2(
            "agents-flash-created",
            "name",
            "Writing Helper",
            "slug",
            "writer"
        )
    ));
    assert!(agent_page.body.contains("/agent bind agent:writer"));
    let list = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(list.body.contains("Writing Helper"));
    assert!(has(&list.body, &tr.t("agents-status-active")));

    // From the setup guide, back to the bind step.
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &[
                ("name", "Ops"),
                ("slug", "ops"),
                ("model", "claude-opus-5-5"),
                ("from", "setup"),
            ],
        )
        .await;
    assert_eq!(resp.location(), format!("/console/w/{ws}/setup#bind"));
    assert_eq!(
        h.agent(ws, "ops").unwrap().effort,
        agents_core::agent::Effort::Medium
    );
}

#[tokio::test]
async fn duplicate_agent_id_is_rejected_in_the_users_language() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    assert_eq!(
        create_agent(&mut b, ws, "Writer", "writer").await.status,
        StatusCode::SEE_OTHER
    );
    b.accept_language = Some("zh-TW".into());
    let resp = create_agent(&mut b, ws, "Writer 2", "writer").await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    let zh = Tr::new(Lang::ZhHant);
    assert!(has(
        &resp.body,
        &zh.t1("agents-error-slug-taken", "slug", "writer")
    ));
    assert_eq!(h.directory.list(ws).len(), 1);
    assert_eq!(h.agent(ws, "writer").unwrap().name, "Writer");
    // The same ID in another workspace is fine.
    let other = h.workspace("Other", OWNER).await;
    assert_eq!(
        create_agent(&mut b, other, "Writer", "writer").await.status,
        StatusCode::SEE_OTHER
    );
}

/// connectors-to-console D6: connectors are managed on the Google services
/// tab only; no agent form (create, full edit, tools tab) changes them.
#[tokio::test]
async fn agent_forms_never_change_connectors() {
    let h = Harness::with_gcal().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    let mut fields = agent_fields("Writer", "writer", "claude-sonnet-5-5");
    fields.push(("connectors", "gdrive"));
    let resp = b
        .post(&format!("/console/w/{ws}/agents"), &csrf, &fields)
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert!(h.agent(ws, "writer").unwrap().connectors.is_empty());

    // Enabled through the directory (as the Google services tab does).
    let key = h.agent(ws, "writer").unwrap().key;
    h.directory.enable_connector(ws, key, "gcal").await.unwrap();
    let url = format!("/console/w/{ws}/agents/writer");
    // The tools tab offers no connector checkbox.
    let page = b.get(&format!("{url}/tools")).await;
    assert!(!page.body.contains("name=\"connectors\""), "{}", page.body);
    for fields in [
        vec![
            ("section", "tools"),
            ("network", "none"),
            ("connectors", "gdrive"),
        ],
        {
            let mut f = agent_fields("Writer", "writer", "claude-sonnet-5-5");
            f.push(("connectors", "gdrive"));
            f
        },
        vec![
            ("section", "settings"),
            ("name", "Writer"),
            ("slug", "writer"),
            ("model", "claude-sonnet-5-5"),
            ("effort", "medium"),
        ],
    ] {
        let page = b.get(&url).await;
        let resp = b.post(&url, &page.csrf(), &fields).await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
        assert_eq!(
            h.agent(ws, "writer").unwrap().connectors,
            ["gcal"],
            "{fields:?}"
        );
    }
}

/// The Calendar checkbox is hidden, and a crafted form cannot enable the
/// connector, when the platform has Calendar disabled.
#[tokio::test]
async fn gcal_hidden_and_ignored_when_platform_calendar_disabled() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let page = b.get(&format!("/console/w/{ws}/agents/new")).await;
    assert!(!page.body.contains("value=\"gcal\""));
    let mut fields = agent_fields("Writer", "writer", "claude-sonnet-5-5");
    fields.push(("connectors", "gcal"));
    let resp = b
        .post(&format!("/console/w/{ws}/agents"), &page.csrf(), &fields)
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert!(!h.agent(ws, "writer").unwrap().has_connector("gcal"));
}

#[tokio::test]
async fn agent_edit_applies_without_restart() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    // A workspace key lets members choose other Claude models.
    h.add_key(ws, agents_store::KeyProvider::Anthropic, false)
        .await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    create_agent(&mut b, ws, "Writer", "writer").await;
    let key = h.agent(ws, "writer").unwrap().key;
    let page = b.get(&format!("/console/w/{ws}/agents/writer")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("value=\"Writer\""));
    assert!(page.body.contains("Be brief."));
    let tr = Tr::new(Lang::En);
    assert!(has(&page.body, &tr.t("agents-slug-change-warning")));
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents/writer"),
            &page.csrf(),
            &[
                ("name", "Writer v2"),
                ("slug", "writer2"),
                ("model", "claude-opus-5-5"),
                ("effort", "max"),
                ("instructions", "New instructions"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), format!("/console/w/{ws}/agents/writer2"));
    // The next lookup sees the change; the key (and data) stay.
    assert!(h.agent(ws, "writer").is_none());
    let spec = h.agent(ws, "writer2").unwrap();
    assert_eq!(spec.key, key);
    assert_eq!(spec.model, "claude-opus-5-5");
    assert_eq!(spec.instructions, "New instructions");
    assert_eq!(spec.resources, ResourceLimits::default());
    let page = b.get(&format!("/console/w/{ws}/agents/writer2")).await;
    assert!(has(&page.body, &tr.t("agents-flash-saved")));

    // Renaming onto another agent's ID is refused.
    create_agent(&mut b, ws, "Ops", "ops").await;
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents/writer2"),
            &page.csrf(),
            &agent_fields("Writer v2", "ops", "claude-opus-5-5"),
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &tr.t1("agents-error-slug-taken", "slug", "ops")
    ));
    assert_eq!(h.agent(ws, "writer2").unwrap().key, key);
}

#[tokio::test]
async fn agent_disable_enable_and_delete() {
    let h = Harness::new().await;
    // Usage is recorded at the wall clock: run the whole test at the wall
    // clock, so the session is not idle-expired when the page is read.
    h.clock.set(Utc::now());
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    create_agent(&mut b, ws, "Writer", "writer").await;
    let key = h.agent(ws, "writer").unwrap().key;
    h.store
        .tenant(ws)
        .record_usage(&usage(key, 1_230_000, 5_000))
        .await
        .unwrap();
    let csrf = b.get(&format!("/console/w/{ws}/agents")).await.csrf();

    let resp = b
        .post(
            &format!("/console/w/{ws}/agents/writer/disable"),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(resp.location(), format!("/console/w/{ws}/agents"));
    assert!(h.agent(ws, "writer").unwrap().disabled);
    let list = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(has(
        &list.body,
        &tr.t1("agents-flash-disabled", "name", "Writer")
    ));
    assert!(has(&list.body, &tr.t("agents-status-disabled")));
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents/writer/enable"),
            &csrf,
            &[("back", "edit")],
        )
        .await;
    assert_eq!(resp.location(), format!("/console/w/{ws}/agents/writer"));
    assert!(!h.agent(ws, "writer").unwrap().disabled);

    // Delete needs the exact ID.
    let page = b
        .get(&format!("/console/w/{ws}/agents/writer/delete"))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(
        &page.body,
        &tr.n("agents-delete-consequence-bindings", "count", 0)
    ));
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents/writer/delete"),
            &csrf,
            &[("confirm", "Writer")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &tr.t1("agents-delete-error-mismatch", "slug", "writer")
    ));
    assert!(h.agent(ws, "writer").is_some());
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents/writer/delete"),
            &csrf,
            &[("confirm", " writer ")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(h.agent(ws, "writer").is_none());
    assert!(
        h.store
            .tenant(ws)
            .agent_record(key)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        h.events().last(),
        Some(&ConsoleEvent::Tenant(
            agents_tenancy::TenantEvent::AgentChanged { tenant_id: ws, key }
        ))
    );
    let list = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(has(
        &list.body,
        &tr.t1("agents-flash-deleted", "name", "Writer")
    ));
    assert!(has(&list.body, &tr.t("agents-empty-title")));
    // Usage is kept and shown under the recorded ID.
    let usage_page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(has(
        &usage_page.body,
        &tr.t1("usage-deleted-agent", "key", "writer")
    ));
    assert!(usage_page.body.contains("$1.23"));
}

#[tokio::test]
async fn agents_with_invalid_workspace_keys_are_marked() {
    // platform-fixed-model D5: "needs attention" means an enabled agent
    // runs with a workspace key marked invalid; a model the workspace
    // cannot choose just runs on the platform model.
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    create_agent(&mut b, ws, "Writer", "writer").await;
    let make = |slug: &'static str, name: &'static str, model: &'static str| {
        h.directory.create(
            ws,
            agents_store::AgentDefinition {
                slug: agents_core::AgentId::new(slug).unwrap(),
                name: name.into(),
                model: model.into(),
                effort: Default::default(),
                network: Default::default(),
                instructions: String::new(),
                connectors: vec![],
                resources: None,
                disabled: false,
            },
        )
    };
    make("old", "Translator", "claude-haiku-4-5").await.unwrap();
    let list = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(
        !has(&list.body, &tr.t("agents-status-key-invalid")),
        "a model nobody can choose is not an attention state"
    );
    let edit = b.get(&format!("/console/w/{ws}/agents/old")).await;
    assert!(has(
        &edit.body,
        &tr.t1("agents-model-stored-retired", "model", "claude-haiku-4-5")
    ));
    assert!(!edit.body.contains("value=\"claude-haiku-4-5\""));

    h.add_key(ws, agents_store::KeyProvider::OpenAi, true).await;
    make("gpt", "Analyst", "gpt-6.1-sol").await.unwrap();
    let list = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(has(&list.body, &tr.t("agents-status-key-invalid")));
    // Problems sort first.
    let pos = |slug: &str| list.body.find(&format!("/agents/{slug}\"")).unwrap();
    assert!(pos("gpt") < pos("writer"));
    let overview = b.get(&format!("/console/w/{ws}")).await;
    assert!(has(
        &overview.body,
        &tr.n("alert-key-invalid-title", "count", 1)
    ));
    assert!(
        overview
            .body
            .contains(&format!("/console/w/{ws}/agents/gpt\""))
    );
}

#[tokio::test]
async fn agents_of_other_workspaces_are_not_found() {
    let h = Harness::new().await;
    let mine = h.workspace("Mine", OWNER).await;
    let theirs = h.workspace("Theirs", OTHER).await;
    let mut them = h.signed_in(OTHER, "Ken").await;
    create_agent(&mut them, theirs, "Secret", "secret").await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{mine}/agents")).await.csrf();
    for path in ["", "/delete"] {
        let resp = b
            .get(&format!("/console/w/{mine}/agents/secret{path}"))
            .await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND);
        assert!(!resp.body.contains("Secret"));
    }
    for (path, fields) in [
        ("/delete", vec![("confirm", "secret")]),
        ("/disable", vec![]),
        ("", agent_fields("Mine now", "secret", "claude-opus-5-5")),
    ] {
        let resp = b
            .post(
                &format!("/console/w/{mine}/agents/secret{path}"),
                &csrf,
                &fields,
            )
            .await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{path}");
    }
    let spec = h.agent(theirs, "secret").unwrap();
    assert_eq!(spec.name, "Secret");
    assert!(!spec.disabled);
    // And the other workspace's URL itself is a 404 for this user.
    assert_eq!(
        b.get(&format!("/console/w/{theirs}/agents/secret"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn agent_deletion_without_csrf_changes_nothing() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    create_agent(&mut b, ws, "Writer", "writer").await;
    let path = format!("/console/w/{ws}/agents/writer/delete");
    let resp = b
        .post_raw(&path, &[("confirm", "writer")], Some(ORIGIN))
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    let csrf = b.get(&format!("/console/w/{ws}/agents")).await.csrf();
    let resp = b
        .post_raw(
            &path,
            &[("csrf", csrf.as_str()), ("confirm", "writer")],
            Some("https://evil.test"),
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(h.agent(ws, "writer").is_some());
}

// ----- 7.5 bot, servers, workspace deletion --------------------------------------------

#[tokio::test]
async fn bot_registration_shows_status_and_never_the_token() {
    let logs = LogBuf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .finish();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(subscriber);
    // With exactly one registered dispatcher, tracing-core resolves the
    // interest of callsites first hit on *other* test threads against that
    // thread's (empty) default and caches "never", so this thread would miss
    // them. A second live dispatcher forces per-event filtering instead.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let token = bot_token("k9Qx");
    h.discord_bot(&token, "130192837465019283", "acme-helper", true);
    let mut bodies = Vec::new();

    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(has(&page.body, &tr.t("bot-status-none")));
    assert!(has(&page.body, &tr.t("bot-register-submit")));
    let csrf = page.csrf();

    // A rejected token: form error, the field is not refilled.
    let bad = bot_token("ZZZZ");
    let resp = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &bad)])
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &tr.t("bot-error-token-invalid")));
    bodies.push(resp.body.clone());
    let resp = b
        .post(
            &format!("/console/w/{ws}/bot"),
            &csrf,
            &[("token", "short")],
        )
        .await;
    assert!(has(&resp.body, &tr.t("bot-error-token-format")));
    let resp = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", "  ")])
        .await;
    assert!(has(&resp.body, &tr.t("bot-error-token-required")));
    assert!(h.events().is_empty());

    let resp = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    bodies.push(resp.body.clone());
    assert_eq!(
        h.events(),
        vec![ConsoleEvent::Tenant(
            agents_tenancy::TenantEvent::BotChanged { tenant_id: ws }
        )]
    );
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(has(
        &page.body,
        &tr.t1("bot-flash-registered", "name", "acme-helper")
    ));
    // Stored but not connected yet.
    assert!(has(&page.body, &tr.t("bot-status-connecting")));
    assert!(page.body.contains("••••••••k9Qx"));
    assert!(has(
        &page.body,
        "client_id=930192837465019283&scope=bot+applications.commands&permissions=309237746752"
    ));
    assert!(has(&page.body, &tr.t("bot-replace-submit")));
    bodies.push(page.body.clone());

    for (state, key) in [
        (BotConnectionState::Connected, "bot-status-connected"),
        (BotConnectionState::Invalid, "bot-status-invalid"),
        (BotConnectionState::IntentMissing, "bot-status-intent"),
    ] {
        h.set_live(ws, state, &[]);
        let page = b.get(&format!("/console/w/{ws}/bot")).await;
        assert!(has(&page.body, &tr.t(key)), "{key}");
        bodies.push(page.body.clone());
    }
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(has(&page.body, &tr.t("alert-intent-missing-title")));
    assert!(has(&page.body, &tr.t("bot-intent-off")));
    for path in ["", "/setup", "/bot/remove", "/servers"] {
        bodies.push(b.get(&format!("/console/w/{ws}{path}")).await.body);
    }

    for body in &bodies {
        assert!(!body.contains(&token), "token leaked into a page");
        assert!(!body.contains(&bad), "token leaked into a page");
        assert!(!body.contains("Zq7Zq7Zq7"), "token leaked into a page");
    }
    let log = logs.text();
    assert!(log.contains("bot registered"), "logs were captured");
    assert!(!log.contains(&token), "token leaked into the log");
    assert!(!log.contains("Zq7Zq7Zq7"), "token leaked into the log");
}

#[tokio::test]
async fn bot_intent_missing_recheck_and_remove() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    // Admins manage the bot too.
    let mut b = h.signed_in(ADMIN, "Ken").await;
    let tr = Tr::new(Lang::En);
    let token = bot_token("AbCd");
    h.discord_bot(&token, "130192837465019284", "helper", false);
    let csrf = b.get(&format!("/console/w/{ws}/bot")).await.csrf();
    let resp = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(has(
        &page.body,
        &tr.t1("bot-flash-registered-intent-missing", "name", "helper")
    ));
    assert!(has(&page.body, &tr.t("bot-status-intent")));
    assert!(page.body.contains("alert--warning"));
    // The checklist's intent step needs attention.
    let setup = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(has(&setup.body, &tr.t("setup-status-problem")));

    // Turned on in the Developer Portal → Check again.
    h.discord
        .bots
        .lock()
        .unwrap()
        .get_mut(&token)
        .unwrap()
        .intent = true;
    let resp = b
        .post(&format!("/console/w/{ws}/bot/recheck"), &csrf, &[])
        .await;
    assert_eq!(resp.location(), format!("/console/w/{ws}/bot"));
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(has(&page.body, &tr.t("bot-flash-recheck-ok")));
    assert!(has(&page.body, &tr.t("bot-intent-on")));
    assert_eq!(
        h.store.tenant(ws).bot().await.unwrap().unwrap().status,
        agents_store::BotStatus::Active
    );

    // Remove: confirmation page, then the bot is gone.
    let page = b.get(&format!("/console/w/{ws}/bot/remove")).await;
    assert!(has(
        &page.body,
        &tr.t1("bot-remove-title", "name", "helper")
    ));
    let before = h.events().len();
    let resp = b
        .post(&format!("/console/w/{ws}/bot/remove"), &csrf, &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(h.store.tenant(ws).bot().await.unwrap().is_none());
    assert_eq!(
        h.events()[before..],
        [ConsoleEvent::Tenant(
            agents_tenancy::TenantEvent::BotChanged { tenant_id: ws }
        )]
    );
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(has(&page.body, &tr.t("bot-flash-removed")));
    assert!(has(&page.body, &tr.t("bot-status-none")));
}

#[tokio::test]
async fn servers_allow_list_and_bot_presence() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let token = bot_token("k9Qx");
    h.discord_bot(&token, "130192837465019283", "acme-helper", true);
    let csrf = b.get(&format!("/console/w/{ws}/bot")).await.csrf();
    b.post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;
    h.set_live(
        ws,
        BotConnectionState::Connected,
        &[
            ("118726354091283746", "Acme Team"),
            ("109827364501928374", "Test Server"),
        ],
    );
    let path = format!("/console/w/{ws}/servers");
    let page = b.get(&path).await;
    assert!(has(&page.body, &tr.t("servers-empty-title")));
    assert!(has(&page.body, &tr.t("servers-unallowed-title")));

    for (id, key) in [
        ("", "servers-error-id-required"),
        ("12ab", "servers-error-id-format"),
    ] {
        let resp = b.post(&path, &csrf, &[("guild_id", id)]).await;
        assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(has(&resp.body, &tr.t(key)), "{key}");
    }
    let before = h.events().len();
    for id in ["118726354091283746", "120938475610293847"] {
        let resp = b.post(&path, &csrf, &[("guild_id", id)]).await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER);
        let page = b.get(&path).await;
        assert!(has(&page.body, &tr.t("servers-flash-added")));
    }
    assert_eq!(
        h.events()[before..],
        [
            ConsoleEvent::GuildsChanged(ws),
            ConsoleEvent::GuildsChanged(ws)
        ]
    );
    let resp = b
        .post(&path, &csrf, &[("guild_id", "118726354091283746")])
        .await;
    assert!(has(&resp.body, &tr.t("servers-error-id-duplicate")));
    let page = b.get(&path).await;
    assert!(page.body.contains("Acme Team"));
    assert!(has(&page.body, &tr.t("servers-bot-present")));
    assert!(has(&page.body, &tr.t("servers-bot-missing-badge")));
    assert!(has(
        &page.body,
        "permissions=309237746752&guild_id=120938475610293847&disable_guild_select=true"
    ));
    // Still unallowed: only the test server.
    assert!(page.body.contains("Test Server"));
    assert_eq!(
        h.store.tenant(ws).guilds().await.unwrap(),
        ["118726354091283746", "120938475610293847"]
    );

    // At most 20 servers.
    for i in 0..18 {
        h.store
            .tenant(ws)
            .allow_guild(&format!("1300000000000000{i:02}"))
            .await
            .unwrap();
    }
    let resp = b
        .post(&path, &csrf, &[("guild_id", "140000000000000000")])
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &tr.msg(&Message::new("servers-error-limit").num("max", 20))
    ));

    // Remove: confirmation page, then gone.
    let remove = format!("/console/w/{ws}/servers/120938475610293847/remove");
    assert_eq!(b.get(&remove).await.status, StatusCode::OK);
    let resp = b.post(&remove, &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(
        !h.store
            .tenant(ws)
            .is_guild_allowed("120938475610293847")
            .await
            .unwrap()
    );
    assert_eq!(
        b.get(&format!("/console/w/{ws}/servers/999/remove"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn admin_roles_add_and_remove() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    h.store
        .tenant(ws)
        .allow_guild("118726354091283746")
        .await
        .unwrap();
    let csrf = b.get(&format!("/console/w/{ws}/servers")).await.csrf();
    let path = format!("/console/w/{ws}/roles");
    let resp = b
        .post(
            &path,
            &csrf,
            &[("guild_id", "118726354091283746"), ("role_id", "x")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &tr.t("roles-error-id-format")));
    // Only allowed servers.
    let resp = b
        .post(
            &path,
            &csrf,
            &[
                ("guild_id", "999999999999999999"),
                ("role_id", "118726399991283700"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    let resp = b
        .post(
            &path,
            &csrf,
            &[
                ("guild_id", "118726354091283746"),
                ("role_id", "118726399991283700"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let resp = b
        .post(
            &path,
            &csrf,
            &[
                ("guild_id", "118726354091283746"),
                ("role_id", "118726399991283700"),
            ],
        )
        .await;
    assert!(has(&resp.body, &tr.t("roles-error-id-duplicate")));
    assert_eq!(h.store.tenant(ws).admin_roles().await.unwrap().len(), 1);
    let resp = b
        .post(
            &format!("/console/w/{ws}/roles/118726399991283700/remove"),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(h.store.tenant(ws).admin_roles().await.unwrap().is_empty());
}

#[tokio::test]
async fn admin_cannot_delete_the_workspace() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let mut b = h.signed_in(ADMIN, "Ken").await;
    let tr = Tr::new(Lang::En);
    let settings = b.get(&format!("/console/w/{ws}/settings")).await;
    assert!(has(&settings.body, &tr.t("settings-delete-owner-only")));
    assert!(!settings.body.contains(&format!("/console/w/{ws}/delete\"")));
    let page = b.get(&format!("/console/w/{ws}/delete")).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    let resp = b
        .post(
            &format!("/console/w/{ws}/delete"),
            &settings.csrf(),
            &[("confirm_name", "Acme")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    assert!(has(&resp.body, &tr.t("common-error-owner-only")));
    assert!(h.store.operator().tenant(ws).await.unwrap().is_some());
    assert!(h.events().is_empty());
}

#[tokio::test]
async fn deleting_the_workspace_removes_data_and_takes_the_bot_offline() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme Studio", OWNER).await;
    let other = h.workspace("Other", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    create_agent(&mut b, ws, "Writer", "writer").await;
    create_agent(&mut b, other, "Keep", "keep").await;
    let key = h.agent(ws, "writer").unwrap().key;
    let agent_dir = agents_tenancy::agent_dir(h.dir.path(), ws, key);
    assert!(agent_dir.exists());
    h.store
        .tenant(ws)
        .record_usage(&usage(key, 5_000_000, 10))
        .await
        .unwrap();
    let token = bot_token("k9Qx");
    h.discord_bot(&token, "130192837465019283", "acme-helper", true);
    let csrf = b.get(&format!("/console/w/{ws}/bot")).await.csrf();
    b.post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;

    let page = b.get(&format!("/console/w/{ws}/delete")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(
        &page.body,
        &tr.t1("delete-confirm-label", "name", "Acme Studio")
    ));
    let path = format!("/console/w/{ws}/delete");
    let resp = b
        .post(&path, &csrf, &[("confirm_name", "acme studio")])
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &tr.t1("delete-error-mismatch", "name", "Acme Studio")
    ));
    assert!(h.store.operator().tenant(ws).await.unwrap().is_some());

    let resp = b
        .post(&path, &csrf, &[("confirm_name", " Acme Studio ")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), "/console");
    // Data removed (usage kept), files removed, directory emptied.
    assert!(h.store.operator().tenant(ws).await.unwrap().is_none());
    assert!(h.store.tenant(ws).bot().await.unwrap().is_none());
    assert!(
        h.store
            .tenant(ws)
            .agent_record(key)
            .await
            .unwrap()
            .is_none()
    );
    assert!(h.directory.list(ws).is_empty());
    assert!(!agent_dir.exists());
    assert_eq!(h.agent(other, "keep").unwrap().name, "Keep");
    let now = Utc::now();
    assert_eq!(
        h.store
            .operator()
            .usage_summary(ws, None, now - Duration::days(1), now + Duration::days(1))
            .await
            .unwrap()
            .cost_micros,
        5_000_000
    );
    // The bot goes offline: the runtime gets `Deleted`, the log has it.
    assert_eq!(
        h.events().last(),
        Some(&ConsoleEvent::Tenant(
            agents_tenancy::TenantEvent::Deleted { tenant_id: ws }
        ))
    );
    let logged = h.store.operator().events_after(0, 100).await.unwrap();
    assert!(
        logged
            .iter()
            .any(|e| e.tenant_id == ws && e.kind == agents_store::TenantEventKind::Deleted)
    );
    // The workspace is gone for its former members.
    let home = b.get("/console/workspaces").await;
    assert!(has(
        &home.body,
        &tr.t1("delete-flash-done", "name", "Acme Studio")
    ));
    assert_eq!(
        b.get(&format!("/console/w/{ws}")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn store_event_sink_maps_console_events() {
    let store = Store::open_in_memory().await.unwrap();
    let t = store
        .operator()
        .create_tenant("Acme", OWNER)
        .await
        .unwrap()
        .id;
    let sink = StoreEventSink::new(store.clone());
    let start = store.operator().latest_event_id().await.unwrap();
    sink.emit(ConsoleEvent::Tenant(
        agents_tenancy::TenantEvent::BotChanged { tenant_id: t },
    ))
    .await
    .unwrap();
    sink.emit(ConsoleEvent::GuildsChanged(t)).await.unwrap();
    sink.emit(ConsoleEvent::SharedGuildsChanged(t))
        .await
        .unwrap();
    sink.emit(ConsoleEvent::Tenant(agents_tenancy::TenantEvent::Deleted {
        tenant_id: t,
    }))
    .await
    .unwrap();
    sink.emit(ConsoleEvent::Tenant(
        agents_tenancy::TenantEvent::AgentChanged {
            tenant_id: t,
            key: agents_core::AgentKey::derive(t, &agents_core::AgentId::new("a").unwrap()),
        },
    ))
    .await
    .unwrap();
    let kinds: Vec<_> = store
        .operator()
        .events_after(start, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            agents_store::TenantEventKind::BotChanged,
            agents_store::TenantEventKind::GuildsChanged,
            agents_store::TenantEventKind::SharedGuildsChanged,
        ]
    );
}

// ----- 7.6 usage --------------------------------------------------------------------------

#[tokio::test]
async fn usage_shows_only_this_workspace_and_matches_the_store() {
    let h = Harness::new().await;
    // Usage is recorded at the wall clock: run the whole test at the wall
    // clock, so the session is not idle-expired when the page is read.
    h.clock.set(Utc::now());
    let ws = h.workspace("Acme", OWNER).await;
    let theirs = h.workspace("Theirs", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let mut them = h.signed_in(OTHER, "Ken").await;
    let tr = Tr::new(Lang::En);
    create_agent(&mut b, ws, "Writer", "writer").await;
    create_agent(&mut b, ws, "Ops", "ops").await;
    create_agent(&mut them, theirs, "Their Agent", "spy").await;
    let (w, o, s) = (
        h.agent(ws, "writer").unwrap().key,
        h.agent(ws, "ops").unwrap().key,
        h.agent(theirs, "spy").unwrap().key,
    );
    let ts = h.store.tenant(ws);
    ts.record_usage(&usage(w, 21_800_000, 1_204_331))
        .await
        .unwrap();
    ts.record_usage(&usage(w, 1_000_000, 1_000)).await.unwrap();
    ts.record_usage(&usage(o, 9_620_000, 640_019))
        .await
        .unwrap();
    h.store
        .tenant(theirs)
        .record_usage(&usage(s, 99_990_000, 7_777_777))
        .await
        .unwrap();
    let now = h.clock.now();
    h.store
        .operator()
        .set_monthly_quota(ws, Some(40_000_000))
        .await
        .unwrap();
    // billing-accounts: anchor the paying account on the 1st so cycles
    // follow UTC months.
    let account = h.store.operator().payer_account(ws).await.unwrap().unwrap();
    assert!(h.store.billing().set_anchor(account, 1, now).await.unwrap());

    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(page.status, StatusCode::OK);
    let summary = ts
        .usage_summary(
            None,
            agents_store::usage::month_start(now),
            agents_store::usage::next_month_start(now),
        )
        .await
        .unwrap();
    assert_eq!(summary.cost_micros, 32_420_000);
    assert!(page.body.contains(&view::usd(summary.cost_micros)));
    assert!(page.body.contains("$22.80"));
    assert!(page.body.contains("$9.62"));
    assert!(page.body.contains(&format!(
        "<abbr title=\"{}\">",
        view::grouped(summary.input_tokens)
    )));
    assert!(page.body.contains(">3<"), "total calls");
    // Other workspaces' usage never shows.
    assert!(!page.body.contains("Their Agent"));
    assert!(!page.body.contains("$99.99"));
    assert!(!page.body.contains("7,777,777"));
    // Most expensive first.
    let pos = |name: &str| {
        page.body
            .find(&format!("<th scope=\"row\">{name}"))
            .unwrap()
    };
    assert!(pos("Writer") < pos("Ops"));
    // Quota: 81 % used → warning, remaining shown.
    assert!(has(
        &page.body,
        &tr.n("alert-quota-warning-title", "percent", 81)
    ));
    assert!(has(
        &page.body,
        &tr.t1("usage-quota-remaining", "remaining", "$7.58")
    ));
    assert!(has(&page.body, &tr.t("usage-quota-title")));

    // A month later the old month shows its total, without the quota.
    h.clock
        .set(agents_store::usage::next_month_start(now) + Duration::days(2));
    // (The old session expired meanwhile.)
    let mut b = h.signed_in(OWNER, "Mei").await;
    let month = now.format("%Y-%m").to_string();
    let page = b.get(&format!("/console/w/{ws}/usage?month={month}")).await;
    // Periods are named by their cycle's start date.
    let key = h
        .store
        .billing()
        .current_cycle(account, now)
        .await
        .unwrap()
        .starts_at
        .format("%Y-%m-%d")
        .to_string();
    assert!(has(
        &page.body,
        &tr.t2("usage-month-total", "month", &key, "amount", "$32.42")
    ));
    assert!(!has(&page.body, &tr.t("usage-quota-title")));
    assert!(page.body.contains("Writer"));
    // The new current month is empty.
    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(has(&page.body, &tr.t("usage-quota-title")));
    // Named by the new cycle's start (the 1st: anchored above).
    let current = agents_store::usage::month_start(h.clock.now())
        .format("%Y-%m-%d")
        .to_string();
    assert!(has(&page.body, &tr.t1("usage-empty", "month", &current)));
    // A month outside the workspace's lifetime falls back to this month.
    let page = b.get(&format!("/console/w/{ws}/usage?month=1999-01")).await;
    assert!(has(&page.body, &tr.t("usage-month-invalid")));
}

#[tokio::test]
async fn exhausted_quota_shows_banner_and_support_link() {
    let h = Harness::with_support(Some("mailto:ops@example.com")).await;
    // Usage is recorded at the wall clock: run the whole test at the wall
    // clock, so the session is not idle-expired when the page is read.
    h.clock.set(Utc::now());
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    create_agent(&mut b, ws, "Writer", "writer").await;
    let key = h.agent(ws, "writer").unwrap().key;
    h.store
        .operator()
        .set_monthly_quota(ws, Some(1_000_000))
        .await
        .unwrap();
    h.store
        .tenant(ws)
        .record_usage(&usage(key, 1_420_000, 1))
        .await
        .unwrap();
    for path in ["", "/usage"] {
        let page = b.get(&format!("/console/w/{ws}{path}")).await;
        assert!(
            has(&page.body, &tr.t("alert-quota-exhausted-title")),
            "{path}"
        );
        assert!(page.body.contains("mailto:ops@example.com"), "{path}");
        assert!(has(
            &page.body,
            &tr.t1("usage-quota-over", "amount", "$0.42")
        ));
    }
}

#[tokio::test]
async fn setup_guide_embeds_token_form_and_allow_buttons() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(has(&page.body, &tr.t("setup-invite-needs-token")));
    assert!(page.body.contains("name=\"token\""));
    let token = bot_token("k9Qx");
    h.discord_bot(&token, "130192837465019283", "acme-helper", true);
    let resp = b
        .post(
            &format!("/console/w/{ws}/bot"),
            &page.csrf(),
            &[("token", &token), ("from", "setup")],
        )
        .await;
    assert_eq!(resp.location(), format!("/console/w/{ws}/setup#invite"));
    h.set_live(
        ws,
        BotConnectionState::Connected,
        &[("118726354091283746", "Acme Team")],
    );
    let page = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(page.body.contains("permissions=309237746752"));
    assert!(has(&page.body, &tr.t("setup-invite-perm-files")));
    assert!(page.body.contains("value=\"118726354091283746\""));
    assert!(!page.body.contains(&token));
    assert!(page.body.contains("/agent bind agent:writer"));
}

#[path = "tests_schedule_pages.rs"]
mod schedule_pages;

#[path = "tests_overview.rs"]
mod overview;

#[path = "tests_acceptance_redesign.rs"]
mod acceptance_redesign;

#[path = "tests_snapshots.rs"]
mod snapshots;

#[path = "tests_agent_tabs.rs"]
mod agent_tabs;

#[path = "tests_acceptance_agent_tabs.rs"]
mod acceptance_agent_tabs;

#[path = "tests_acceptance_landing.rs"]
mod acceptance_landing;

#[path = "tests_search.rs"]
mod search_pages;

#[path = "tests_acceptance_search.rs"]
mod acceptance_search;

#[path = "tests_google_tab.rs"]
mod google_tab;

#[path = "tests_github_tab.rs"]
mod github_tab;

#[path = "tests_acceptance_google_tab.rs"]
mod acceptance_google_tab;

#[path = "tests_acceptance_drive_list.rs"]
mod acceptance_drive_list;

#[path = "tests_acceptance_gcal_multi.rs"]
mod acceptance_gcal_multi;

#[path = "tests_rate_limit.rs"]
mod rate_limit;

#[path = "tests_skills.rs"]
mod skills_tab;

#[path = "tests_acceptance_skills.rs"]
mod tests_acceptance_skills;

#[path = "tests_acceptance_skill_revisions.rs"]
mod tests_acceptance_skill_revisions;

#[path = "tests_acceptance_line_skill_mode.rs"]
mod tests_acceptance_line_skill_mode;

// ----- owner-dm-agent 4.1-4.2: default agent setting -----------------------

#[tokio::test]
async fn default_agent_setting_owner_sets_admin_cannot() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let other = h.workspace("Beta", OTHER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let tr = Tr::new(Lang::En);
    let mut owner = h.signed_in(OWNER, "Mei").await;
    assert_eq!(
        create_agent(&mut owner, ws, "Helper", "helper")
            .await
            .status,
        StatusCode::SEE_OTHER
    );
    // The first agent of a workspace is its default automatically; this test
    // is about the unset state and explicit changes, so clear it.
    assert!(h.store.tenant(ws).default_agent().await.unwrap().is_some());
    h.store.tenant(ws).set_default_agent(None).await.unwrap();
    let mut theirs = h.signed_in(OTHER, "Zed").await;
    assert_eq!(
        create_agent(&mut theirs, other, "Foreign", "foreign")
            .await
            .status,
        StatusCode::SEE_OTHER
    );
    let path = format!("/console/w/{ws}/settings");
    let post_path = format!("{path}/default-agent");

    // Everyone sees the section; only the owner sees the form.
    let page = owner.get(&path).await;
    assert!(has(&page.body, &tr.t("settings-dm-title")));
    assert!(has(&page.body, &tr.t("settings-dm-intro")));
    assert!(page.body.contains("name=\"agent\""));
    assert!(page.body.contains("value=\"helper\""));
    assert!(!page.body.contains("value=\"foreign\""));
    let csrf = page.csrf();
    let mut admin = h.signed_in(ADMIN, "Ken").await;
    let apage = admin.get(&path).await;
    assert!(has(&apage.body, &tr.t("settings-dm-title")));
    assert!(has(&apage.body, &tr.t("settings-dm-none")));
    assert!(!apage.body.contains("name=\"agent\""));

    // Admin is rejected; nothing changes.
    let resp = admin
        .post(&post_path, &apage.csrf(), &[("agent", "helper")])
        .await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    assert_eq!(h.store.tenant(ws).default_agent().await.unwrap(), None);

    // Missing CSRF changes nothing.
    let resp = owner
        .post_raw(&post_path, &[("agent", "helper")], Some(ORIGIN))
        .await;
    assert_ne!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(h.store.tenant(ws).default_agent().await.unwrap(), None);

    // Another workspace's agent (and an unknown slug) is refused.
    for slug in ["foreign", "nope"] {
        let resp = owner.post(&post_path, &csrf, &[("agent", slug)]).await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER);
        let page = owner.get(&path).await;
        assert!(has(&page.body, &tr.t("settings-dm-flash-unknown")));
        assert_eq!(h.store.tenant(ws).default_agent().await.unwrap(), None);
    }

    // Set, shown to everyone, then cleared.
    let resp = owner.post(&post_path, &csrf, &[("agent", "helper")]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(h.store.tenant(ws).default_agent().await.unwrap().is_some());
    let page = owner.get(&path).await;
    assert!(has(&page.body, &tr.t("settings-dm-flash-saved")));
    assert!(page.body.contains("value=\"helper\" selected"));
    assert!(has(&admin.get(&path).await.body, "Helper"));
    let resp = owner.post(&post_path, &csrf, &[("agent", "")]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(h.store.tenant(ws).default_agent().await.unwrap(), None);
    assert!(has(
        &owner.get(&path).await.body,
        &tr.t("settings-dm-flash-cleared")
    ));
}

#[path = "tests_security_log.rs"]
mod security_log_events;

#[path = "tests_shared_bot.rs"]
mod shared_bot;

#[path = "tests_bot_status_db.rs"]
mod bot_status_db;

#[path = "tests_acceptance_shared_bot.rs"]
mod acceptance_shared_bot;

#[path = "tests_usage_runs.rs"]
mod usage_runs;

#[path = "tests_acceptance_run_trace.rs"]
mod acceptance_run_trace;

#[path = "tests_accounts.rs"]
mod accounts;

#[path = "tests_acceptance_accounts.rs"]
mod acceptance_accounts;

#[path = "tests_quota_topup.rs"]
mod quota_topup;

#[path = "tests_acceptance_mfa.rs"]
mod acceptance_mfa;

#[path = "tests_acceptance_ops.rs"]
mod acceptance_ops;
