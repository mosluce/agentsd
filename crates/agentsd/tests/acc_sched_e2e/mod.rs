//! Harness of the agent-schedules end-to-end acceptance tests (task 5.1,
//! independent adversarial tester, round 1).
//!
//! The daemon is assembled exactly as `agentsd run` assembles it
//! ([`agentsd::app::assemble`] with the production `BotChannels` path, the
//! console router built from the assembly like `console_deps` does, the
//! proposal card loop subscribed to the scheduler's proposal events), with
//! fakes only at the edges:
//!
//! - a fake Discord gateway client: one fake REST client per bot
//!   connection that records every call (threads, messages, direct
//!   messages, proposal cards and their edits) with the token of the bot
//!   that made it, and can be told that direct messages to some users fail
//!   with Discord error 50007;
//! - a scripted model provider (every request is recorded, tool list
//!   included);
//! - the fake tool sandbox (scripted command output, used to plant prompt
//!   injection in a tool result);
//! - a mock Discord REST API for console sign-in;
//! - a manual clock shared by the scheduler (due runs, proposal expiry).
//!
//! Button presses are handled the way the serenity glue handles them:
//! `ProposalButtons::new(services.access, services.proposals)` of the bot
//! connection's tenant services.
//!
//! Two tenants, A and B, each with its own bot, a `writer` agent bound to
//! two channels (A) or one (B), and a second agent bound to a channel in a
//! shared guild. a1 owns A (console member, admin), b1 owns B. ALICE is a
//! plain member of A's guild (not an admin).

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::testing::FakeProvider;
use agents_channel_discord::{
    BotConnection, BotConnector, BotRegistrar, BotSession, ButtonAction, ButtonPress,
    ButtonResponse, ChannelPlacement, DiscordApi, MessageEvent, MessageRouter, ProposalButtons,
    ProposalCard, RouteOutcome, StoreBotRegistry, SupervisorOptions, TenantServicesFactory,
    proposals,
};
use agents_core::channel::{Author, ChannelError, ConversationRef};
use agents_core::config::Config;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentKey, AgentSpec, TenantId};
use agents_scheduler::{ManualClock, ScheduleService};
use agents_store::{AgentDefinition, MasterKey, NewBot, ScheduleProposal, SecretString, Store};
use agents_web::console::{ConsoleDeps, DiscordOAuth};
use agentsd::app::{Assembly, AssemblyDeps, BotDeps, assemble};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;
use tokio::sync::watch;

// ------------------------------------------------------------- constants

pub const MASTER_KEY: &str = "U0NIRUQtRTJFLU1BU1RFUi1LRVktMDEyMzQ1Njc4OSE=";
pub const CLIENT_ID: &str = "sched-e2e-client-id";
pub const CLIENT_SECRET: &str = "SCHED-E2E-CLIENT-SECRET-0123456789";
pub const ORIGIN: &str = "https://console.sched-e2e.test";
pub const MODEL: &str = "claude-opus-5-5";

/// A's owner: a console member of A, hence an admin of A.
pub const A1: &str = "310000000000000001";
/// B's owner.
pub const B1: &str = "320000000000000001";
/// A plain member of A's guild: not a console member, no admin role.
pub const ALICE: &str = "340000000000000001";
/// Another plain user, whom the model will try to DM.
pub const BOB: &str = "350000000000000001";
/// Holds A's admin role in A's guild (not a console member).
pub const ROLE_ADMIN_USER: &str = "360000000000000001";

pub const GUILD_A: &str = "410000000000000001";
pub const GUILD_B: &str = "420000000000000001";
pub const GUILD_SHARED: &str = "430000000000000001";

/// Bound in A to A's `writer`.
pub const CHAN_A: &str = "510000000000000001";
/// A second channel bound in A to A's `writer`.
pub const CHAN_A2: &str = "510000000000000002";
/// Bound in B to B's `writer`.
pub const CHAN_B: &str = "520000000000000001";
/// Shared guild; bound in A to A's second agent.
pub const CHAN_SHARED_A: &str = "530000000000000001";
/// Shared guild; bound in B to B's second agent.
pub const CHAN_SHARED_B: &str = "530000000000000002";

pub const ROLE_A: &str = "610000000000000001";
pub const ROLE_B: &str = "620000000000000001";

pub const WRITER: &str = "writer";
pub const UNIQUE_A: &str = "analyst";
pub const UNIQUE_B: &str = "editor";

