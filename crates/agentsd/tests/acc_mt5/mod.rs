//! Harness of the full-platform tenant isolation acceptance tests (task 9.1,
//! independent security tester, round 1).
//!
//! The daemon is assembled exactly as `agentsd run` assembles it
//! ([`agentsd::app::assemble`] with the production [`BotChannels`] path, the
//! console router built from the assembly like `console_deps` does, the
//! `tenant_events` poller), with fakes only at the edges: a fake Discord
//! gateway client (one fake REST client per bot connection, recording which
//! bot token sent what), a scripted model provider, a recording tool sandbox
//! (fake by default, the real Docker sandbox on request) and a mock Discord
//! REST API for console sign-in and bot registration.
//!
//! Two tenants, A and B, each with its own bot (distinct tokens), two agents
//! (the shared slug `writer` and a unique one), allowed guilds, admin roles
//! and channel bindings. a1 owns A, b1 owns B.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::testing::FakeProvider;
use agents_channel_discord::{
    BotConnection, BotConnector, BotRegistrar, BotSession, ChannelPlacement, Commands, DiscordApi,
    Invoker, MessageEvent, MessageRouter, RouteOutcome, StoreBotRegistry, SupervisorOptions,
    TenantServicesFactory,
};
use agents_core::channel::{Attachment, Author, ChannelError};
use agents_core::config::Config;
use agents_core::sandbox::{NetworkMode, SandboxError, SandboxSession, ToolSandbox};
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentKey, AgentSpec, RunId, TenantId};
use agents_scheduler::ManualClock;
use agents_store::{AgentDefinition, MasterKey, NewBot, SecretString, Store};
use agents_web::console::{ConsoleDeps, DiscordOAuth};
use agentsd::app::{Assembly, AssemblyDeps, BotDeps, assemble};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use chrono::{TimeZone, Utc};
use tokio::sync::watch;

// ------------------------------------------------------------- constants

/// Raw master key bytes (32) and their base64: both are greppable.
pub const MASTER_KEY_RAW: &str = "MT5-MASTER-KEY-SECRET-0123456789";
pub const MASTER_KEY: &str = "TVQ1LU1BU1RFUi1LRVktU0VDUkVULTAxMjM0NTY3ODk=";
pub const CLIENT_ID: &str = "mt5-client-id";
pub const CLIENT_SECRET: &str = "MT5-CLIENT-SECRET-c0ffee-9d8e7f6a5b";
pub const ORIGIN: &str = "https://console.mt5.test";
pub const SESSION_COOKIE: &str = "__Host-agents_session";
pub const MODEL: &str = "claude-opus-5-5";

pub const A1: &str = "310000000000000001";
pub const B1: &str = "320000000000000001";
/// A Discord user that is a member of no workspace.
pub const STRANGER: &str = "330000000000000001";

pub const GUILD_A: &str = "410000000000000001";
pub const GUILD_B: &str = "420000000000000001";
/// Allowed by both tenants.
pub const GUILD_SHARED: &str = "430000000000000001";

/// Bound in A to A's `writer`.
pub const CHAN_A: &str = "510000000000000001";
/// Bound in B to B's `writer`.
pub const CHAN_B: &str = "520000000000000001";
/// In the shared guild; bound in A to A's unique agent.
pub const CHAN_SHARED_A: &str = "530000000000000001";
/// In the shared guild; bound in B to B's unique agent.
pub const CHAN_SHARED_B: &str = "530000000000000002";

/// A's admin role in `GUILD_A`.
pub const ROLE_A: &str = "610000000000000001";
/// B's admin role in `GUILD_B`.
pub const ROLE_B: &str = "620000000000000001";
/// B's admin role in the shared guild.
pub const ROLE_B_SHARED: &str = "630000000000000001";

pub const WRITER: &str = "writer";
pub const UNIQUE_A: &str = "analyst";
pub const UNIQUE_B: &str = "editor";

pub const PRICE_IN: u64 = 4_000_000;
pub const PRICE_OUT: u64 = 20_000_000;
/// Cost of one fake model call (100 in / 10 out tokens).
pub const CALL_COST: u64 = 100 * 4 + 10 * 20;

/// A plausible 70-character bot token, unique per tag and greppable.
pub fn bot_token(tag: &str) -> String {
    let body = format!("MT5BOTTOKEN{tag}SECRET");
    format!("{body}{}", "x".repeat(70 - body.len()))
}

