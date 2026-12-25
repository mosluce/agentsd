//! Blind acceptance tests of the security-hardening console-side audit log
//! (spec security-audit-log): events written by real console requests over
//! TCP through `WebServer` (so the edge layer resolves the client IP from
//! `CF-Connecting-IP` sent by a loopback peer), no secrets in the rows or in
//! the database file, one rate-limit row per window, and the owner-only
//! security log page at `GET /console/w/{ws}/security`.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_channel_discord::{BotConnectionState, BotRegistrar, BotStatusView};
use agents_core::config::{RateLimitsConfig, TenantsConfig};
use agents_core::{ResourceLimits, TenantId, TenantRole};
use agents_store::{
    EventDetail, MasterKey, NewSecurityEvent, SecretString, SecurityEvent, SecurityEventFilter,
    SecurityEventKind, SecurityLog, Store, StoreError,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agents_web::console::{
    BotStatusSource, ConsoleDeps, ConsoleEvent, DiscordOAuth, ModelFamily, ModelOption, ModelPrice,
    SystemClock, TenantEventSink,
};
use agents_web::{PublicRouter, WebServer, WebSettings};
use async_trait::async_trait;
use axum::Router;
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::IntoResponse;
use chrono::Utc;
use tokio::sync::oneshot;

const ORIGIN: &str = "https://console.test";
const CLIENT_SECRET: &str = "audit-client-secret-77e1";
const SESSION_COOKIE: &str = "__Host-agents_session";
const MODEL: &str = "claude-sonnet-5-5";
const ALICE: &str = "400000000000000001";
const BOB: &str = "400000000000000002";
const CAROL: &str = "400000000000000003";

// ----- mock Discord ------------------------------------------------------------

#[derive(Clone)]
struct FakeBot {
    user_id: String,
    app_id: String,
}

#[derive(Clone, Default)]
struct Discord {
    codes: Arc<Mutex<HashMap<String, (String, String)>>>,
    bots: Arc<Mutex<HashMap<String, FakeBot>>>,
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

async fn d_token(
    axum::extract::State(d): axum::extract::State<Discord>,
    body: String,
) -> axum::response::Response {
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    let code = form.get("code").cloned().unwrap_or_default();
    if !d.codes.lock().unwrap().contains_key(&code) {
        return (StatusCode::BAD_REQUEST, "{\"error\":\"invalid_grant\"}").into_response();
    }
    axum::Json(serde_json::json!({
        "access_token": format!("aud-access-{code}"),
        "token_type": "Bearer",
        "expires_in": 604800,
        "refresh_token": format!("aud-refresh-{code}"),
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
            serde_json::json!({"id": b.user_id, "username": "auditbot", "bot": true}),
        )
        .into_response();
    }
    let auth = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(code) = auth.strip_prefix("Bearer aud-access-") else {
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
        Some(b) => {
            axum::Json(serde_json::json!({"id": b.app_id, "flags": 1u64 << 19})).into_response()
        }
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

// ----- fakes ---------------------------------------------------------------------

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

#[derive(Clone)]
struct FrozenClock(Arc<Mutex<Instant>>);

impl FrozenClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }
    fn hook(&self) -> agents_web::edge::InstantClock {
        let c = self.0.clone();
        Arc::new(move || *c.lock().unwrap())
    }
}

// ----- harness -----------------------------------------------------------------------

struct Opts {
    rate_limits: RateLimitsConfig,
    unauth_prefixes: Vec<String>,
    /// Where security events are written; `None`: the console's own store.
    log_store: Option<Store>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            rate_limits: RateLimitsConfig {
                console_write_burst: 10_000,
                ..RateLimitsConfig::default()
            },
            unauth_prefixes: vec!["/console/login".to_owned(), "/console/auth/".to_owned()],
            log_store: None,
        }
    }
}

struct H {
    store: Store,
    discord: Discord,
    addr: SocketAddr,
    db_path: PathBuf,
    clock: FrozenClock,
    _dir: tempfile::TempDir,
    _stop: oneshot::Sender<()>,
}

impl H {
    async fn new() -> Self {
        Self::with(Opts::default()).await
    }

    async fn with(o: Opts) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("agents.db");
        let store = Store::open(&db_path).await.unwrap();
        let directory = Arc::new(
            AgentDirectory::load(
                store.clone(),
                DirectoryConfig {
                    data_dir: dir.path().join("data"),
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
        let mut oauth = DiscordOAuth::new("aud-client-id", SecretString::new(CLIENT_SECRET));
        oauth.api_base = api.clone();
        let registrar =
            BotRegistrar::new(store.clone(), MasterKey::from_bytes(&[9u8; 32]).unwrap())
                .with_api_base(api);
        let log = SecurityLog::new(o.log_store.as_ref().unwrap_or(&store));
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
            master_key: MasterKey::from_bytes(&[9u8; 32]).unwrap(),
            key_validator: Arc::new(OkKeys),
            gdrive_enabled: false,
            gcal_enabled: false,
            github: None,
            image_platform_key: false,
            google: None,
            line: None,
            directory,
            bot_status: Arc::new(NoBots),
            registrar: Arc::new(registrar),
            events: Arc::new(NoEvents),
            clock,
            egress: Arc::new(NoEgress),
            scheduler,
            rate_limits: o.rate_limits.clone(),
            security_log: Some(log.clone()),
            testing_sessions: false,
            chat: None,
        };
        let frozen = FrozenClock::new();
        let settings = WebSettings {
            rate_limits: o.rate_limits,
            unauth_prefixes: o.unauth_prefixes,
            client_ip_header: Some(HeaderName::from_static("cf-connecting-ip")),
            security_log: Some(log),
            now: frozen.hook(),
            ..WebSettings::default()
        };
        let public = PublicRouter::new().merge(agents_web::console::router(deps));
        let server = WebServer::bind("127.0.0.1:0", public, settings)
            .await
            .unwrap();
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
        Self {
            store,
            discord,
            addr,
            db_path,
            clock: frozen,
            _dir: dir,
            _stop: tx,
        }
    }

    fn browser(&self, ip: &str) -> Browser {
        Browser {
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap(),
            base: format!("http://{}", self.addr),
            cookies: BTreeMap::new(),
            ip: ip.to_owned(),
        }
    }

    async fn login(&self, user: &str, name: &str, ip: &str) -> Browser {
        let mut b = self.browser(ip);
        b.sign_in(self, user, name).await;
        b
    }

    async fn ws(&self, name: &str, owner: &str) -> TenantId {
        self.store
            .operator()
            .create_tenant(name, owner)
            .await
            .unwrap()
            .id
    }

    async fn all_events(&self) -> Vec<SecurityEvent> {
        self.store
            .security_events()
            .query(&SecurityEventFilter {
                limit: Some(100_000),
                ..SecurityEventFilter::default()
            })
            .await
            .unwrap()
    }

    /// Polls (writes happen in the background) until `pred` holds.
    async fn wait_for(
        &self,
        what: &str,
        pred: impl Fn(&[SecurityEvent]) -> bool,
    ) -> Vec<SecurityEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ev = self.all_events().await;
            if pred(&ev) {
                return ev;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {ev:#?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Resp {
    fn location(&self) -> String {
        self.headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    }
    fn csrf(&self) -> String {
        let m = "name=\"csrf\" value=\"";
        let s = self.body.find(m).unwrap_or_else(|| {
            panic!(
                "no csrf field in page (status {}): {}",
                self.status, self.body
            )
        }) + m.len();
        let e = self.body[s..].find('"').unwrap();
        self.body[s..s + e].to_owned()
    }
}

struct Browser {
    http: reqwest::Client,
    base: String,
    cookies: BTreeMap<String, String>,
    ip: String,
}

impl Browser {
    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut b = self
            .http
            .request(method, format!("{}{}", self.base, path))
            .header("cf-connecting-ip", self.ip.as_str())
            .header("accept-language", "en");
        if !self.cookies.is_empty() {
            let c = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            b = b.header("cookie", c);
        }
        b
    }

    async fn finish(&mut self, r: reqwest::Response) -> Resp {
        let status = StatusCode::from_u16(r.status().as_u16()).unwrap();
        let mut headers = HeaderMap::new();
        for (k, v) in r.headers() {
            headers.append(
                header::HeaderName::from_bytes(k.as_str().as_bytes()).unwrap(),
                header::HeaderValue::from_bytes(v.as_bytes()).unwrap(),
            );
        }
        let body = r.text().await.unwrap_or_default();
        for c in headers.get_all(header::SET_COOKIE) {
            let c = c.to_str().unwrap();
            let first = c.split(';').next().unwrap();
            let (k, v) = first.split_once('=').unwrap();
            if v.is_empty() || c.contains("Max-Age=0") {
                self.cookies.remove(k.trim());
            } else {
                self.cookies.insert(k.trim().to_owned(), v.to_owned());
            }
        }
        Resp {
            status,
            headers,
            body,
        }
    }

    async fn get(&mut self, path: &str) -> Resp {
        let r = self.req(reqwest::Method::GET, path).send().await.unwrap();
        self.finish(r).await
    }

    async fn post(&mut self, path: &str, csrf: &str, fields: &[(&str, &str)]) -> Resp {
        let mut all = vec![("csrf", csrf)];
        all.extend_from_slice(fields);
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(all)
            .finish();
        let r = self
            .req(reqwest::Method::POST, path)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", ORIGIN)
            .body(body)
            .send()
            .await
            .unwrap();
        self.finish(r).await
    }

    async fn submit(&mut self, page: &str, path: &str, fields: &[(&str, &str)]) -> Resp {
        let p = self.get(page).await;
        assert_eq!(p.status, StatusCode::OK, "GET {page}: {}", p.body);
        let csrf = p.csrf();
        self.post(path, &csrf, fields).await
    }

    async fn sign_in(&mut self, h: &H, user: &str, name: &str) {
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
        let code = format!("aud-code-{}", uuid::Uuid::new_v4().simple());
        h.discord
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

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn bot_token(tail: &str) -> String {
    format!("MTEy{}{tail}", "Qw7Zr".repeat(12) + "cd")
}

// ----- capture of tracing output --------------------------------------------------

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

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
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

// ===== 記錄安全相關事件 ===============================================================

/// Scenario 新增成員: one row with time, kind, owner's id, the new admin's
/// id, tenant and client IP.
#[tokio::test]
async fn adding_a_member_records_who_whom_tenant_and_ip() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut alice = h.login(ALICE, "Alice", "198.51.100.7").await;
    let before = Utc::now() - chrono::Duration::seconds(2);
    let r = alice
        .submit(
            &format!("/console/w/{ws}/members"),
            &format!("/console/w/{ws}/members"),
            &[("user_id", BOB)],
        )
        .await;
    assert!(
        r.status == StatusCode::SEE_OTHER || r.status == StatusCode::OK,
        "add member: {} {}",
        r.status,
        r.body
    );
    let members = h.store.tenant(ws).members().await.unwrap();
    assert!(
        members.iter().any(|m| m.user_id == BOB),
        "BOB was not added: {members:?}"
    );
    let ev = h
        .wait_for("member_added", |e| {
            e.iter().any(|e| e.kind == SecurityEventKind::MemberAdded)
        })
        .await;
    let rows: Vec<_> = ev
        .iter()
        .filter(|e| e.kind == SecurityEventKind::MemberAdded)
        .collect();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    let e = rows[0];
    assert_eq!(e.tenant, Some(ws));
    assert_eq!(e.actor_user_id.as_deref(), Some(ALICE));
    assert_eq!(e.subject.as_deref(), Some(BOB));
    assert_eq!(e.client_ip, Some(ip("198.51.100.7")));
    assert!(
        e.at >= before && e.at <= Utc::now() + chrono::Duration::seconds(2),
        "time {} not around now",
        e.at
    );
}

/// Scenario 登入失敗: a forged `state` on the OAuth callback writes a
/// failed sign-in row with client IP and reason.
#[tokio::test]
async fn forged_state_on_callback_records_login_failed_with_ip_and_reason() {
    let h = H::new().await;
    let mut b = h.browser("203.0.113.44");
    let r = b
        .get("/console/auth/callback?code=whatever&state=forged-state-0123456789")
        .await;
    assert!(
        !b.cookies.contains_key(SESSION_COOKIE),
        "forged state must not sign in ({})",
        r.status
    );
    let ev = h
        .wait_for("login_failed", |e| {
            e.iter().any(|e| e.kind == SecurityEventKind::LoginFailed)
        })
        .await;
    let rows: Vec<_> = ev
        .iter()
        .filter(|e| e.kind == SecurityEventKind::LoginFailed)
        .collect();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0].client_ip, Some(ip("203.0.113.44")));
    assert!(
        rows[0].detail.login_failure.is_some(),
        "no failure reason: {:#?}",
        rows[0]
    );
}

/// Scenario 寫入失敗不影響操作: the security log writes to a database
/// that refuses writes (a read-only copy). The operation still completes
/// and a warning about the failed write is logged.
#[tokio::test]
async fn failed_event_write_does_not_block_the_operation_and_warns() {
    let logs = Logs::default();
    let sub = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(sub);
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    // A migrated database, then made read-only and reopened.
    let ro_dir = tempfile::tempdir().unwrap();
    let ro_path = ro_dir.path().join("ro.db");
    {
        let s = Store::open(&ro_path).await.unwrap();
        // Checkpoint-free: just make sure the file exists and is migrated.
        let _ = s
            .security_events()
            .query(&SecurityEventFilter::default())
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    make_read_only(ro_dir.path());
    let ro_store = match Store::open(&ro_path).await {
        Ok(s) => s,
        Err(e) => panic!(
            "test seam unavailable: cannot open a read-only store ({e}); \
             no public seam to make security event writes fail"
        ),
    };
    // Confirm the seam: a direct write must fail.
    let direct = ro_store
        .security_events()
        .record(
            &NewSecurityEvent::new(SecurityEventKind::Logout),
            Utc::now(),
        )
        .await;
    assert!(
        direct.is_err(),
        "seam check: read-only store accepted a write"
    );

    let h = H::with(Opts {
        log_store: Some(ro_store),
        ..Opts::default()
    })
    .await;
    let ws = h.ws("Acme", ALICE).await;
    let mut alice = h.login(ALICE, "Alice", "198.51.100.8").await;
    let r = alice
        .submit(
            &format!("/console/w/{ws}/members"),
            &format!("/console/w/{ws}/members"),
            &[("user_id", CAROL)],
        )
        .await;
    assert!(
        r.status == StatusCode::SEE_OTHER || r.status == StatusCode::OK,
        "operation failed with a broken log: {} {}",
        r.status,
        r.body
    );
    assert!(
        h.store
            .tenant(ws)
            .members()
            .await
            .unwrap()
            .iter()
            .any(|m| m.user_id == CAROL),
        "member not added while the log is broken"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let t = logs.text();
        if t.lines()
            .any(|l| l.contains("WARN") && l.to_ascii_lowercase().contains("security event"))
        {
            // The warning must not echo event data.
            assert!(
                !t.lines().any(|l| l.contains("WARN") && l.contains(CAROL)),
                "warning echoes event data:\n{t}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no warning about the failed write:\n{t}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    restore_writable(ro_dir.path());
}

fn make_read_only(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();
    }
}

fn restore_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644));
    }
}

// ===== 紀錄不含祕密與對話內容 =======================================================

/// Scenario 登記 bot token: the row has kind, application id and operator;
/// the token string is in no column and nowhere in the database files.
#[tokio::test]
async fn registering_a_bot_token_keeps_the_token_out_of_the_log_and_db() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let token = bot_token("Zq9W");
    let app_id = "810000000000000777";
    h.discord.bots.lock().unwrap().insert(
        token.clone(),
        FakeBot {
            user_id: "910000000000000777".into(),
            app_id: app_id.into(),
        },
    );
    let mut alice = h.login(ALICE, "Alice", "198.51.100.9").await;
    let r = alice
        .submit(
            &format!("/console/w/{ws}/bot"),
            &format!("/console/w/{ws}/bot"),
            &[("token", token.as_str())],
        )
        .await;
    assert!(
        r.status == StatusCode::SEE_OTHER || r.status == StatusCode::OK,
        "register: {} {}",
        r.status,
        r.body
    );
    let ev = h
        .wait_for("bot_registered", |e| {
            e.iter().any(|e| e.kind == SecurityEventKind::BotRegistered)
        })
        .await;
    let rows: Vec<_> = ev
        .iter()
        .filter(|e| e.kind == SecurityEventKind::BotRegistered)
        .collect();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    let e = rows[0];
    assert_eq!(e.tenant, Some(ws));
    assert_eq!(e.actor_user_id.as_deref(), Some(ALICE));
    let dump = format!("{e:?}");
    assert!(dump.contains(app_id), "application id not recorded: {dump}");
    // No column of any row holds the token or a fragment of it.
    let all = format!("{ev:?}");
    for needle in [token.as_str(), &token[..20], &token[token.len() - 20..]] {
        assert!(
            !all.contains(needle),
            "token fragment `{needle}` in events: {all}"
        );
    }
    assert!(
        !all.contains("aud-access-") && !all.contains("aud-code-"),
        "OAuth data in events: {all}"
    );
    assert!(!all.contains(CLIENT_SECRET), "{all}");

    // Raw scan of the database files on disk.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let dir = h.db_path.parent().unwrap();
    let mut scanned = 0;
    for f in std::fs::read_dir(dir).unwrap() {
        let p = f.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if !name.starts_with("agents.db") {
            continue;
        }
        let bytes = std::fs::read(&p).unwrap();
        scanned += bytes.len();
        assert!(
            !contains(&bytes, token.as_bytes()),
            "bot token found in plaintext in {name}"
        );
    }
    assert!(scanned > 0, "no database file scanned");
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

// ===== rate limit 事件不被灌爆 ======================================================

/// Scenario 持續攻擊: 1000 refusals of one IP in one window give exactly
/// one rate-limit row.
#[tokio::test]
async fn thousand_refusals_in_one_window_record_one_rate_limit_row() {
    let h = H::with(Opts {
        rate_limits: RateLimitsConfig {
            unauth_per_minute: 5,
            unauth_burst: 5,
            console_write_burst: 10_000,
            ..RateLimitsConfig::default()
        },
        ..Opts::default()
    })
    .await;
    // `h.clock` is frozen: every request falls in the same window.
    let _ = &h.clock;
    let b = h.browser("192.0.2.200");
    let mut limited = 0;
    let mut i = 0;
    while limited < 1000 {
        i += 1;
        assert!(i < 1200, "only {limited} refusals after {i} requests");
        let r = b
            .req(reqwest::Method::GET, "/console/login")
            .send()
            .await
            .unwrap();
        if r.status().as_u16() == 429 {
            limited += 1;
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let ev = h
        .wait_for("rate_limited", |e| {
            e.iter().any(|e| e.kind == SecurityEventKind::RateLimited)
        })
        .await;
    let rows: Vec<_> = ev
        .iter()
        .filter(|e| e.kind == SecurityEventKind::RateLimited)
        .collect();
    assert_eq!(
        rows.len(),
        1,
        "expected one row for 1000 refusals: {rows:#?}"
    );
    assert_eq!(rows[0].client_ip, Some(ip("192.0.2.200")));
    assert_eq!(rows[0].tenant, None);
}

/// The same per window holds for a session hitting the console write limit.
#[tokio::test]
async fn session_flooding_console_writes_records_one_rate_limit_row() {
    let h = H::with(Opts {
        rate_limits: RateLimitsConfig {
            console_write_per_minute: 1,
            console_write_burst: 3,
            ..RateLimitsConfig::default()
        },
        ..Opts::default()
    })
    .await;
    let ws = h.ws("Acme", ALICE).await;
    let mut alice = h.login(ALICE, "Alice", "198.51.100.30").await;
    let p = alice.get(&format!("/console/w/{ws}/members")).await;
    let csrf = p.csrf();
    let mut limited = 0;
    for _ in 0..60 {
        let r = alice
            .post(
                &format!("/console/w/{ws}/members"),
                &csrf,
                &[("user_id", "x")],
            )
            .await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            limited += 1;
        }
    }
    assert!(limited >= 50, "only {limited} refusals");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let ev = h
        .wait_for("rate_limited", |e| {
            e.iter().any(|e| e.kind == SecurityEventKind::RateLimited)
        })
        .await;
    let rows: Vec<_> = ev
        .iter()
        .filter(|e| e.kind == SecurityEventKind::RateLimited)
        .collect();
    assert_eq!(
        rows.len(),
        1,
        "expected one row for the session flood: {rows:#?}"
    );
}

// ===== owner 在 console 查看安全紀錄 ================================================

async fn record(h: &H, e: NewSecurityEvent, minutes_ago: i64) {
    h.store
        .security_events()
        .record(&e, Utc::now() - chrono::Duration::minutes(minutes_ago))
        .await
        .unwrap();
}

/// Scenario owner 檢視: newest first, each with time, kind, actor and IP.
#[tokio::test]
async fn owner_sees_the_tenants_events_newest_first() {
    let h = H::new().await;
    let a = h.ws("Acme", ALICE).await;
    // Oldest to newest, distinguishable by IP and actor.
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::GuildAdded)
            .tenant(a)
            .actor("500000000000000011")
            .ip(Some(ip("10.1.1.1"))),
        300,
    )
    .await;
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::MemberRemoved)
            .tenant(a)
            .actor("500000000000000022")
            .subject("500000000000000099")
            .ip(Some(ip("10.2.2.2"))),
        200,
    )
    .await;
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::BotRemoved)
            .tenant(a)
            .actor("500000000000000033")
            .ip(Some(ip("10.3.3.3"))),
        100,
    )
    .await;
    let mut alice = h.login(ALICE, "Alice", "198.51.100.40").await;
    let r = alice.get(&format!("/console/w/{a}/security")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let pos = |s: &str| {
        r.body
            .find(s)
            .unwrap_or_else(|| panic!("`{s}` not on the page:\n{}", r.body))
    };
    let (p1, p2, p3) = (pos("10.1.1.1"), pos("10.2.2.2"), pos("10.3.3.3"));
    assert!(p3 < p2 && p2 < p1, "not newest first: {p3} {p2} {p1}");
    for actor in [
        "500000000000000011",
        "500000000000000022",
        "500000000000000033",
    ] {
        assert!(r.body.contains(actor), "actor {actor} not shown");
    }
}