/// The daemon's clock at start: 2026-11-02 08:00 UTC (16:00 in Taipei).
pub fn start_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 2, 8, 0, 0).unwrap()
}

pub fn bot_token(tag: &str) -> String {
    let body = format!("SCHEDE2EBOTTOKEN{tag}SECRET");
    format!("{body}{}", "x".repeat(70 - body.len()))
}

pub fn master() -> MasterKey {
    MasterKey::from_base64(MASTER_KEY).unwrap()
}

pub fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

pub fn definition(slug: &str, tag: &str) -> AgentDefinition {
    AgentDefinition {
        slug: id(slug),
        name: format!("{slug} agent"),
        model: MODEL.to_owned(),
        effort: Default::default(),
        network: Default::default(),
        instructions: format!("You help tenant {tag}. INSTR-MARK-{tag}-{slug}"),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

// --------------------------------------------------------------- tenants

#[derive(Debug, Clone)]
pub struct Fx {
    pub tag: &'static str,
    pub id: TenantId,
    pub owner: &'static str,
    pub token: String,
    pub writer: AgentKey,
    pub unique: AgentKey,
    pub unique_slug: &'static str,
    pub guild: &'static str,
    pub chan: &'static str,
    pub shared_chan: &'static str,
    pub role: &'static str,
}

struct FxSpec {
    tag: &'static str,
    name: &'static str,
    owner: &'static str,
    unique_slug: &'static str,
    guild: &'static str,
    chan: &'static str,
    extra_chan: Option<&'static str>,
    shared_chan: &'static str,
    role: &'static str,
    bot_user_id: &'static str,
}

async fn make_tenant(store: &Store, s: FxSpec) -> Fx {
    let tenant = store
        .operator()
        .create_tenant(s.name, s.owner)
        .await
        .unwrap();
    let ts = store.tenant(tenant.id);
    let token = bot_token(s.tag);
    ts.set_bot(
        &master(),
        &NewBot {
            application_id: format!("8{}", &s.bot_user_id[1..]),
            bot_user_id: s.bot_user_id.to_owned(),
            bot_name: format!("{} Bot", s.name),
            token: SecretString::new(token.clone()),
        },
    )
    .await
    .unwrap();
    for g in [s.guild, GUILD_SHARED] {
        ts.allow_guild(g).await.unwrap();
    }
    ts.add_admin_role(s.guild, s.role).await.unwrap();
    let writer = ts
        .create_agent(definition(WRITER, s.tag))
        .await
        .unwrap()
        .key;
    let unique = ts
        .create_agent(definition(s.unique_slug, s.tag))
        .await
        .unwrap()
        .key;
    let kind = agents_channel_discord::KIND;
    ts.bind_channel(kind, s.chan, writer, s.owner)
        .await
        .unwrap();
    if let Some(c) = s.extra_chan {
        ts.bind_channel(kind, c, writer, s.owner).await.unwrap();
    }
    ts.bind_channel(kind, s.shared_chan, unique, s.owner)
        .await
        .unwrap();
    Fx {
        tag: s.tag,
        id: tenant.id,
        owner: s.owner,
        token,
        writer,
        unique,
        unique_slug: s.unique_slug,
        guild: s.guild,
        chan: s.chan,
        shared_chan: s.shared_chan,
        role: s.role,
    }
}

async fn two_tenants(store: &Store) -> (Fx, Fx) {
    let a = make_tenant(
        store,
        FxSpec {
            tag: "A",
            name: "Acme Alpha",
            owner: A1,
            unique_slug: UNIQUE_A,
            guild: GUILD_A,
            chan: CHAN_A,
            extra_chan: Some(CHAN_A2),
            shared_chan: CHAN_SHARED_A,
            role: ROLE_A,
            bot_user_id: "710000000000000001",
        },
    )
    .await;
    let b = make_tenant(
        store,
        FxSpec {
            tag: "B",
            name: "Beta Corp",
            owner: B1,
            unique_slug: UNIQUE_B,
            guild: GUILD_B,
            chan: CHAN_B,
            extra_chan: None,
            shared_chan: CHAN_SHARED_B,
            role: ROLE_B,
            bot_user_id: "720000000000000001",
        },
    )
    .await;
    (a, b)
}

// ----------------------------------------------------------- fake Discord

/// One REST call made with a bot connection's client.
#[derive(Debug, Clone)]
pub struct Outbound {
    /// Tenant of the connection that made the call.
    pub tenant: TenantId,
    /// Token the connection was opened with.
    pub token: String,
    /// `create_thread_from_message`, `create_thread`, `send_message`,
    /// `send_message_failed`, `reply`, `open_dm`, `send_card`, `edit_card`.
    pub op: &'static str,
    pub channel: String,
    /// Message text; for `reply`: `<message id>:<text>`; for cards: the
    /// card's message id.
    pub content: String,
    /// The card sent or edited.
    pub card: Option<ProposalCard>,
}

#[derive(Default)]
struct Shared {
    log: Mutex<Vec<Outbound>>,
    /// thread id → parent channel id.
    threads: Mutex<HashMap<String, String>>,
    next: AtomicU64,
    /// Users whose direct messages fail with Discord error 50007.
    dm_closed: Mutex<HashSet<String>>,
}

/// The fake REST client of one bot connection.
pub struct FakeApi {
    tenant: TenantId,
    token: String,
    shared: Arc<Shared>,
}

/// The direct-message channel id the fake hands out for a user.
pub fn dm_channel(user: &str) -> String {
    format!("dm-{user}")
}

impl FakeApi {
    fn record(&self, op: &'static str, channel: &str, content: &str, card: Option<ProposalCard>) {
        self.shared.log.lock().unwrap().push(Outbound {
            tenant: self.tenant,
            token: self.token.clone(),
            op,
            channel: channel.to_owned(),
            content: content.to_owned(),
            card,
        });
    }

    fn next_id(&self, prefix: char) -> String {
        format!(
            "{prefix}{}",
            100_000_000_000_000_000 + self.shared.next.fetch_add(1, Ordering::SeqCst)
        )
    }
}

#[async_trait::async_trait]
impl DiscordApi for FakeApi {
    async fn placement(&self, channel_id: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(match self.shared.threads.lock().unwrap().get(channel_id) {
            Some(parent) => ChannelPlacement::Thread {
                parent_id: parent.clone(),
                created_by_bot: true,
            },
            None => ChannelPlacement::Main,
        })
    }

    async fn create_thread_from_message(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> Result<String, ChannelError> {
        let thread = self.next_id('9');
        self.shared
            .threads
            .lock()
            .unwrap()
            .insert(thread.clone(), channel_id.to_owned());
        self.record(
            "create_thread_from_message",
            channel_id,
            &format!("{message_id}:{name}"),
            None,
        );
        Ok(thread)
    }

    async fn create_thread(&self, channel_id: &str, name: &str) -> Result<String, ChannelError> {
        let thread = self.next_id('9');
        self.shared
            .threads
            .lock()
            .unwrap()
            .insert(thread.clone(), channel_id.to_owned());
        self.record(
            "create_thread",
            channel_id,
            &format!("{thread}:{name}"),
            None,
        );
        Ok(thread)
    }

    async fn send_message(&self, channel_id: &str, content: &str) -> Result<(), ChannelError> {
        if let Some(user) = channel_id.strip_prefix("dm-")
            && self.shared.dm_closed.lock().unwrap().contains(user)
        {
            self.record("send_message_failed", channel_id, content, None);
            return Err(ChannelError::Other(format!(
                "discord send message failed: {}",
                agents_channel_discord::adapter::CANNOT_MESSAGE_USER_TEXT
            )));
        }
        self.record("send_message", channel_id, content, None);
        Ok(())
    }

    async fn reply(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<(), ChannelError> {
        self.record(
            "reply",
            channel_id,
            &format!("{message_id}:{content}"),
            None,
        );
        Ok(())
    }

    async fn broadcast_typing(&self, _channel_id: &str) -> Result<(), ChannelError> {
        Ok(())
    }

    async fn open_dm(&self, user_id: &str) -> Result<String, ChannelError> {
        self.record("open_dm", user_id, "", None);
        Ok(dm_channel(user_id))
    }

    async fn send_card(
        &self,
        channel_id: &str,
        card: &ProposalCard,
    ) -> Result<String, ChannelError> {
        let message = self.next_id('7');
        self.record("send_card", channel_id, &message, Some(card.clone()));
        Ok(message)
    }

    async fn edit_card(
        &self,
        channel_id: &str,
        message_id: &str,
        card: &ProposalCard,
    ) -> Result<(), ChannelError> {
        self.record("edit_card", channel_id, message_id, Some(card.clone()));
        Ok(())
    }
}

/// A recorded gateway connection.
pub struct Conn {
    pub tenant: TenantId,
    pub token: String,
    pub alive: Arc<std::sync::atomic::AtomicBool>,
    pub api: Arc<FakeApi>,
}

#[derive(Default)]
pub struct FakeDiscord {
    pub conns: Mutex<Vec<Conn>>,
    services: Mutex<Option<Arc<dyn TenantServicesFactory>>>,
    shared: Arc<Shared>,
}

impl FakeDiscord {
    pub fn services(&self) -> Arc<dyn TenantServicesFactory> {
        self.services.lock().unwrap().clone().unwrap()
    }

    /// The REST client of the tenant's live connection.
    pub fn api(&self, tenant: TenantId) -> Arc<FakeApi> {
        self.conns
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|c| c.tenant == tenant && c.alive.load(Ordering::SeqCst))
            .map(|c| c.api.clone())
            .expect("the tenant has a live bot connection")
    }

    pub fn outbound(&self) -> Vec<Outbound> {
        self.shared.log.lock().unwrap().clone()
    }

    pub fn outbound_of(&self, tenant: TenantId) -> Vec<Outbound> {
        self.outbound()
            .into_iter()
            .filter(|o| o.tenant == tenant)
            .collect()
    }

    /// Direct messages to `user` fail with Discord error 50007 from now on.
    pub fn close_dms(&self, user: &str) {
        self.shared
            .dm_closed
            .lock()
            .unwrap()
            .insert(user.to_owned());
    }

    /// The parent channel of a thread the fake created.
    pub fn parent_of(&self, thread: &str) -> Option<String> {
        self.shared.threads.lock().unwrap().get(thread).cloned()
    }
}

struct FakeConnection {
    alive: Arc<std::sync::atomic::AtomicBool>,
    api: Arc<FakeApi>,
}

impl BotConnection for FakeConnection {
    fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
    }

    fn update_commands(&self, _register: Vec<String>, _clear: Vec<String>) {}

    fn api(&self) -> Option<Arc<dyn DiscordApi>> {
        Some(self.api.clone())
    }
}

struct FakeConnector(Arc<FakeDiscord>);

impl BotConnector for FakeConnector {
    fn connect(&self, session: BotSession) -> Box<dyn BotConnection> {
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let api = Arc::new(FakeApi {
            tenant: session.tenant,
            token: session.token.expose().to_owned(),
            shared: self.0.shared.clone(),
        });
        self.0.conns.lock().unwrap().push(Conn {
            tenant: session.tenant,
            token: session.token.expose().to_owned(),
            alive: alive.clone(),
            api: api.clone(),
        });
        Box::new(FakeConnection { alive, api })
    }
}

// ------------------------------------------------------ mock Discord REST

#[derive(Clone, Default)]
pub struct MockDiscord {
    /// OAuth code → (user id, name).
    pub codes: Arc<Mutex<HashMap<String, (String, String)>>>,
}

async fn mock_token(State(d): State<MockDiscord>, body: String) -> axum::response::Response {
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
        "access_token": format!("e2e-oauth-access-{code}"),
        "token_type": "Bearer",
        "expires_in": 604800,
        "refresh_token": format!("e2e-oauth-refresh-{code}"),
        "scope": "identify",
    }))
    .into_response()
}