pub fn master() -> MasterKey {
    MasterKey::from_base64(MASTER_KEY).unwrap()
}

pub fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

/// Instructions of an agent: carry a marker of the tenant and the agent.
pub fn instructions(tag: &str, slug: &str) -> String {
    format!("You help tenant {tag}. INSTR-MARK-{tag}-{slug}")
}

pub fn definition(slug: &str, instructions: &str) -> AgentDefinition {
    AgentDefinition {
        slug: id(slug),
        name: format!("{slug} agent"),
        model: MODEL.to_owned(),
        effort: Default::default(),
        network: Default::default(),
        instructions: instructions.to_owned(),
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
    pub name: String,
    pub owner: &'static str,
    pub token: String,
    pub bot_user_id: String,
    pub bot_name: String,
    pub writer: AgentKey,
    pub unique: AgentKey,
    pub unique_slug: &'static str,
    /// Guild only this tenant allows.
    pub guild: &'static str,
    /// Channel bound to `writer`.
    pub chan: &'static str,
    /// Channel in the shared guild bound to `unique`.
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
    shared_chan: &'static str,
    roles: &'static [(&'static str, &'static str)],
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
    let bot_name = format!("{} Bot", s.name);
    ts.set_bot(
        &master(),
        &NewBot {
            application_id: format!("8{}", &s.bot_user_id[1..]),
            bot_user_id: s.bot_user_id.to_owned(),
            bot_name: bot_name.clone(),
            token: SecretString::new(token.clone()),
        },
    )
    .await
    .unwrap();
    for g in [s.guild, GUILD_SHARED] {
        ts.allow_guild(g).await.unwrap();
    }
    for (g, r) in s.roles {
        ts.add_admin_role(g, r).await.unwrap();
    }
    let writer = ts
        .create_agent(definition(WRITER, &instructions(s.tag, WRITER)))
        .await
        .unwrap()
        .key;
    let unique = ts
        .create_agent(definition(
            s.unique_slug,
            &instructions(s.tag, s.unique_slug),
        ))
        .await
        .unwrap()
        .key;
    let kind = agents_channel_discord::KIND;
    ts.bind_channel(kind, s.chan, writer, s.owner)
        .await
        .unwrap();
    ts.bind_channel(kind, s.shared_chan, unique, s.owner)
        .await
        .unwrap();
    Fx {
        tag: s.tag,
        id: tenant.id,
        name: s.name.to_owned(),
        owner: s.owner,
        token,
        bot_user_id: s.bot_user_id.to_owned(),
        bot_name,
        writer,
        unique,
        unique_slug: s.unique_slug,
        guild: s.guild,
        chan: s.chan,
        shared_chan: s.shared_chan,
        role: s.roles[0].1,
    }
}

pub async fn two_tenants(store: &Store) -> (Fx, Fx) {
    let a = make_tenant(
        store,
        FxSpec {
            tag: "A",
            name: "Acme Alpha",
            owner: A1,
            unique_slug: UNIQUE_A,
            guild: GUILD_A,
            chan: CHAN_A,
            shared_chan: CHAN_SHARED_A,
            roles: &[(GUILD_A, ROLE_A)],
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
            shared_chan: CHAN_SHARED_B,
            roles: &[(GUILD_B, ROLE_B), (GUILD_SHARED, ROLE_B_SHARED)],
            bot_user_id: "720000000000000001",
        },
    )
    .await;
    (a, b)
}

// ------------------------------------------------------- recording sandbox

/// One sandbox start: what the runner asked the sandbox to mount.
#[derive(Debug, Clone)]
pub struct StartRecord {
    pub tenant: TenantId,
    pub key: AgentKey,
    pub slug: AgentId,
    pub workspace_dir: PathBuf,
    pub network: NetworkMode,
    pub run_id: RunId,
    /// With the Docker sandbox: `docker inspect` of the run's container
    /// (mounts, environment, command), taken right after it started.
    pub docker_inspect: Option<String>,
}

/// Wraps the sandbox the runner uses and records every start.
pub struct RecordingSandbox {
    pub inner: Arc<dyn ToolSandbox>,
    pub starts: Mutex<Vec<StartRecord>>,
    pub docker: bool,
}

impl RecordingSandbox {
    pub fn starts(&self) -> Vec<StartRecord> {
        self.starts.lock().unwrap().clone()
    }
}

fn docker_inspect_run(run_id: RunId) -> Option<String> {
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={}={run_id}", agents_sandbox::LABEL_RUN),
        ])
        .output()
        .ok()?;
    let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if ids.is_empty() {
        return None;
    }
    let out = Command::new("docker")
        .arg("inspect")
        .arg("--format")
        .arg("MOUNTS={{json .Mounts}}\nENV={{json .Config.Env}}\nCMD={{json .Config.Cmd}}\nARGS={{json .Args}}\nBINDS={{json .HostConfig.Binds}}\nNETWORK={{.HostConfig.NetworkMode}}")
        .args(&ids)
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[async_trait::async_trait]
impl ToolSandbox for RecordingSandbox {
    async fn start(
        &self,
        agent: &AgentSpec,
        run_id: RunId,
        network: NetworkMode,
    ) -> Result<Box<dyn SandboxSession>, SandboxError> {
        let session = self.inner.start(agent, run_id, network).await;
        let docker_inspect = if self.docker && session.is_ok() {
            docker_inspect_run(run_id)
        } else {
            None
        };
        self.starts.lock().unwrap().push(StartRecord {
            tenant: agent.tenant_id,
            key: agent.key,
            slug: agent.id.clone(),
            workspace_dir: agent.workspace_dir.clone(),
            network,
            run_id,
            docker_inspect,
        });
        session
    }

