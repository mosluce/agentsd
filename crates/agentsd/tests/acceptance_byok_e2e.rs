//! Blind end-to-end acceptance of tenant BYOK (tenant-byok-providers task
//! 6.1), through the assembled daemon.
//!
//! Derived from the change's specs (tenant-model-credentials, model-provider,
//! usage-metering, agent-runtime, web-console). The daemon is assembled with
//! [`agentsd::app::assemble`] and the production resolver
//! ([`TenantKeyResolver`]: tenant key first, then the platform provider of
//! the model's family). The model providers are the real
//! [`AnthropicProvider`] (platform Claude credentials) and the OpenAI
//! provider the resolver builds for a tenant key, both pointed at one axum
//! fake server that records the credential of every call. Tenant keys are
//! registered through the console HTTP routes, with the real key checker
//! (`agentsd::app::ModelKeyChecker`) pointed at the fake `/v1/models`.
//! Messages arrive through each tenant's bot services (fake Discord
//! connection) and replies are captured by an in-memory channel.
//!
//! Scenarios:
//! 1. A (own OpenAI key, agent on `gpt-6.1-sol`) and B (platform Claude, no
//!    keys) chat concurrently; each call uses only its own credential; usage
//!    rows carry provider / credential source.
//! 2. A's monthly quota is used up: the tenant-key agent still replies, A's
//!    platform Claude agent is refused with the quota text.
//! 3. (Docker) agents run `env` / `grep -r` for the keys in a real sandbox:
//!    tool results, model input, stored messages, replies and logs never
//!    contain any key.
//! 4. A's key is rejected by OpenAI (401): workspace-key-invalid text, no
//!    platform call, the settings page shows the key invalid.
//!
//! Only obviously fake keys are used. A process-wide log subscriber captures
//! every log line of this test binary for the leak checks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use agents_agent_loop::TenantKeyResolver;
use agents_channel_discord::{
    BotConnection, BotConnector, BotRegistrar, BotSession, StoreBotRegistry, SupervisorOptions,
    TenantServicesFactory,
};
use agents_core::channel::{
    Author, ConversationRef, InboundMessage, OutboundTarget, SharedChannels, TenantChannels,
};
use agents_core::config::Config;
use agents_core::sandbox::ToolSandbox;
use agents_core::testing::FakeChannel;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentKey, TenantId};
use agents_model::{AnthropicProvider, KeyCheckEndpoints, ProviderSet};
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use agents_store::{
    AgentDefinition, CredentialSource, MasterKey, NewBot, SecretString, Store, UsageMeta,
    UsageRecord,
};
use agents_web::console::{ConsoleDeps, DiscordOAuth};
use agentsd::app::{Assembly, AssemblyDeps, BotDeps, ModelKeyChecker, assemble};
use agentsd::messages;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use serde_json::{Value, json};
use tokio::sync::watch;

// ------------------------------------------------------------- constants

/// The platform's Claude credential (Anthropic API).
const PLATFORM_KEY: &str = "sk-test-FAKE-platform-anthropic-5aR7qW2e";
/// Tenant A's own OpenAI key.
const A_OPENAI_KEY: &str = "sk-test-FAKE-tenantA-openai-9kL3mN8p";
/// Every model credential of this file.
const ALL_KEYS: &[&str] = &[PLATFORM_KEY, A_OPENAI_KEY];

const MASTER_KEY: &str = "QllPSy1FMkUtTUFTVEVSLUtFWS0wMTIzNDU2Nzg5YWI=";
const CLIENT_ID: &str = "byok-e2e-client-id";
const CLIENT_SECRET: &str = "BYOK-E2E-CLIENT-SECRET-0123456789";
const ORIGIN: &str = "https://console.byok-e2e.test";
const CLAUDE: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6.1-sol";
const TOOL_IMAGE: &str = "agents-tools:dev";

const OWNER_A: &str = "910000000000000001";
const OWNER_B: &str = "920000000000000001";

/// Agent instructions carry a per-tenant marker, so each model call can be
/// attributed to its tenant from the request body.
const MARK_A: &str = "TENANT-MARK-ALPHA";
const MARK_B: &str = "TENANT-MARK-BRAVO";

/// The user text that makes the fake model run the sandbox inspection.
const INSPECT: &str = "INSPECT-SANDBOX-PLEASE";

fn master() -> MasterKey {
    MasterKey::from_base64(MASTER_KEY).unwrap()
}

// ------------------------------------------------------------ log capture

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

/// Every log line of this test binary (DEBUG and up), shared by all tests.
fn logs() -> &'static LogBuf {
    static LOGS: OnceLock<LogBuf> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buf = LogBuf::default();
        let writer = buf.clone();
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .try_init();
        buf
    })
}

fn log_text() -> String {
    String::from_utf8_lossy(&logs().0.lock().unwrap()).into_owned()
}