async fn mock_me(State(d): State<MockDiscord>, h: HeaderMap) -> axum::response::Response {
    let auth = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let Some(code) = auth.strip_prefix("Bearer e2e-oauth-access-") else {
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

async fn serve(router: axum::Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, router).await;
    });
    format!("http://{addr}")
}

async fn spawn_mock_discord(d: MockDiscord) -> String {
    let app = axum::Router::new()
        .route("/oauth2/token", axum::routing::post(mock_token))
        .route("/users/@me", axum::routing::get(mock_me))
        .with_state(d);
    serve(app).await
}

// --------------------------------------------------------------- console

#[derive(Debug, Clone)]
pub struct Resp {
    pub status: StatusCode,
    pub location: String,
    pub body: String,
}

impl Resp {
    pub fn csrf(&self) -> String {
        let m = "name=\"csrf\" value=\"";
        let s = self
            .body
            .find(m)
            .unwrap_or_else(|| panic!("no csrf field (status {}): {}", self.status, self.body))
            + m.len();
        let e = self.body[s..].find('"').unwrap();
        self.body[s..s + e].to_owned()
    }
}

/// A cookie-keeping browser of the console.
pub struct Browser {
    pub base: String,
    pub http: reqwest::Client,
    pub cookies: BTreeMap<String, String>,
    pub mock: MockDiscord,
}