    async fn remove_run(&self, agent: &AgentSpec, run_id: RunId) -> Result<(), SandboxError> {
        self.inner.remove_run(agent, run_id).await
    }

    async fn health_check(&self) -> Result<(), SandboxError> {
        self.inner.health_check().await
    }

    // Delegated like every other call, so that the platform's workspace
    // preparation and label / sweep cleanup reach the real sandbox.
    async fn prepare_workspace(&self, agent: &AgentSpec) -> Result<(), SandboxError> {
        self.inner.prepare_workspace(agent).await
    }

    async fn remove_by_agent(
        &self,
        tenant: TenantId,
        key: AgentKey,
    ) -> Result<usize, SandboxError> {
        self.inner.remove_by_agent(tenant, key).await
    }

    async fn remove_by_tenant(&self, tenant: TenantId) -> Result<usize, SandboxError> {
        self.inner.remove_by_tenant(tenant).await
    }

    async fn sweep_orphans(
        &self,
        is_active: &(dyn Fn(RunId) -> bool + Send + Sync),
        min_age: Duration,
    ) -> Result<usize, SandboxError> {
        self.inner.sweep_orphans(is_active, min_age).await
    }
}

// ----------------------------------------------------------- fake Discord

/// One REST call made with a bot connection's client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outbound {
    /// Tenant of the connection that made the call.
    pub tenant: TenantId,
    /// Token the connection was opened with.
    pub token: String,
    pub op: &'static str,
    pub channel: String,
    pub content: String,
}

/// The fake REST client of one bot connection.
pub struct FakeApi {
    tenant: TenantId,
    token: String,
    log: Arc<Mutex<Vec<Outbound>>>,
    /// thread id → parent channel id (shared by all connections, as
    /// Discord's ids are global).
    threads: Arc<Mutex<HashMap<String, String>>>,
    next: Arc<AtomicU64>,
}

impl FakeApi {
    fn record(&self, op: &'static str, channel: &str, content: &str) {
        self.log.lock().unwrap().push(Outbound {
            tenant: self.tenant,
            token: self.token.clone(),
            op,
            channel: channel.to_owned(),
            content: content.to_owned(),
        });
    }
}