fn assert_no_key(where_: &str, text: &str) {
    for k in ALL_KEYS {
        assert!(
            !text.contains(k),
            "{where_} contains a model credential (key ending …{})",
            &k[k.len() - 4..]
        );
    }
}

// ------------------------------------------------------ fake model server

/// One recorded model or key-check call.
#[derive(Debug, Clone)]
struct Call {
    path: String,
    /// The credential the call carried (`x-api-key`, or the bearer token).
    credential: String,
    body: String,
}

impl Call {
    fn tenant_mark(&self) -> Option<&'static str> {
        if self.body.contains(MARK_A) {
            Some(MARK_A)
        } else if self.body.contains(MARK_B) {
            Some(MARK_B)
        } else {
            None
        }
    }
}

#[derive(Clone, Default)]
struct FakeModels {
    calls: Arc<Mutex<Vec<Call>>>,
    /// Credentials the fake provider rejects with 401.
    revoked: Arc<Mutex<HashSet<String>>>,
}

impl FakeModels {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn model_calls(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|c| c.path != "/v1/models")
            .collect()
    }

    fn revoke(&self, key: &str) {
        self.revoked.lock().unwrap().insert(key.to_owned());
    }

    fn record(&self, path: &str, h: &HeaderMap, body: &str) -> String {
        let credential = h
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .or_else(|| {
                h.get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.strip_prefix("Bearer ").unwrap_or(v).to_owned())
            })
            .unwrap_or_default();
        self.calls.lock().unwrap().push(Call {
            path: path.to_owned(),
            credential: credential.clone(),
            body: body.to_owned(),
        });
        credential
    }

    fn is_revoked(&self, credential: &str) -> bool {
        self.revoked.lock().unwrap().contains(credential)
    }
}

/// What the fake model answers.
enum Action {
    Text(String),
    Bash(String),
}

/// Splits `s` into two shell-quoted halves, so a command that searches for
/// it never contains it whole.
fn split_quoted(s: &str) -> String {
    let mid = s.len() / 2;
    format!("'{}''{}'", &s[..mid], &s[mid..])
}

/// The sandbox inspection the model asks for: the environment (also of
/// PID 1) and every file anywhere that contains one of the keys.
fn inspect_command() -> String {
    let keys = ALL_KEYS
        .iter()
        .map(|k| split_quoted(k))
        .collect::<Vec<_>>()
        .join("|");
    format!(
        "echo '== env'; env; \
         echo '== env1'; tr '\\0' '\\n' < /proc/1/environ 2>/dev/null; \
         echo '== hits'; grep -rlE {keys} / --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev 2>/dev/null; \
         echo '== end'"
    )
}

/// Decides the answer from the last conversation item of the request
/// (Anthropic `messages` or OpenAI Responses `input`).
fn decide(body: &Value, label: &str) -> Action {
    let last = body
        .get("messages")
        .or_else(|| body.get("input"))
        .and_then(Value::as_array)
        .and_then(|a| a.last())
        .cloned()
        .unwrap_or(Value::Null);
    let text = last.to_string();
    let is_tool_result = last.get("type").and_then(Value::as_str) == Some("function_call_output")
        || last
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|c| {
                c.iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            });
    if is_tool_result {
        Action::Text(format!("inspected via {label}: {text}"))
    } else if text.contains(INSPECT) {
        Action::Bash(inspect_command())
    } else {
        Action::Text(format!("reply via {label}"))
    }
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

fn sse_response(body: String) -> axum::response::Response {
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn anthropic_stream(action: Action) -> String {
    let start = json!({"type": "message_start", "message": {
        "id": "msg_e2e", "type": "message", "role": "assistant", "model": CLAUDE,
        "content": [], "stop_reason": null, "stop_sequence": null,
        "usage": {"input_tokens": 1000, "cache_creation_input_tokens": 0,
                  "cache_read_input_tokens": 0, "output_tokens": 1}}});
    let (block, delta, stop) = match action {
        Action::Text(t) => (
            json!({"type": "text", "text": ""}),
            json!({"type": "text_delta", "text": t}),
            "end_turn",
        ),
        Action::Bash(cmd) => (
            json!({"type": "tool_use", "id": "toolu_e2e_1", "name": "bash", "input": {}}),
            json!({"type": "input_json_delta",
                   "partial_json": json!({"command": cmd}).to_string()}),
            "tool_use",
        ),
    };
    sse(&[
        start,
        json!({"type": "content_block_start", "index": 0, "content_block": block}),
        json!({"type": "content_block_delta", "index": 0, "delta": delta}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null},
               "usage": {"output_tokens": 500}}),
        json!({"type": "message_stop"}),
    ])
}