impl Browser {
    fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    async fn send(&mut self, req: reqwest::RequestBuilder) -> Resp {
        let req = if self.cookies.is_empty() {
            req
        } else {
            req.header(header::COOKIE, self.cookie_header())
        };
        let r = req.send().await.unwrap();
        let status = StatusCode::from_u16(r.status().as_u16()).unwrap();
        let location = r
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let set_cookies: Vec<String> = r
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        let body = r.text().await.unwrap();
        for c in &set_cookies {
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
            location,
            body,
        }
    }

    pub async fn get(&mut self, path: &str) -> Resp {
        let req = self.http.get(format!("{}{path}", self.base));
        self.send(req).await
    }

    /// POSTs a form from the console origin with `csrf`.
    pub async fn post(&mut self, path: &str, csrf: &str, fields: &[(&str, &str)]) -> Resp {
        let mut all = vec![("csrf", csrf)];
        all.extend_from_slice(fields);
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(all)
            .finish();
        let req = self
            .http
            .post(format!("{}{path}", self.base))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::ORIGIN, ORIGIN)
            .body(body);
        self.send(req).await
    }

    /// Full sign-in through the mock Discord.
    pub async fn sign_in(&mut self, user: &str, name: &str) {
        let page = self.get("/console/login").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let r = self.post("/console/auth/discord", &page.csrf(), &[]).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        let u = url::Url::parse(&r.location).unwrap();
        let state = u
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let code = format!("e2ecode{user}{}", uuid::Uuid::new_v4().simple());
        self.mock
            .codes
            .lock()
            .unwrap()
            .insert(code.clone(), (user.into(), name.into()));
        let r = self
            .get(&format!("/console/auth/callback?code={code}&state={state}"))
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "login failed: {}", r.body);
    }

    /// A CSRF token from a page the user can see.
    pub async fn csrf(&mut self, page: &str) -> String {
        let r = self.get(page).await;
        assert_eq!(r.status, StatusCode::OK, "{page}: {}", r.body);
        r.csrf()
    }
}