#[async_trait::async_trait]
impl DiscordApi for FakeApi {
    async fn placement(&self, channel_id: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(match self.threads.lock().unwrap().get(channel_id) {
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
        let thread = format!(
            "9{}",
            100_000_000_000_000_000 + self.next.fetch_add(1, Ordering::SeqCst)
        );
        self.threads
            .lock()
            .unwrap()
            .insert(thread.clone(), channel_id.to_owned());
        self.record(
            "create_thread_from_message",
            channel_id,
            &format!("{message_id}:{name}"),
        );
        Ok(thread)
    }

    async fn create_thread(&self, channel_id: &str, name: &str) -> Result<String, ChannelError> {
        let thread = format!(
            "9{}",
            100_000_000_000_000_000 + self.next.fetch_add(1, Ordering::SeqCst)
        );
        self.threads
            .lock()
            .unwrap()
            .insert(thread.clone(), channel_id.to_owned());
        self.record("create_thread", channel_id, name);
        Ok(thread)
    }

    async fn send_message(&self, channel_id: &str, content: &str) -> Result<(), ChannelError> {
        self.record("send_message", channel_id, content);
        Ok(())
    }

    async fn reply(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<(), ChannelError> {
        self.record("reply", channel_id, &format!("{message_id}:{content}"));
        Ok(())
    }

    async fn broadcast_typing(&self, _channel_id: &str) -> Result<(), ChannelError> {
        Ok(())
    }
}

/// `(register, clear)` slash command updates of one connection.
pub type CommandUpdates = Arc<Mutex<Vec<(Vec<String>, Vec<String>)>>>;

/// A recorded gateway connection.
pub struct Conn {
    pub tenant: TenantId,
    pub token: String,
    pub allowed_guilds: Vec<String>,
    pub alive: Arc<AtomicBool>,
    pub api: Arc<FakeApi>,
    /// `(register, clear)` command updates.
    pub command_updates: CommandUpdates,
}

#[derive(Default)]
pub struct FakeDiscord {
    pub conns: Mutex<Vec<Conn>>,
    services: Mutex<Option<Arc<dyn TenantServicesFactory>>>,
    pub log: Arc<Mutex<Vec<Outbound>>>,
    threads: Arc<Mutex<HashMap<String, String>>>,
    next: Arc<AtomicU64>,
}

impl FakeDiscord {
    pub fn opened(&self, tenant: TenantId) -> usize {
        self.conns
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.tenant == tenant)
            .count()
    }

    pub fn live(&self, tenant: TenantId) -> usize {
        self.conns
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.tenant == tenant && c.alive.load(Ordering::SeqCst))
            .count()
    }

    /// `(tenant, token, allowed guilds)` of every connection opened.
    pub fn sessions(&self) -> Vec<(TenantId, String, Vec<String>)> {
        self.conns
            .lock()
            .unwrap()
            .iter()
            .map(|c| (c.tenant, c.token.clone(), c.allowed_guilds.clone()))
            .collect()
    }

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
        self.log.lock().unwrap().clone()
    }

    pub fn outbound_of(&self, tenant: TenantId) -> Vec<Outbound> {
        self.outbound()
            .into_iter()
            .filter(|o| o.tenant == tenant)
            .collect()
    }
}

struct FakeConnection {
    alive: Arc<AtomicBool>,
    api: Arc<FakeApi>,
    updates: CommandUpdates,
}

impl BotConnection for FakeConnection {
    fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
    }

    fn update_commands(&self, register: Vec<String>, clear: Vec<String>) {
        self.updates.lock().unwrap().push((register, clear));
    }

    fn api(&self) -> Option<Arc<dyn DiscordApi>> {
        Some(self.api.clone())
    }
}

struct FakeConnector(Arc<FakeDiscord>);

impl BotConnector for FakeConnector {
    fn connect(&self, session: BotSession) -> Box<dyn BotConnection> {
        let alive = Arc::new(AtomicBool::new(true));
        let api = Arc::new(FakeApi {
            tenant: session.tenant,
            token: session.token.expose().to_owned(),
            log: self.0.log.clone(),
            threads: self.0.threads.clone(),
            next: self.0.next.clone(),
        });
        let updates = Arc::new(Mutex::new(Vec::new()));
        self.0.conns.lock().unwrap().push(Conn {
            tenant: session.tenant,
            token: session.token.expose().to_owned(),
            allowed_guilds: session.allowed_guilds.clone(),
            alive: alive.clone(),
            api: api.clone(),
            command_updates: updates.clone(),
        });
        Box::new(FakeConnection {
            alive,
            api,
            updates,
        })
    }
}

// ------------------------------------------------------ mock Discord REST

#[derive(Clone)]
pub struct MockBot {
    pub user_id: String,
    pub username: String,
    pub app_id: String,
}