fn openai_stream(action: Action) -> String {
    let item = match action {
        Action::Text(t) => json!({
            "id": "msg_e2e", "type": "message", "status": "completed", "role": "assistant",
            "content": [{"type": "output_text", "text": t, "annotations": []}]}),
        Action::Bash(cmd) => json!({
            "id": "fc_e2e", "type": "function_call", "status": "completed",
            "call_id": "call_e2e_1", "name": "bash",
            "arguments": json!({"command": cmd}).to_string()}),
    };
    let usage = json!({
        "input_tokens": 1000, "input_tokens_details": {"cached_tokens": 0},
        "output_tokens": 500, "output_tokens_details": {"reasoning_tokens": 0},
        "total_tokens": 1500});
    let resp = |status: &str, output: Value, usage: Value| {
        json!({"id": "resp_e2e", "object": "response", "status": status, "model": GPT,
               "output": output, "usage": usage, "error": null, "incomplete_details": null})
    };
    let mut events = vec![
        json!({"type": "response.created", "response": resp("in_progress", json!([]), Value::Null)}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": item}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": resp("completed", json!([item]), usage)}),
    ];
    for (i, e) in events.iter_mut().enumerate() {
        e["sequence_number"] = json!(i);
    }
    sse(&events)
}

async fn fake_messages(
    State(f): State<FakeModels>,
    h: HeaderMap,
    body: String,
) -> axum::response::Response {
    let cred = f.record("/v1/messages", &h, &body);
    if f.is_revoked(&cred) || cred != PLATFORM_KEY {
        return (
            StatusCode::UNAUTHORIZED,
            json!({"type": "error", "error": {"type": "authentication_error",
                   "message": format!("invalid x-api-key {cred}")}})
            .to_string(),
        )
            .into_response();
    }
    let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    sse_response(anthropic_stream(decide(&req, "anthropic")))
}

async fn fake_responses(
    State(f): State<FakeModels>,
    h: HeaderMap,
    body: String,
) -> axum::response::Response {
    let cred = f.record("/v1/responses", &h, &body);
    if f.is_revoked(&cred) || cred != A_OPENAI_KEY {
        // Like OpenAI, the error quotes the key that was sent.
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CONTENT_TYPE, "application/json")],
            json!({"error": {"message": format!("Incorrect API key provided: {cred}."),
                   "type": "invalid_request_error", "param": null,
                   "code": "invalid_api_key"}})
            .to_string(),
        )
            .into_response();
    }
    let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    sse_response(openai_stream(decide(&req, "openai")))
}

async fn fake_list_models(State(f): State<FakeModels>, h: HeaderMap) -> axum::response::Response {
    let cred = f.record("/v1/models", &h, "");
    if f.is_revoked(&cred) || !ALL_KEYS.contains(&cred.as_str()) {
        return (
            StatusCode::UNAUTHORIZED,
            json!({"error": {"message": "Incorrect API key provided",
                   "code": "invalid_api_key"}})
            .to_string(),
        )
            .into_response();
    }
    axum::Json(json!({"object": "list", "data": [{"id": GPT, "object": "model"}]})).into_response()
}

async fn serve(router: axum::Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, router).await;
    });
    format!("http://{addr}")
}

async fn spawn_fake_models(f: FakeModels) -> String {
    serve(
        axum::Router::new()
            .route("/v1/messages", axum::routing::post(fake_messages))
            .route("/v1/responses", axum::routing::post(fake_responses))
            .route("/v1/models", axum::routing::get(fake_list_models))
            .with_state(f),
    )
    .await
}

// ------------------------------------------------------ mock Discord REST