/// Scenario admin 嘗試檢視: refused, saying only owners can view.
#[tokio::test]
async fn admin_cannot_view_the_security_log() {
    let h = H::new().await;
    let a = h.ws("Acme", ALICE).await;
    h.store
        .tenant(a)
        .add_member(BOB, TenantRole::Admin)
        .await
        .unwrap();
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::GuildAdded)
            .tenant(a)
            .actor(ALICE)
            .ip(Some(ip("10.9.9.9"))),
        5,
    )
    .await;
    let mut bob = h.login(BOB, "Bob", "198.51.100.41").await;
    let r = bob.get(&format!("/console/w/{a}/security")).await;
    assert!(
        r.status == StatusCode::FORBIDDEN,
        "admin got {}: {}",
        r.status,
        r.body
    );
    assert!(!r.body.contains("10.9.9.9"), "admin sees log rows");
    assert!(
        r.body.to_ascii_lowercase().contains("owner"),
        "refusal does not say only owners can view:\n{}",
        r.body
    );
}

/// Scenario 他租戶的紀錄: owner of A and member of B sees none of B's rows
/// (nor tenant-less rows) on A's page.
#[tokio::test]
async fn owners_page_never_shows_other_tenants_or_tenantless_rows() {
    let h = H::new().await;
    let a = h.ws("Acme", ALICE).await;
    let b = h.ws("Beta", CAROL).await;
    h.store
        .tenant(b)
        .add_member(ALICE, TenantRole::Admin)
        .await
        .unwrap();
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::GuildAdded)
            .tenant(a)
            .actor(ALICE)
            .ip(Some(ip("10.10.0.1"))),
        10,
    )
    .await;
    for (i, kind) in [
        SecurityEventKind::MemberAdded,
        SecurityEventKind::BotRegistered,
        SecurityEventKind::GuildRemoved,
    ]
    .into_iter()
    .enumerate()
    {
        record(
            &h,
            NewSecurityEvent::new(kind)
                .tenant(b)
                .actor("600000000000000077")
                .subject(format!("60000000000000088{i}"))
                .ip(Some(ip(&format!("172.16.66.{i}")))),
            5,
        )
        .await;
    }
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::LoginFailed)
            .actor(ALICE)
            .ip(Some(ip("172.31.99.99"))),
        3,
    )
    .await;
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::RateLimited).ip(Some(ip("172.31.99.98"))),
        2,
    )
    .await;
    // ALICE's own sign-in (tenant-less as far as the spec requires).
    let mut alice = h.login(ALICE, "Alice", "198.51.100.42").await;
    let r = alice.get(&format!("/console/w/{a}/security")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(
        r.body.contains("10.10.0.1"),
        "A's own row missing:\n{}",
        r.body
    );
    for leak in [
        "600000000000000077",
        "600000000000000880",
        "600000000000000881",
        "600000000000000882",
        "172.16.66.",
        "172.31.99.99",
        "172.31.99.98",
    ] {
        assert!(
            !r.body.contains(leak),
            "`{leak}` leaked onto A's page:\n{}",
            r.body
        );
    }
    // And B's page is not reachable by ALICE (admin there).
    let rb = alice.get(&format!("/console/w/{b}/security")).await;
    assert_ne!(rb.status, StatusCode::OK, "admin of B can view B's log");
    // Detail is fine to construct, ensure type is used.
    let _ = EventDetail::default();
}