#[derive(Clone, Default)]
pub struct MockDiscord {
    /// OAuth code → (user id, name).
    pub codes: Arc<Mutex<HashMap<String, (String, String)>>>,
    /// Bot token → bot.
    pub bots: Arc<Mutex<HashMap<String, MockBot>>>,
    /// Every request the console made: (path, authorization header, body).
    pub requests: Arc<Mutex<Vec<(String, String, String)>>>,
}

fn auth_header(h: &HeaderMap) -> String {
    h.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

async fn mock_token(State(d): State<MockDiscord>, body: String) -> axum::response::Response {
    d.requests
        .lock()
        .unwrap()
        .push(("/oauth2/token".into(), String::new(), body.clone()));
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
        "access_token": format!("mt5-oauth-access-{code}"),
        "token_type": "Bearer",
        "expires_in": 604800,
        "refresh_token": format!("mt5-oauth-refresh-{code}"),
        "scope": "identify",
    }))
    .into_response()
}

async fn mock_me(State(d): State<MockDiscord>, h: HeaderMap) -> axum::response::Response {
    let auth = auth_header(&h);
    d.requests
        .lock()
        .unwrap()
        .push(("/users/@me".into(), auth.clone(), String::new()));
    if let Some(token) = auth.strip_prefix("Bot ") {
        return match d.bots.lock().unwrap().get(token) {
            Some(b) => axum::Json(
                serde_json::json!({"id": b.user_id, "username": b.username, "bot": true}),
            )
            .into_response(),
            None => StatusCode::UNAUTHORIZED.into_response(),
        };
    }
    let Some(code) = auth.strip_prefix("Bearer mt5-oauth-access-") else {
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

async fn mock_app(State(d): State<MockDiscord>, h: HeaderMap) -> axum::response::Response {
    let auth = auth_header(&h);
    d.requests
        .lock()
        .unwrap()
        .push(("/applications/@me".into(), auth.clone(), String::new()));
    let bot = auth
        .strip_prefix("Bot ")
        .and_then(|t| d.bots.lock().unwrap().get(t).cloned());
    match bot {
        Some(b) => {
            axum::Json(serde_json::json!({"id": b.app_id, "flags": 1u64 << 19})).into_response()
        }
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
        .route("/applications/@me", axum::routing::get(mock_app))
        .with_state(d);
    serve(app).await
}

/// Serves `files` (name → bytes) at `/<name>`; returns the base URL.
pub async fn spawn_file_server(files: Vec<(&'static str, Vec<u8>)>) -> String {
    let files: Arc<HashMap<String, Vec<u8>>> =
        Arc::new(files.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
    let app = axum::Router::new().route(
        "/{name}",
        axum::routing::get(
            move |axum::extract::Path(name): axum::extract::Path<String>| {
                let files = files.clone();
                async move {
                    match files.get(&name) {
                        Some(b) => b.clone().into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ),
    );
    serve(app).await
}

// --------------------------------------------------------------- console

#[derive(Debug, Clone)]
pub struct Resp {
    pub status: StatusCode,
    pub location: String,
    pub set_cookies: Vec<String>,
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
    pub responses: Arc<Mutex<Vec<Resp>>>,
    pub mock: MockDiscord,
}

impl Browser {
    pub fn session(&self) -> Option<String> {
        self.cookies.get(SESSION_COOKIE).cloned()
    }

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
        let resp = Resp {
            status,
            location,
            set_cookies,
            body,
        };
        self.responses.lock().unwrap().push(resp.clone());
        resp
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

    /// GETs `page` for a CSRF token, then POSTs `fields` to `path`.
    pub async fn submit(&mut self, page: &str, path: &str, fields: &[(&str, &str)]) -> Resp {
        let csrf = self.get(page).await.csrf();
        self.post(path, &csrf, fields).await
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
        let code = format!("mt5code{user}{}", uuid::Uuid::new_v4().simple());
        self.mock
            .codes
            .lock()
            .unwrap()
            .insert(code.clone(), (user.into(), name.into()));
        let r = self
            .get(&format!("/console/auth/callback?code={code}&state={state}"))
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "login failed: {}", r.body);
        assert!(self.session().is_some(), "no session cookie");
    }

    pub fn bodies(&self) -> Vec<String> {
        self.responses
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.body.clone())
            .collect()
    }
}

// ---------------------------------------------------------------- daemon

pub struct Opts {
    pub poller: bool,
    /// The real sandbox to record (Docker); `None`: the fake sandbox.
    pub sandbox: Option<Arc<dyn ToolSandbox>>,
    /// Use this directory (config file and `data/`) instead of a fresh one.
    pub dir: Option<tempfile::TempDir>,
    /// Give the console the chat runtime (console-webchat): the Chat page.
    pub chat: bool,
    /// `[testing] cli_sessions` for the console (staging-e2e-session).
    pub testing_sessions: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            poller: true,
            sandbox: None,
            dir: None,
            chat: false,
            testing_sessions: false,
        }
    }
}

pub struct Daemon {
    pub dir: tempfile::TempDir,
    pub config_path: PathBuf,
    pub config: Config,
    pub store: Store,
    pub provider: FakeProvider,
    pub fake_sandbox: FakeToolSandbox,
    pub sandbox: Arc<RecordingSandbox>,
    pub discord: Arc<FakeDiscord>,
    pub mock: MockDiscord,
    pub console: String,
    pub asm: Assembly,
    pub a: Fx,
    pub b: Fx,
    pub data_dir: PathBuf,
    stop: watch::Sender<bool>,
    _cancel: watch::Sender<bool>,
}

pub fn config_text(data_dir: &Path) -> String {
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
input_per_mtok_micros = {PRICE_IN}
output_per_mtok_micros = {PRICE_OUT}
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
"#,
        data_dir.display()
    )
}

impl Daemon {
    pub async fn start() -> Self {
        Self::start_with(Opts::default()).await
    }

    pub async fn start_with(o: Opts) -> Self {
        let with_chat = o.chat;
        let with_testing = o.testing_sessions;
        let dir = o.dir.unwrap_or_else(|| tempfile::tempdir().unwrap());
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let config_path = dir.path().join("agents.toml");
        std::fs::write(&config_path, config_text(&data)).unwrap();
        let config = Config::load(&config_path).unwrap();
        let store = Store::open(config.database_path()).await.unwrap();
        let (a, b) = two_tenants(&store).await;

        let provider = FakeProvider::new();
        let fake_sandbox = FakeToolSandbox::new();
        let docker = o.sandbox.is_some();
        let inner: Arc<dyn ToolSandbox> =
            o.sandbox.unwrap_or_else(|| Arc::new(fake_sandbox.clone()));
        let sandbox = Arc::new(RecordingSandbox {
            inner,
            starts: Mutex::new(Vec::new()),
            docker,
        });
        let discord = Arc::new(FakeDiscord::default());
        let clock = Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 11, 2, 8, 0, 0).unwrap(),
        ));
        let (cancel, cancel_rx) = watch::channel(false);
        let fake = discord.clone();
        let mut asm = assemble(AssemblyDeps {
            store: store.clone(),
            resolver: agentsd::app::platform_resolver(Arc::new(provider.clone())),
            sandbox: sandbox.clone(),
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
            // Production path: replies go through each tenant's own bot.
            channels: None,
            limits: config.limits.clone(),
            tenants: config.tenants.clone(),
            data_dir: config.data_dir.clone(),
            pricing: config.platform_pricing(),
            platform_model: None,
            cancel_runs: cancel_rx,
            clock,
            http: reqwest::Client::new(),
            line: None,
            context_editing: None,
            compaction: None,
        })
        .await
        .unwrap();
        let (stop, stop_rx) = watch::channel(false);
        if o.poller {
            tokio::spawn(asm.events.clone().run_poller(async move {
                let mut rx = stop_rx;
                let _ = rx.wait_for(|s| *s).await;
            }));
        }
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
            testing_sessions: with_testing,
            chat: with_chat
                .then(|| asm.console_chat.clone() as Arc<dyn agents_web::console::ConsoleChat>),
        };
        let console = serve(agents_web::console::router(deps)).await;
        // Keep the task handle out of the struct's drop order issues.
        let _ = asm.bots_task.take();
        let data_dir = config.data_dir.clone();
        Self {
            dir,
            config_path,
            config,
            store,
            provider,
            fake_sandbox,
            sandbox,
            discord,
            mock,
            console,
            asm,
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
            responses: Arc::new(Mutex::new(Vec::new())),
            mock: self.mock.clone(),
        }
    }

    pub async fn login(&self, user: &str, name: &str) -> Browser {
        let mut b = self.browser();
        b.sign_in(user, name).await;
        b
    }

    /// Runs the operator CLI against the daemon's database (another process).
    pub fn cli(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_agentsd"))
            .arg("--config")
            .arg(&self.config_path)
            .args(args)
            .env_remove("RUST_LOG")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "agentsd {args:?} failed:\n{text}");
        text
    }

    pub fn fx(&self, tenant: TenantId) -> &Fx {
        if tenant == self.a.id {
            &self.a
        } else {
            &self.b
        }
    }

    /// Routes a Discord message through `tenant`'s bot connection, wired as
    /// the serenity glue wires it (the tenant's access, bindings, agents and
    /// handler; the connection's own REST client).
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

    /// The slash command handlers of `tenant`'s bot.
    pub fn commands(&self, tenant: TenantId) -> Commands {
        let services = self.discord.services().services(tenant);
        Commands::new(services.access, services.backends)
    }

    pub fn agent_spec(&self, tenant: TenantId, key: AgentKey) -> AgentSpec {
        self.asm.directory.get_in(tenant, key).unwrap()
    }

    pub fn stop_poller(&self) {
        let _ = self.stop.send(true);
    }

    /// Every model request as one JSON string (system, messages, tools).
    pub fn request_json(&self) -> Vec<String> {
        self.provider
            .requests()
            .iter()
            .map(|r| {
                format!(
                    "{}{}{}",
                    serde_json::to_string(&r.system).unwrap(),
                    serde_json::to_string(&r.messages).unwrap(),
                    serde_json::to_string(&r.tools).unwrap()
                )
            })
            .collect()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// A message posted in `channel` of `guild` by `author`, mentioning the bot.
pub fn msg(guild: &str, channel: &str, author: &str, text: &str) -> MessageEvent {
    MessageEvent {
        guild_id: Some(guild.to_owned()),
        channel_id: channel.to_owned(),
        message_id: format!("8{}", 100_000_000_000_000_000u64 + rand_u32() as u64),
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

pub fn with_attachment(mut ev: MessageEvent, filename: &str, url: &str, size: u64) -> MessageEvent {
    ev.attachments.push(Attachment {
        filename: filename.to_owned(),
        url: url.to_owned(),
        size,
    });
    ev
}

fn rand_u32() -> u32 {
    let b = uuid::Uuid::new_v4();
    let x = b.as_bytes();
    u32::from_le_bytes([x[0], x[1], x[2], x[3]])
}

pub fn invoker(guild: &str, user: &str, roles: &[&str]) -> Invoker {
    Invoker {
        guild_id: guild.to_owned(),
        user_id: user.to_owned(),
        role_ids: roles.iter().map(|r| (*r).to_owned()).collect(),
    }
}

pub async fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < limit,
            "timed out after {limit:?} waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    start.elapsed()
}

/// All files (relative paths, with contents) under `dir`, without following
/// symlinks; symlinks are listed as `-> target`.
pub fn tree(dir: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().display().to_string();
            let meta = std::fs::symlink_metadata(&p).unwrap();
            if meta.file_type().is_symlink() {
                let t = std::fs::read_link(&p).unwrap();
                out.insert(rel, format!("-> {}", t.display()));
            } else if meta.is_dir() {
                out.insert(format!("{rel}/"), String::new());
                walk(root, &p, out);
            } else {
                out.insert(
                    rel,
                    String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

// ------------------------------------------------------------ log capture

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

    /// Installs a TRACE-level subscriber for the current thread, plus a
    /// second live dispatcher so callsites first hit on other threads are
    /// not cached as "never interested" (the callsite-interest race).
    pub fn install(&self) -> LogsGuard {
        let s = tracing_subscriber::fmt()
            .with_writer(self.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        agents_core::testing::ensure_log_capture();
        let guard = tracing::subscriber::set_default(s);
        let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        LogsGuard {
            _guard: guard,
            _second: second,
        }
    }
}

pub struct LogsGuard {
    _guard: tracing::subscriber::DefaultGuard,
    _second: tracing::Dispatch,
}

/// Collects the messages the router hands off.
#[derive(Default)]
pub struct CollectHandoff(pub std::sync::Mutex<Vec<agents_core::channel::InboundMessage>>);

impl agents_channel_discord::MessageHandoff for CollectHandoff {
    fn hand_off(&self, msg: agents_core::channel::InboundMessage) {
        self.0.lock().unwrap().push(msg);
    }
}