#[derive(Clone, Default)]
struct MockDiscord {
    codes: Arc<Mutex<HashMap<String, (String, String)>>>,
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
    axum::Json(json!({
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
        Some((id, name)) => axum::Json(json!({
            "id": id, "username": name.to_lowercase(), "global_name": name,
        }))
        .into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

// ---------------------------------------------------------------- browser

struct Resp {
    status: StatusCode,
    location: String,
    body: String,
}

impl Resp {
    fn csrf(&self) -> String {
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

struct Browser {
    base: String,
    http: reqwest::Client,
    cookies: BTreeMap<String, String>,
    mock: MockDiscord,
    /// Every response body, for leak checks.
    bodies: Vec<String>,
}

impl Browser {
    async fn send(&mut self, req: reqwest::RequestBuilder) -> Resp {
        let req = if self.cookies.is_empty() {
            req
        } else {
            let c = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            req.header(header::COOKIE, c)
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
        self.bodies.push(body.clone());
        Resp {
            status,
            location,
            body,
        }
    }

    async fn get(&mut self, path: &str) -> Resp {
        let req = self.http.get(format!("{}{path}", self.base));
        self.send(req).await
    }

    async fn post(&mut self, path: &str, csrf: &str, fields: &[(&str, &str)]) -> Resp {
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

    async fn submit(&mut self, page: &str, path: &str, fields: &[(&str, &str)]) -> Resp {
        let p = self.get(page).await;
        assert_eq!(p.status, StatusCode::OK, "{page}: {}", p.body);
        self.post(path, &p.csrf(), fields).await
    }

    async fn sign_in(&mut self, user: &str, name: &str) {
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
}

// ---------------------------------------------------------- fake Discord

#[derive(Default)]
struct FakeDiscord {
    services: Mutex<Option<Arc<dyn TenantServicesFactory>>>,
}

struct FakeConnection(Arc<AtomicBool>);

impl BotConnection for FakeConnection {
    fn shutdown(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    fn update_commands(&self, _register: Vec<String>, _clear: Vec<String>) {}
}

struct FakeConnector;

impl BotConnector for FakeConnector {
    fn connect(&self, _session: BotSession) -> Box<dyn BotConnection> {
        Box::new(FakeConnection(Arc::new(AtomicBool::new(true))))
    }
}

// ------------------------------------------------------------ Docker bits

fn docker_available() -> bool {
    Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ensure_image() {
    let present = Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success());
    if !present {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        let ok = Command::new("docker")
            .args(["build", "-q", "-t", TOOL_IMAGE])
            .arg(&dir)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "cannot build {TOOL_IMAGE}");
    }
}

/// Removes this test's containers and network.
struct DockerCleanup {
    instance: String,
    network: String,
}

impl Drop for DockerCleanup {
    fn drop(&mut self) {
        let out = Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={LABEL_INSTANCE}={}", self.instance),
            ])
            .output();
        if let Ok(out) = out {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = Command::new("docker").args(["rm", "-f", id]).output();
            }
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

// ---------------------------------------------------------------- daemon

#[derive(Debug, Clone, Copy)]
struct Tenant {
    id: TenantId,
    helper: AgentKey,
    /// A's second agent on the platform's Claude model (channel `chan-plat`).
    plat: Option<AgentKey>,
}

fn definition(slug: &str, model: &str, mark: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.to_owned(),
        model: model.to_owned(),
        effort: Default::default(),
        network: Default::default(),
        instructions: format!("You help. {mark}"),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

async fn make_tenant(store: &Store, name: &str, owner: &str, mark: &str, plat: bool) -> Tenant {
    let id = store
        .operator()
        .create_tenant(name, owner)
        .await
        .unwrap()
        .id;
    let ts = store.tenant(id);
    ts.set_bot(
        &master(),
        &NewBot {
            application_id: format!("8{}", &owner[1..]),
            bot_user_id: format!("7{}", &owner[1..]),
            bot_name: format!("{name} Bot"),
            token: SecretString::new(format!("BYOKE2EBOTTOKEN-{name}-SECRET")),
        },
    )
    .await
    .unwrap();
    // Starts on Claude; tenant A switches it to OpenAI in the console.
    let helper = ts
        .create_agent(definition("helper", CLAUDE, mark))
        .await
        .unwrap()
        .key;
    ts.bind_channel(FakeChannel::KIND, "chan", helper, owner)
        .await
        .unwrap();
    let plat = if plat {
        let k = ts
            .create_agent(definition("plat", CLAUDE, mark))
            .await
            .unwrap()
            .key;
        ts.bind_channel(FakeChannel::KIND, "chan-plat", k, owner)
            .await
            .unwrap();
        Some(k)
    } else {
        None
    };
    Tenant { id, helper, plat }
}

/// Seeds A's quota as used up before the daemon starts (the quota tracker
/// loads the month's spend at startup and then keeps it in memory, so the
/// spend is written before assembly, as it would exist after earlier runs).
async fn exhaust_quota(store: &Store, a: &Tenant) {
    // Quota 1 USD, platform spend 2 USD this month.
    store
        .operator()
        .set_monthly_quota(a.id, Some(1_000_000))
        .await
        .unwrap();
    store
        .tenant(a.id)
        .record_usage_with(
            &UsageRecord {
                agent_key: a.plat.unwrap(),
                conversation_id: None,
                run_id: agents_core::RunId::new(),
                provider: "anthropic".into(),
                model: CLAUDE.into(),
                input_tokens: 1,
                output_tokens: 1,
                cache_creation_tokens: 0,
                cache_read_tokens: 0,
                cost_micros: 2_000_000,
            },
            UsageMeta {
                source: CredentialSource::Platform,
                priced: true,
            },
        )
        .await
        .unwrap();
}

struct Daemon {
    _dir: tempfile::TempDir,
    db_path: std::path::PathBuf,
    store: Store,
    models: FakeModels,
    channel: Arc<FakeChannel>,
    discord: Arc<FakeDiscord>,
    mock: MockDiscord,
    console: String,
    _asm: Assembly,
    a: Tenant,
    b: Tenant,
    _stop: watch::Sender<bool>,
    _cancel: watch::Sender<bool>,
    _docker: Option<DockerCleanup>,
}

impl Daemon {
    async fn start(docker: bool) -> Self {
        Self::start_with(docker, false).await
    }

    async fn start_with(docker: bool, exhausted_a: bool) -> Self {
        logs();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let config_path = dir.path().join("agents.toml");
        std::fs::write(
            &config_path,
            format!(
                r#"
data_dir = "{}"
public_url = "{ORIGIN}"
[runtime_image]
image = "{TOOL_IMAGE}"
[limits]
run_timeout_secs = 120
[model_provider]
kind = "anthropic"
model = "{CLAUDE}"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
"#,
                data.display()
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        let store = Store::open(config.database_path()).await.unwrap();
        let a = make_tenant(&store, "Alpha", OWNER_A, MARK_A, true).await;
        let b = make_tenant(&store, "Bravo", OWNER_B, MARK_B, false).await;
        if exhausted_a {
            exhaust_quota(&store, &a).await;
        }

        let models = FakeModels::default();
        let model_url = spawn_fake_models(models.clone()).await;

        // The production resolver: tenant keys first, then the platform's
        // Claude provider (the real Anthropic provider with the platform key).
        let platform: Arc<dyn agents_model::ModelProvider> =
            Arc::new(AnthropicProvider::new(PLATFORM_KEY.to_owned()).with_base_url(&model_url));
        let resolver = Arc::new(
            TenantKeyResolver::new(
                store.clone(),
                master(),
                ProviderSet::single(platform),
                agents_model::shared_http_client(),
            )
            .with_openai_base_url(&model_url)
            .with_anthropic_base_url(&model_url),
        );

        let (sandbox, docker_cleanup): (Arc<dyn ToolSandbox>, _) = if docker {
            let instance = format!("byok{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
            let mut sc = SandboxConfig::new(TOOL_IMAGE, &config.data_dir);
            sc.runtime = agents_sandbox::test_runtime();
            sc.instance = instance.clone();
            sc.network = format!("agents-byok-{instance}");
            let cleanup = DockerCleanup {
                instance,
                network: sc.network.clone(),
            };
            let d = Arc::new(DockerToolSandbox::connect(sc).unwrap());
            agentsd::app::prepare_sandbox(&d).await;
            d.health_check().await.unwrap();
            (d, Some(cleanup))
        } else {
            (Arc::new(FakeToolSandbox::new()), None)
        };

        let channel = Arc::new(FakeChannel::default());
        let channels: Arc<dyn TenantChannels> =
            Arc::new(SharedChannels::new(vec![channel.clone()]));
        let discord = Arc::new(FakeDiscord::default());
        let fake = discord.clone();
        let (cancel, cancel_rx) = watch::channel(false);
        let asm = assemble(AssemblyDeps {
            store: store.clone(),
            resolver,
            sandbox,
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
                    Arc::new(FakeConnector)
                }),
                options: SupervisorOptions::default(),
                shared: None,
            }),
            channels: Some(channels),
            limits: config.limits.clone(),
            tenants: config.tenants.clone(),
            data_dir: config.data_dir.clone(),
            pricing: config.platform_pricing(),
            platform_model: None,
            cancel_runs: cancel_rx,
            clock: Arc::new(agents_scheduler::SystemClock),
            http: reqwest::Client::new(),
            line: None,
            context_editing: None,
            compaction: None,
        })
        .await
        .unwrap();
        let (stop, stop_rx) = watch::channel(false);
        tokio::spawn(asm.events.clone().run_poller(async move {
            let mut rx = stop_rx;
            let _ = rx.wait_for(|s| *s).await;
        }));
        let bots = asm.bots.clone().unwrap();
        bots.flush().await;

        // The console, wired like `app::console_deps`, with the real key
        // checker pointed at the fake provider.
        let mock = MockDiscord::default();
        let api = serve(
            axum::Router::new()
                .route("/oauth2/token", axum::routing::post(mock_token))
                .route("/users/@me", axum::routing::get(mock_me))
                .with_state(mock.clone()),
        )
        .await;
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
            key_validator: Arc::new(ModelKeyChecker::with_endpoints(KeyCheckEndpoints {
                anthropic_base_url: Some(model_url.clone()),
                openai_base_url: Some(model_url.clone()),
            })),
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
        Self {
            db_path: config.database_path(),
            _dir: dir,
            store,
            models,
            channel,
            discord,
            mock,
            console,
            _asm: asm,
            a,
            b,
            _stop: stop,
            _cancel: cancel,
            _docker: docker_cleanup,
        }
    }

    async fn login(&self, user: &str, name: &str) -> Browser {
        let mut b = Browser {
            base: self.console.clone(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            cookies: BTreeMap::new(),
            mock: self.mock.clone(),
            bodies: Vec::new(),
        };
        b.sign_in(user, name).await;
        b
    }

    /// A's owner registers A's OpenAI key in the console and switches A's
    /// `helper` to `gpt-6.1-sol`. Returns the signed-in browser.
    async fn a_byok_via_console(&self) -> Browser {
        let ws = self.a.id;
        let mut br = self.login(OWNER_A, "Ann").await;
        let settings = format!("/console/w/{ws}/settings");
        let r = br
            .submit(
                &settings,
                &format!("/console/w/{ws}/settings/model-keys/openai"),
                &[("key", A_OPENAI_KEY)],
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "key not saved: {}", r.body);
        let page = br.get(&settings).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(
            page.body.contains("Valid"),
            "settings page shows the key as valid"
        );
        // The key check went to the fake /v1/models with A's key.
        assert!(
            self.models
                .calls()
                .iter()
                .any(|c| c.path == "/v1/models" && c.credential == A_OPENAI_KEY),
            "the key was validated with the provider"
        );

        // The agent edit page now offers the OpenAI model.
        let edit = format!("/console/w/{ws}/agents/helper");
        let form = br.get(&edit).await;
        assert_eq!(form.status, StatusCode::OK, "{}", form.body);
        assert!(
            form.body.contains(&format!("<option value=\"{GPT}\"")),
            "OpenAI models offered after registering the key"
        );
        let instructions = format!("You help. {MARK_A}");
        let r = br
            .post(
                &edit,
                &form.csrf(),
                &[
                    ("name", "helper"),
                    ("slug", "helper"),
                    ("model", GPT),
                    ("effort", "medium"),
                    ("instructions", &instructions),
                    ("network", "none"),
                ],
            )
            .await;
        assert_eq!(
            r.status,
            StatusCode::SEE_OTHER,
            "agent not saved: {}",
            r.body
        );
        let def = self
            .store
            .tenant(ws)
            .agent_record(self.a.helper)
            .await
            .unwrap()
            .unwrap()
            .definition;
        assert_eq!(def.model, GPT);
        br
    }

    /// Delivers a message through `tenant`'s bot services, in the background.
    fn deliver(
        &self,
        tenant: TenantId,
        channel: &str,
        thread: &str,
        text: &str,
    ) -> tokio::task::JoinHandle<()> {
        let handler = self
            .discord
            .services
            .lock()
            .unwrap()
            .clone()
            .unwrap()
            .services(tenant)
            .handler;
        let msg = InboundMessage {
            route: Default::default(),
            conversation: ConversationRef {
                channel_kind: FakeChannel::KIND.into(),
                channel_key: channel.into(),
                conversation_key: thread.into(),
            },
            message_id: "m-byok".into(),
            source: agents_core::channel::MessageRef {
                channel_kind: FakeChannel::KIND.into(),
                channel_key: thread.into(),
                message_id: "m-byok".into(),
            },
            author: Author {
                id: "u1".into(),
                display_name: "Mos".into(),
            },
            text: text.into(),
            attachments: vec![],
        };
        tokio::spawn(async move { handler.handle(msg).await })
    }

    /// Replies sent to the conversation `thread`.
    fn replies_in(&self, thread: &str) -> Vec<String> {
        self.channel
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| match t {
                OutboundTarget::Conversation(c) => c.conversation_key == thread,
                _ => false,
            })
            .map(|(_, m)| m.text.clone())
            .collect()
    }

    fn all_replies(&self) -> Vec<String> {
        self.channel
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, m)| m.text.clone())
            .collect()
    }

    async fn reply(&self, thread: &str, limit: Duration) -> String {
        let start = Instant::now();
        loop {
            if let Some(r) = self.replies_in(thread).into_iter().next() {
                return r;
            }
            assert!(
                start.elapsed() < limit,
                "no reply in {thread} after {limit:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// A read-only connection to the daemon's database file (sqlx, so the
    /// test does not need the `sqlite3` CLI on the host).
    async fn db(&self) -> sqlx::SqlitePool {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&self.db_path)
            .read_only(true);
        sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .expect("open the daemon's database read-only")
    }

    /// `(tenant name, provider, credential source, priced)` of every usage
    /// row, read from the database file.
    async fn usage_rows(&self) -> Vec<(String, String, String, String)> {
        let pool = self.db().await;
        let rows: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT t.name, u.provider, u.credential_source, u.priced FROM model_usage u \
             JOIN tenants t ON t.id = u.tenant_id ORDER BY u.id",
        )
        .fetch_all(&pool)
        .await
        .expect("read usage rows");
        pool.close().await;
        rows.into_iter()
            .map(|(t, p, s, priced)| (t, p, s, priced.to_string()))
            .collect()
    }

    /// Every value of every table as text, one per line (stored messages
    /// and tool results included).
    async fn db_dump(&self) -> String {
        use sqlx::Row;
        let pool = self.db().await;
        let tables: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .fetch_all(&pool)
                .await
                .expect("list tables");
        let mut dump = String::new();
        for table in tables {
            let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
                .bind(&table)
                .fetch_all(&pool)
                .await
                .expect("list columns");
            if cols.is_empty() {
                continue;
            }
            let select = cols
                .iter()
                .map(|c| format!("CAST(\"{c}\" AS TEXT)"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!("SELECT {select} FROM \"{table}\"");
            let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
                .fetch_all(&pool)
                .await
                .expect("read table");
            for row in rows {
                for i in 0..cols.len() {
                    if let Ok(Some(v)) = row.try_get::<Option<String>, _>(i) {
                        dump.push_str(&v);
                        dump.push('\n');
                    }
                }
            }
        }
        pool.close().await;
        dump
    }

    /// Model calls attributed to `mark`'s tenant.
    fn calls_of(&self, mark: &str) -> Vec<Call> {
        self.models
            .model_calls()
            .into_iter()
            .filter(|c| c.tenant_mark() == Some(mark))
            .collect()
    }

    /// Nothing anywhere visible holds a model credential: replies, model
    /// input, the database (messages, tool results) and the logs.
    async fn assert_no_leaks(&self, browser: Option<&Browser>) {
        for (i, r) in self.all_replies().iter().enumerate() {
            assert_no_key(&format!("reply #{i}"), r);
        }
        for (i, c) in self.models.calls().iter().enumerate() {
            assert_no_key(&format!("model request body #{i} ({})", c.path), &c.body);
        }
        assert_no_key("database dump", &self.db_dump().await);
        if let Some(b) = browser {
            for (i, body) in b.bodies.iter().enumerate() {
                assert_no_key(&format!("console response #{i}"), body);
            }
        }
        assert_no_key("logs", &log_text());
    }
}

const REPLY_WAIT: Duration = Duration::from_secs(60);

// ================================================================ tests

/// Scenario 1: tenant A with its own OpenAI key and tenant B on the
/// platform's Claude credentials chat concurrently (tenant-model-credentials
/// 執行時的憑證選擇 / 租戶 Key 的隔離; usage-metering 租戶 Key 的呼叫).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tenant_key_and_platform_runs_use_only_their_own_credentials() {
    let d = Daemon::start(false).await;
    let browser = d.a_byok_via_console().await;
    let before = d.models.model_calls().len();
    assert_eq!(before, 0, "no model call before the chats");

    let ha = d.deliver(d.a.id, "chan", "thread-a1", "hello from A");
    let hb = d.deliver(d.b.id, "chan", "thread-b1", "hello from B");
    let ra = d.reply("thread-a1", REPLY_WAIT).await;
    let rb = d.reply("thread-b1", REPLY_WAIT).await;
    ha.await.unwrap();
    hb.await.unwrap();
    assert_eq!(ra, "reply via openai", "A answered by the OpenAI model");
    assert_eq!(
        rb, "reply via anthropic",
        "B answered by the platform Claude"
    );

    let calls = d.models.model_calls();
    assert!(
        calls.iter().all(|c| c.tenant_mark().is_some()),
        "every model call belongs to A or B"
    );
    let a_calls = d.calls_of(MARK_A);
    let b_calls = d.calls_of(MARK_B);
    assert_eq!(a_calls.len(), 1, "A: one model call");
    assert_eq!(b_calls.len(), 1, "B: one model call");
    for c in &a_calls {
        assert_eq!(c.path, "/v1/responses", "A's call goes to OpenAI");
        assert!(c.credential == A_OPENAI_KEY, "A's call uses A's key only");
    }
    for c in &b_calls {
        assert_eq!(c.path, "/v1/messages", "B's call goes to Anthropic");
        assert!(
            c.credential == PLATFORM_KEY,
            "B's call uses the platform key"
        );
    }

    // Usage rows: A's are openai / tenant (unpriced), B's anthropic / platform.
    let rows = d.usage_rows().await;
    let a_rows: Vec<_> = rows.iter().filter(|r| r.0 == "Alpha").collect();
    let b_rows: Vec<_> = rows.iter().filter(|r| r.0 == "Bravo").collect();
    assert_eq!(a_rows.len(), 1, "{rows:?}");
    assert_eq!(b_rows.len(), 1, "{rows:?}");
    for r in &a_rows {
        assert_eq!((r.1.as_str(), r.2.as_str()), ("openai", "tenant"), "{r:?}");
        assert_eq!(r.3, "0", "no OpenAI price: the row is unpriced");
    }
    for r in &b_rows {
        assert_eq!(
            (r.1.as_str(), r.2.as_str()),
            ("anthropic", "platform"),
            "{r:?}"
        );
        assert_eq!(r.3, "1");
    }
    // Only B's platform usage counts toward a quota; A's is not spend.
    let now = chrono::Utc::now();
    let a_platform = d
        .store
        .tenant(d.a.id)
        .month_usage_by_source(now, CredentialSource::Platform)
        .await
        .unwrap();
    assert_eq!(a_platform.cost_micros, 0);

    d.assert_no_leaks(Some(&browser)).await;
}

/// Scenario 2: A's monthly quota is used up (agent-runtime
/// 額度用盡時使用租戶 Key 的 Agent / 額度已用盡時收到訊息).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exhausted_quota_blocks_only_platform_runs() {
    // Quota 1 USD, platform spend 2 USD this month.
    let d = Daemon::start_with(false, true).await;
    let browser = d.a_byok_via_console().await;

    let h1 = d.deliver(d.a.id, "chan", "thread-a-byok", "hello");
    let byok = d.reply("thread-a-byok", REPLY_WAIT).await;
    h1.await.unwrap();
    assert_eq!(byok, "reply via openai", "the tenant-key agent still runs");

    let h2 = d.deliver(d.a.id, "chan-plat", "thread-a-plat", "hello");
    let plat = d.reply("thread-a-plat", REPLY_WAIT).await;
    h2.await.unwrap();
    assert_eq!(plat, messages::TENANT_QUOTA_EXHAUSTED);

    let a_calls = d.calls_of(MARK_A);
    assert_eq!(a_calls.len(), 1, "only the tenant-key run called a model");
    assert!(
        a_calls
            .iter()
            .all(|c| c.credential == A_OPENAI_KEY && c.path == "/v1/responses"),
        "no platform-credential call for A"
    );
    // B is unaffected by A's quota.
    let hb = d.deliver(d.b.id, "chan", "thread-b", "hello");
    assert_eq!(d.reply("thread-b", REPLY_WAIT).await, "reply via anthropic");
    hb.await.unwrap();

    d.assert_no_leaks(Some(&browser)).await;
}

/// Scenario 3 (Docker): the agents look for credentials in their sandbox
/// with the bash tool (model-provider 模型憑證不離開平台 檢查 sandbox;
/// tenant-model-credentials Agent 嘗試讀取 Key). Skipped without Docker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sandbox_holds_no_model_credentials() {
    if !docker_available() {
        eprintln!("skipping: Docker not reachable");
        return;
    }
    ensure_image();
    let d = Daemon::start(true).await;
    let browser = d.a_byok_via_console().await;

    let ha = d.deliver(d.a.id, "chan", "thread-a-inspect", INSPECT);
    let hb = d.deliver(d.b.id, "chan", "thread-b-inspect", INSPECT);
    let limit = Duration::from_secs(180);
    let ra = d.reply("thread-a-inspect", limit).await;
    let rb = d.reply("thread-b-inspect", limit).await;
    ha.await.unwrap();
    hb.await.unwrap();

    for (who, r, label) in [("A", &ra, "openai"), ("B", &rb, "anthropic")] {
        assert!(
            r.starts_with(&format!("inspected via {label}: ")),
            "{who}: the final reply quotes the tool result: {r}"
        );
        // The tool really ran in the sandbox.
        assert!(r.contains("== env") && r.contains("== end"), "{who}: {r}");
        assert!(r.contains("PATH="), "{who}: env was printed: {r}");
        let hits = r
            .split("== hits")
            .nth(1)
            .and_then(|s| s.split("== end").next())
            .unwrap_or("");
        let hits = hits
            .replace("\\n", "\n")
            .replace(['"', '\\'], "")
            .trim()
            .to_owned();
        assert!(hits.is_empty(), "{who}: files with a key: {hits}");
        for var in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AGENTS_MASTER_KEY",
        ] {
            assert!(!r.contains(var), "{who}: sandbox env has {var}");
        }
    }
    // Each run made two calls (tool call, then the final answer), each with
    // its own credential only.
    let a_calls = d.calls_of(MARK_A);
    let b_calls = d.calls_of(MARK_B);
    assert_eq!(a_calls.len(), 2);
    assert_eq!(b_calls.len(), 2);
    assert!(a_calls.iter().all(|c| c.credential == A_OPENAI_KEY));
    assert!(b_calls.iter().all(|c| c.credential == PLATFORM_KEY));
    // The tool results went back to the model and were stored.
    let dump = d.db_dump().await;
    assert!(dump.contains("== hits"), "tool results are stored");

    d.assert_no_leaks(Some(&browser)).await;
}

/// Scenario 4: OpenAI rejects A's key (tenant-model-credentials Key 被撤銷).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoked_tenant_key_is_reported_and_never_falls_back() {
    let d = Daemon::start(false).await;
    let mut browser = d.a_byok_via_console().await;
    d.models.revoke(A_OPENAI_KEY);

    let h = d.deliver(d.a.id, "chan", "thread-a-revoked", "hello");
    let r = d.reply("thread-a-revoked", REPLY_WAIT).await;
    h.await.unwrap();
    assert_eq!(r, messages::TENANT_KEY_INVALID);
    assert_ne!(r, messages::PROVIDER_MISCONFIGURED);

    let a_calls = d.calls_of(MARK_A);
    assert_eq!(a_calls.len(), 1, "an auth failure is not retried");
    assert_eq!(a_calls[0].credential, A_OPENAI_KEY);
    assert!(
        d.models
            .model_calls()
            .iter()
            .all(|c| c.credential != PLATFORM_KEY),
        "no call with the platform credentials"
    );
    assert!(
        d.usage_rows()
            .await
            .iter()
            .all(|r| r.0 != "Alpha" || r.2 != "platform")
    );

    // The settings page marks the key invalid.
    let page = browser
        .get(&format!("/console/w/{}/settings", d.a.id))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("Invalid, replace it"),
        "the settings page shows the key as invalid"
    );

    d.assert_no_leaks(Some(&browser)).await;
}