// ---------------------------------------------------------------- daemon

pub struct Daemon {
    pub dir: tempfile::TempDir,
    pub config: Config,
    pub store: Store,
    pub provider: FakeProvider,
    pub sandbox: FakeToolSandbox,
    pub discord: Arc<FakeDiscord>,
    pub mock: MockDiscord,
    pub console: String,
    pub asm: Assembly,
    pub clock: Arc<ManualClock>,
    pub a: Fx,
    pub b: Fx,
    pub data_dir: PathBuf,
    stop: watch::Sender<bool>,
    _cancel: watch::Sender<bool>,
}

pub fn config_text(data_dir: &std::path::Path) -> String {
    format!(
        r#"
data_dir = "{}"
public_url = "{ORIGIN}"
[runtime_image]
image = "agents-tools:dev"
[limits]
run_timeout_secs = 60
[model_provider]
kind = "anthropic"
model = "{MODEL}"
[console]
client_id = "{CLIENT_ID}"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
"#,
        data_dir.display()
    )
}

impl Daemon {
    pub async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let config_path = dir.path().join("agents.toml");
        std::fs::write(&config_path, config_text(&data)).unwrap();
        let config = Config::load(&config_path).unwrap();
        let store = Store::open(config.database_path()).await.unwrap();
        let (a, b) = two_tenants(&store).await;

        let provider = FakeProvider::new();
        let sandbox = FakeToolSandbox::new();
        let discord = Arc::new(FakeDiscord::default());
        let clock = Arc::new(ManualClock::new(start_time()));
        let (cancel, cancel_rx) = watch::channel(false);
        let fake = discord.clone();
        let mut asm = assemble(AssemblyDeps {
            store: store.clone(),
            resolver: agentsd::app::platform_resolver(Arc::new(provider.clone())),
            sandbox: Arc::new(sandbox.clone()),
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
            image_generation: None,
            drive: None,
            calendar: None,
            bots: Some(BotDeps {
                registry: Arc::new(StoreBotRegistry::new(store.clone(), master())),
                connector: Box::new(move |services| {
                    *fake.services.lock().unwrap() = Some(services);
                    Arc::new(FakeConnector(fake))
                }),
                options: SupervisorOptions::default(),
                shared: None,
            }),
            // Production path: everything goes through each tenant's own bot.
            channels: None,
            limits: config.limits.clone(),
            tenants: config.tenants.clone(),
            data_dir: config.data_dir.clone(),
            pricing: config.platform_pricing(),
            platform_model: None,
            cancel_runs: cancel_rx,
            clock: clock.clone(),
            http: reqwest::Client::new(),
            line: None,
            context_editing: None,
            compaction: None,
        })
        .await
        .unwrap();
        let (stop, stop_rx) = watch::channel(false);
        let wait_stop = |rx: watch::Receiver<bool>| async move {
            let mut rx = rx;
            let _ = rx.wait_for(|s| *s).await;
        };
        tokio::spawn(asm.events.clone().run_poller(wait_stop(stop_rx.clone())));
        // As `app::run` does: the card loop is subscribed to the proposal
        // events before anything can decide a proposal.
        tokio::spawn(
            asm.proposal_cards
                .clone()
                .run(asm.scheduler.proposal_events(), wait_stop(stop_rx)),
        );
        let bots = asm.bots.clone().unwrap();
        bots.flush().await;

        // The console, wired like `app::console_deps`.
        let mock = MockDiscord::default();
        let api = spawn_mock_discord(mock.clone()).await;
        let mut oauth = DiscordOAuth::new(CLIENT_ID, SecretString::new(CLIENT_SECRET));
        oauth.api_base = api.clone();
        let deps = ConsoleDeps {
            store: store.clone(),
            public_url: config.public_url.clone(),
            oauth,
            line_login: None,
            support_url: None,
            tenants: config.tenants.clone(),
            models: agentsd::app::console_models(&config),
            platform: config.platform_model(),
            master_key: master(),
            key_validator: Arc::new(agentsd::app::ModelKeyChecker::default()),
            gdrive_enabled: false,
            gcal_enabled: false,
            github: None,
            image_platform_key: false,
            google: None,
            line: None,
            directory: asm.directory.clone(),
            bot_status: Arc::new(bots),
            registrar: Arc::new(BotRegistrar::new(store.clone(), master()).with_api_base(api)),
            events: asm.events.clone(),
            clock: Arc::new(agents_web::console::SystemClock),
            egress: Arc::new(agents_core::sandbox::FixedEgressStatus::default()),
            scheduler: asm.scheduler.clone(),
            rate_limits: agents_core::config::RateLimitsConfig {
                console_write_burst: 10_000,
                ..Default::default()
            },
            security_log: None,
            testing_sessions: false,
            chat: None,
        };
        let console = serve(agents_web::console::router(deps)).await;
        let _ = asm.bots_task.take();
        let data_dir = config.data_dir.clone();
        Self {
            dir,
            config,
            store,
            provider,
            sandbox,
            discord,
            mock,
            console,
            asm,
            clock,
            a,
            b,
            data_dir,
            stop,
            _cancel: cancel,
        }
    }

    pub fn browser(&self) -> Browser {
        Browser {
            base: self.console.clone(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            cookies: BTreeMap::new(),
            mock: self.mock.clone(),
        }
    }

    pub async fn login(&self, user: &str, name: &str) -> Browser {
        let mut b = self.browser();
        b.sign_in(user, name).await;
        b
    }

    /// Routes a Discord message through `tenant`'s bot connection, wired as
    /// the serenity glue wires it. Returns once the run has replied.
    pub async fn route(&self, tenant: TenantId, ev: MessageEvent) -> RouteOutcome {
        let services = self.discord.services().services(tenant);
        let router = MessageRouter::new(
            services.access.clone(),
            services.backends.bindings.clone(),
            services.backends.agents.clone(),
        )
        .with_tenant(tenant);
        let api = self.discord.api(tenant);
        // The router hands runs off without waiting (inbound-ingress-split
        // D4); run them here so this returns once the run has replied.
        let handoff = CollectHandoff::default();
        let out = router.route(&*api, &handoff, ev).await.unwrap();
        for msg in handoff.0.into_inner().unwrap() {
            agents_core::channel::InboundHandler::handle(&*services.handler, msg).await;
        }
        out
    }

    /// Routes a message that must start a run; returns its conversation.
    pub async fn chat(
        &self,
        tenant: TenantId,
        guild: &str,
        channel: &str,
        author: &str,
        text: &str,
    ) -> ConversationRef {
        match self.route(tenant, msg(guild, channel, author, text)).await {
            RouteOutcome::Dispatched(c) => c,
            other => panic!("expected a dispatched message, got {other:?}"),
        }
    }

    /// A button press handled by `tenant`'s bot, as the serenity glue
    /// handles it.
    pub async fn press(&self, tenant: TenantId, press: &ButtonPress) -> ButtonResponse {
        let services = self.discord.services().services(tenant);
        ProposalButtons::new(services.access, services.proposals)
            .handle(press)
            .await
    }

    pub fn svc(&self, tenant: TenantId) -> ScheduleService {
        self.asm.scheduler.service(tenant)
    }

    pub fn agent_spec(&self, tenant: TenantId, key: AgentKey) -> AgentSpec {
        self.asm.directory.get_in(tenant, key).unwrap()
    }

    /// Every pending proposal of the tenant (any agent).
    pub async fn pending(&self, tenant: TenantId) -> Vec<ScheduleProposal> {
        self.svc(tenant).pending_proposals(None).await.unwrap()
    }

    /// Tool names offered in model request `i`.
    pub fn tool_names(&self, i: usize) -> Vec<String> {
        tool_names_of(&self.provider.requests()[i].tools)
    }

    /// The JSON text of model request `i` (system, messages, tools).
    pub fn request_text(&self, i: usize) -> String {
        let r = &self.provider.requests()[i];
        format!(
            "{}{}{}",
            serde_json::to_string(&r.system).unwrap(),
            serde_json::to_string(&r.messages).unwrap(),
            serde_json::to_string(&r.tools).unwrap()
        )
    }

    /// Tool results (text, is_error) sent back to the model in request `i`,
    /// by tool_use id.
    pub fn tool_results(&self, i: usize) -> HashMap<String, (String, bool)> {
        let r = &self.provider.requests()[i];
        let mut out = HashMap::new();
        for m in &r.messages {
            let Some(blocks) = m.get("content").and_then(Value::as_array) else {
                continue;
            };
            for b in blocks {
                if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let id = b["tool_use_id"].as_str().unwrap_or_default().to_owned();
                let text = match &b["content"] {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    other => other.to_string(),
                };
                let is_error = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                out.insert(id, (text, is_error));
            }
        }
        out
    }

    /// Fires every due schedule at the current clock and waits for the runs
    /// (and their deliveries) to finish.
    pub async fn fire_due(&self) -> agents_scheduler::TickReport {
        let report = self.asm.scheduler.tick().await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), self.asm.scheduler.wait_idle())
            .await
            .expect("scheduled runs finish");
        report
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

pub fn tool_names_of(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

/// A message posted in `channel` of `guild` by `author`, mentioning the bot.
pub fn msg(guild: &str, channel: &str, author: &str, text: &str) -> MessageEvent {
    MessageEvent {
        guild_id: Some(guild.to_owned()),
        channel_id: channel.to_owned(),
        message_id: format!(
            "8{}",
            100_000_000_000_000_000u64 + u64::from(uuid::Uuid::new_v4().as_fields().0)
        ),
        author: Author {
            id: author.to_owned(),
            display_name: format!("user-{author}"),
        },
        author_is_bot: false,
        mentions_bot: true,
        text: text.to_owned(),
        attachments: vec![],
        placement: None,
    }
}

/// A press of `action` on proposal `p`'s card, in its thread.
pub fn press(
    p: &ScheduleProposal,
    guild: &str,
    user: &str,
    roles: &[&str],
    action: ButtonAction,
) -> ButtonPress {
    ButtonPress {
        guild_id: Some(guild.to_owned()),
        channel_id: proposals::card_channel(p).unwrap_or_default().to_owned(),
        message_id: p.card_message_id.clone().unwrap_or_default(),
        user_id: user.to_owned(),
        role_ids: roles.iter().map(|r| (*r).to_owned()).collect(),
        custom_id: proposals::custom_id(&p.id.to_string(), action),
    }
}

pub async fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < limit,
            "timed out after {limit:?} waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Collects the messages the router hands off.
#[derive(Default)]
struct CollectHandoff(std::sync::Mutex<Vec<agents_core::channel::InboundMessage>>);

impl agents_channel_discord::MessageHandoff for CollectHandoff {
    fn hand_off(&self, msg: agents_core::channel::InboundMessage) {
        self.0.lock().unwrap().push(msg);
    }
}
