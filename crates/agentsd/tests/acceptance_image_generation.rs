//! Blind acceptance tests of image generation through the runner and the
//! daemon's startup checks (image-generation, tenant-model-credentials,
//! usage-metering, model-provider).
//!
//! Derived from openspec/changes/image-generation/specs and the public
//! interfaces of `agentsd` (`runner::{AgentRunner, RunnerDeps}`,
//! `app::{image_generation_wiring, image_platform_key_with}`) and
//! `agents_tool_image`. The chat model is the scripted `FakeProvider`;
//! OpenAI Images and Google Drive are local axum fakes.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing, RunOutcome,
    TenantKeyResolver,
};
use agents_connector_gdrive::{CONNECTOR_ID, Gdrive, GdriveSettings, GoogleEndpoints};
use agents_core::agent::Effort;
use agents_core::config::{Config, ImagePrices, PricingEntry, ProviderKind as ConfigKind};
use agents_core::image::{
    IMAGE_TOOL_NAME, ImageUnavailable, PLATFORM_IMAGE_KEY_ENV, image_generation_availability,
};
use agents_core::sandbox::NetworkMode;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentSpec, PlatformModel, ResourceLimits, TenantId};
use agents_model::{MessagesRequest, ProviderSet};
use agents_store::{AgentDefinition, KeyProvider, MasterKey, NewModelKey, SecretString, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agents_tool_image::{ImageGeneration, ImageGenerationDeps, ImageSettings};
use agentsd::runner::{AgentRunner, RunnerDeps};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::watch;
use url::Url;

const PLATFORM: &str = "claude-sonnet-5";
const CLAUDE: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6.1-sol";
const IMAGE_MODEL: &str = "gpt-image-2.6";
const MASTER: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
const PLATFORM_IMAGE_KEY: &str = "sk-PLATFORM-IMAGE-0123456789abcdefghij";
const TENANT_OPENAI_KEY: &str = "sk-proj-TENANT-OPENAI-9876543210qrstuv";
const CLIENT_SECRET: &str = "SECRET-CLIENT";
const REFRESH: &str = "1//REFRESH-agentsd";
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn master() -> MasterKey {
    MasterKey::from_base64(MASTER).unwrap()
}

fn prices() -> ImagePrices {
    ImagePrices {
        text_input_per_mtok_micros: 5_000_000,
        text_cached_input_per_mtok_micros: 0,
        image_input_per_mtok_micros: 8_000_000,
        image_cached_input_per_mtok_micros: 0,
        image_output_per_mtok_micros: 30_000_000,
    }
}

// --------------------------------------------------------- OpenAI fake

#[derive(Clone, Debug)]
struct OaReq {
    path: String,
    auth: String,
}

#[derive(Clone, Default)]
struct OpenAi {
    reqs: Arc<Mutex<Vec<OaReq>>>,
    base: String,
}

async fn oa_handle(State(o): State<OpenAi>, uri: Uri, headers: HeaderMap) -> Response {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    o.reqs.lock().unwrap().push(OaReq {
        path: uri.path().to_owned(),
        auth: auth.clone(),
    });
    if !uri.path().starts_with("/v1/images/") {
        return (StatusCode::NOT_FOUND, "chat must not reach OpenAI").into_response();
    }
    if auth.contains("REVOKED") {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": {"message": "Incorrect API key", "type": "invalid_request_error", "code": "invalid_api_key"}})),
        )
            .into_response();
    }
    if auth.contains("MODERATED") {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": {"message": "Your request was rejected by the safety system.", "type": "image_generation_user_error", "code": "moderation_blocked"}})),
        )
            .into_response();
    }
    axum::Json(json!({
        "created": 1,
        "data": [{"b64_json": PNG_B64}],
        "usage": {"input_tokens": 1050, "input_tokens_details": {"text_tokens": 50, "image_tokens": 1000},
                  "output_tokens": 4000, "total_tokens": 5050}
    }))
    .into_response()
}

impl OpenAi {
    async fn start() -> Self {
        let mut o = OpenAi::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        o.base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(oa_handle).with_state(o.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        o
    }

    fn requests(&self) -> Vec<OaReq> {
        self.reqs.lock().unwrap().clone()
    }

    fn image_requests(&self) -> Vec<OaReq> {
        self.requests()
            .into_iter()
            .filter(|r| r.path.starts_with("/v1/images/"))
            .collect()
    }
}

// --------------------------------------------------------- Google fake

#[derive(Default)]
struct GState {
    files: HashMap<String, (String, String, Option<String>)>,
    access: Vec<String>,
    n: u64,
}

#[derive(Clone, Default)]
struct Google(Arc<Mutex<GState>>);

fn gj(v: Value) -> Response {
    axum::Json(v).into_response()
}

fn literals(q: &str) -> Vec<String> {
    let mut lits = Vec::new();
    let mut chars = q.chars();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut lit = String::new();
        loop {
            match chars.next() {
                Some('\\') => {
                    if let Some(c) = chars.next() {
                        lit.push(c)
                    }
                }
                Some('\'') | None => break,
                Some(c) => lit.push(c),
            }
        }
        lits.push(lit);
    }
    lits
}

async fn g_handle(
    State(g): State<Google>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri
        .path()
        .strip_prefix("/g/")
        .unwrap_or(uri.path())
        .to_owned();
    let mut s = g.0.lock().unwrap();
    if path == "token" {
        let form: HashMap<String, String> =
            url::form_urlencoded::parse(&body).into_owned().collect();
        if form.get("refresh_token").map(String::as_str) != Some(REFRESH) {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "invalid_grant"})),
            )
                .into_response();
        }
        s.n += 1;
        let t = format!("ya29.T{}", s.n);
        s.access.push(t.clone());
        return gj(json!({"access_token": t, "expires_in": 3600, "token_type": "Bearer"}));
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|a| a.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_owned();
    if !s.access.contains(&bearer) {
        return (StatusCode::UNAUTHORIZED, "Invalid Credentials").into_response();
    }
    let query: HashMap<String, String> =
        url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .into_owned()
            .collect();
    match (method, path.as_str()) {
        (Method::GET, "drive/v3/files") => {
            let lits = literals(query.get("q").map(String::as_str).unwrap_or(""));
            if lits.len() != 3 {
                return (StatusCode::BAD_REQUEST, "q").into_response();
            }
            let parent = (lits[0] != "root").then(|| lits[0].clone());
            let files: Vec<Value> = s
                .files
                .iter()
                .filter(|(_, (n, m, p))| *p == parent && *n == lits[1] && *m == lits[2])
                .map(|(id, (n, m, _))| json!({"id": id, "name": n, "mimeType": m}))
                .collect();
            gj(json!({"files": files}))
        }
        (Method::POST, "drive/v3/files") => {
            let meta: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
            s.n += 1;
            let id = format!("folder-{}", s.n);
            let name = meta["name"].as_str().unwrap_or_default().to_owned();
            let mime = meta["mimeType"].as_str().unwrap_or_default().to_owned();
            s.files.insert(
                id.clone(),
                (
                    name.clone(),
                    mime.clone(),
                    meta["parents"][0].as_str().map(Into::into),
                ),
            );
            gj(json!({"id": id, "name": name, "mimeType": mime}))
        }
        (Method::POST, "upload/drive/v3/files") => {
            s.n += 1;
            let id = format!("img-{}", s.n);
            s.files
                .insert(id.clone(), ("image.png".into(), "image/png".into(), None));
            gj(json!({"id": id, "name": "image.png", "mimeType": "image/png"}))
        }
        _ => (StatusCode::NOT_FOUND, "no such endpoint").into_response(),
    }
}

async fn start_google() -> Url {
    let g = Google::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(g_handle).with_state(g);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Url::parse(&format!("http://{addr}/g/")).unwrap()
}

fn gdrive_settings(url: &Url) -> GdriveSettings {
    GdriveSettings {
        public_url: Url::parse("https://agents.example.com").unwrap(),
        client_id: "client.apps.googleusercontent.com".into(),
        client_secret: SecretString::new(CLIENT_SECRET),
        api_key: "browser-key".into(),
        project_number: "1".into(),
        link_signing_key: SecretString::new("link-key"),
        master_key: master(),
        endpoints: GoogleEndpoints::under(url),
        link_ttl: GdriveSettings::DEFAULT_LINK_TTL,
        max_file_bytes: GdriveSettings::DEFAULT_MAX_FILE_BYTES,
        max_read_chars: agents_connector_gdrive::GdriveSettings::DEFAULT_MAX_READ_CHARS,
        http_timeout: Duration::from_secs(10),
    }
}

// ------------------------------------------------------------------ rig

struct RigOpts {
    platform_drive: bool,
    platform_image: bool,
    quota: u64,
    exec_delay: Option<Duration>,
}

impl Default for RigOpts {
    fn default() -> Self {
        Self {
            platform_drive: true,
            platform_image: true,
            quota: 1_000_000_000,
            exec_delay: None,
        }
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    db_path: std::path::PathBuf,
    store: Store,
    directory: Arc<AgentDirectory>,
    runner: Arc<AgentRunner>,
    quota: Arc<QuotaTracker>,
    chat: FakeProvider,
    openai: OpenAi,
    _shutdown: watch::Sender<bool>,
    tenant: TenantId,
}

impl Rig {
    async fn new(o: RigOpts) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("agents.db");
        let store = Store::open(&db_path).await.unwrap();
        let tenant = store.operator().create_tenant("A", "oa").await.unwrap().id;
        let directory = Arc::new(
            AgentDirectory::load(
                store.clone(),
                DirectoryConfig {
                    data_dir: dir.path().to_path_buf(),
                    default_resources: ResourceLimits::default(),
                },
            )
            .await
            .unwrap(),
        );
        let quota = Arc::new(QuotaTracker::new(store.clone(), o.quota));
        let chat = FakeProvider::new();
        let openai = OpenAi::start().await;
        let resolver = Arc::new(
            TenantKeyResolver::new(
                store.clone(),
                master(),
                ProviderSet::single(Arc::new(chat.clone())),
                agents_model::shared_http_client(),
            )
            .with_anthropic_base_url("http://127.0.0.1:9".to_owned())
            // A chat call with any OpenAI key would show up in the fake.
            .with_openai_base_url(openai.base.clone()),
        );
        let (shutdown, shutdown_rx) = watch::channel(false);
        let agent_loop = AgentLoop::with_resolver(
            resolver,
            store.clone(),
            Pricing::new(vec![PricingEntry {
                provider: ConfigKind::Anthropic,
                model: PLATFORM.into(),
                input_per_mtok_micros: 4_000_000,
                output_per_mtok_micros: 20_000_000,
                cache_write_per_mtok_micros: 0,
                cache_read_per_mtok_micros: 0,
            }]),
            LoopLimits {
                run_timeout: Duration::from_secs(60),
                ..LoopLimits::default()
            },
        )
        .with_platform_model(PlatformModel {
            model: PLATFORM.into(),
            effort: Effort::Medium,
        });
        let image_generation = if o.platform_drive {
            let gurl = start_google().await;
            let gdrive = Gdrive::new(gdrive_settings(&gurl), store.clone()).unwrap();
            Some(Arc::new(ImageGeneration::new(ImageGenerationDeps {
                settings: ImageSettings {
                    model: IMAGE_MODEL.into(),
                    timeout: Duration::from_secs(30),
                    max_input_images: 4,
                    max_input_image_bytes: 5 * 1024 * 1024,
                    platform_prices: o.platform_image.then(prices),
                    openai_base_url: Some(openai.base.clone()),
                },
                platform_key: o.platform_image.then(|| PLATFORM_IMAGE_KEY.to_owned()),
                gdrive: gdrive.connector(),
                store: store.clone(),
                master_key: master(),
                quota: quota.clone(),
                http: reqwest::Client::new(),
            })))
        } else {
            None
        };
        let mut sandbox = FakeToolSandbox::new();
        sandbox.exec_delay = o.exec_delay;
        let runner = AgentRunner::new(RunnerDeps {
            agent_loop,
            store: store.clone(),
            directory: directory.clone(),
            quota: quota.clone(),
            limiter: Arc::new(RunLimiter::new(store.clone(), 10, 10)),
            sandbox: Arc::new(sandbox),
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
            image_generation,
            sandbox_tools: agents_agent_loop::tools::sandbox_tools(),
            shutdown: shutdown_rx,
        });
        Self {
            _dir: dir,
            db_path,
            store,
            directory,
            runner,
            quota,
            chat,
            openai,
            _shutdown: shutdown,
            tenant,
        }
    }

    /// A new agent (toggle untouched), with the Drive connector enabled.
    async fn agent(&self, slug: &str, model: &str) -> AgentSpec {
        self.directory
            .create(
                self.tenant,
                AgentDefinition {
                    slug: AgentId::new(slug).unwrap(),
                    name: format!("{slug} name"),
                    model: model.into(),
                    effort: Effort::High,
                    network: NetworkMode::None,
                    instructions: String::new(),
                    connectors: vec![CONNECTOR_ID.to_owned()],
                    resources: None,
                    disabled: false,
                },
            )
            .await
            .unwrap()
    }

    async fn enable(&self, agent: &AgentSpec, on: bool) {
        assert!(
            self.store
                .tenant(self.tenant)
                .set_image_generation_enabled(agent.key, on)
                .await
                .unwrap()
        );
    }

    async fn connect_drive(&self, agent: &AgentSpec) {
        self.store
            .tenant(self.tenant)
            .agent(agent.key)
            .await
            .unwrap()
            .save_drive_credential(
                &master(),
                &SecretString::new(REFRESH),
                &["https://www.googleapis.com/auth/drive.file".to_owned()],
            )
            .await
            .unwrap();
    }

    async fn set_openai_key(&self, key: &str) {
        self.store
            .tenant(self.tenant)
            .set_model_key(
                &master(),
                &NewModelKey {
                    provider: KeyProvider::OpenAi,
                    key: SecretString::new(key),
                    created_by: "u1".into(),
                },
            )
            .await
            .unwrap();
    }

    async fn run(&self, agent: &AgentSpec, text: &str) -> RunOutcome {
        self.runner
            .run(
                agent,
                ConversationTarget::Continue {
                    channel_kind: "discord".into(),
                    conversation_key: format!("c-{}", agent.id),
                },
                text.into(),
                MessageContext::default(),
            )
            .await
    }

    async fn usage_rows(
        &self,
    ) -> Vec<(
        String,
        String,
        Option<String>,
        String,
        String,
        i64,
        i64,
        i64,
    )> {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", self.db_path.display()))
            .await
            .unwrap();
        let rows = sqlx::query_as::<
            _,
            (
                String,
                String,
                Option<String>,
                String,
                String,
                i64,
                i64,
                i64,
            ),
        >(
            "SELECT call_kind, credential_source, conversation_id, run_id, model, cost_micros,
                    image_input_tokens, image_output_tokens
             FROM model_usage ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        rows
    }
}

fn names(req: &MessagesRequest) -> Vec<String> {
    req.tools
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect()
}

fn has_image_tool(req: &MessagesRequest) -> bool {
    names(req).iter().any(|n| n == IMAGE_TOOL_NAME)
}

fn system_text(req: &MessagesRequest) -> String {
    serde_json::to_string(&req.system).unwrap()
}

fn mentions_image_generation(system: &str) -> bool {
    let l = system.to_lowercase();
    l.contains(IMAGE_TOOL_NAME)
        || l.contains("image generation")
        || l.contains("generate image")
        || l.contains("generating image")
        || system.contains("生圖")
        || system.contains("產生圖片")
}

fn last_tool_result(req: &MessagesRequest) -> String {
    serde_json::to_string(req.messages.last().unwrap()).unwrap()
}

// ================================================ tool offering per run

/// Scenario 新 Agent 預設不能生圖 + 未提供工具時不提及生圖.
#[tokio::test]
async fn new_agent_has_no_image_tool_and_prompt_does_not_mention_it() {
    let rig = Rig::new(RigOpts::default()).await;
    let a = rig.agent("fresh", CLAUDE).await;
    rig.connect_drive(&a).await;
    assert_eq!(
        rig.store
            .tenant(rig.tenant)
            .image_generation_enabled(a.key)
            .await
            .unwrap(),
        Some(false),
        "toggle defaults to off"
    );
    rig.chat.push_response(text_response("I can't draw."));
    rig.run(&a, "你能幫我畫圖嗎").await;
    let req = &rig.chat.requests()[0];
    assert!(!has_image_tool(req), "{:?}", names(req));
    assert!(
        !mentions_image_generation(&system_text(req)),
        "system prompt mentions image generation: {}",
        system_text(req)
    );
}

/// Scenario 只有平台生圖可用 + Agent 知道自己能否生圖.
#[tokio::test]
async fn toggle_on_with_platform_image_offers_tool_and_prompt_says_drive() {
    let rig = Rig::new(RigOpts::default()).await;
    let a = rig.agent("painter", CLAUDE).await;
    rig.connect_drive(&a).await;
    rig.enable(&a, true).await;
    rig.chat.push_response(text_response("ok"));
    rig.run(&a, "hi").await;
    let req = &rig.chat.requests()[0];
    assert!(has_image_tool(req), "{:?}", names(req));
    let sys = system_text(req);
    assert!(mentions_image_generation(&sys), "{sys}");
    assert!(
        sys.contains("Drive"),
        "says results go to Google Drive: {sys}"
    );
}

/// Scenario 開關開啟但沒有任何憑證.
#[tokio::test]
async fn toggle_on_without_any_credential_offers_no_tool() {
    let rig = Rig::new(RigOpts {
        platform_image: false,
        ..Default::default()
    })
    .await;
    let a = rig.agent("painter", CLAUDE).await;
    rig.connect_drive(&a).await;
    rig.enable(&a, true).await;
    rig.chat.push_response(text_response("ok"));
    rig.run(&a, "hi").await;
    let req = &rig.chat.requests()[0];
    assert!(!has_image_tool(req), "{:?}", names(req));
    assert!(!mentions_image_generation(&system_text(req)));
}

/// Tenant OpenAI key alone is a credential.
#[tokio::test]
async fn toggle_on_with_tenant_openai_key_only_offers_tool() {
    let rig = Rig::new(RigOpts {
        platform_image: false,
        ..Default::default()
    })
    .await;
    rig.set_openai_key(TENANT_OPENAI_KEY).await;
    let a = rig.agent("painter", CLAUDE).await;
    rig.connect_drive(&a).await;
    rig.enable(&a, true).await;
    rig.chat.push_response(text_response("ok"));
    rig.run(&a, "hi").await;
    assert!(has_image_tool(&rig.chat.requests()[0]));
}

/// Scenario 平台未啟用 Google Drive.
#[tokio::test]
async fn platform_without_drive_offers_no_tool() {
    let rig = Rig::new(RigOpts {
        platform_drive: false,
        ..Default::default()
    })
    .await;
    rig.set_openai_key(TENANT_OPENAI_KEY).await;
    let a = rig.agent("painter", CLAUDE).await;
    rig.enable(&a, true).await;
    rig.chat.push_response(text_response("ok"));
    rig.run(&a, "hi").await;
    let req = &rig.chat.requests()[0];
    assert!(!has_image_tool(req), "{:?}", names(req));
    assert!(!mentions_image_generation(&system_text(req)));
}

/// `image_generation_wiring` without the Drive connector is `None`, and the
/// shared availability rule.
#[test]
fn wiring_and_availability_require_platform_drive() {
    let cfg = Config::parse(
        "data_dir = \"/var/lib/agents\"\npublic_url = \"https://agents.example.com\"\n\
         [runtime_image]\nimage = \"x:1\"\n[model_provider]\nkind = \"anthropic\"\n\
         model = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 1\n\
         price.output_per_mtok_micros = 1\nprice.cache_write_per_mtok_micros = 1\n\
         price.cache_read_per_mtok_micros = 1\n",
    )
    .unwrap();
    assert!(
        agentsd::app::image_generation_wiring(
            &cfg,
            None,
            Some("k".into()),
            master(),
            reqwest::Client::new()
        )
        .is_none()
    );
    assert_eq!(
        image_generation_availability(false, true, true),
        Err(ImageUnavailable::NoPlatformDrive)
    );
    assert_eq!(
        image_generation_availability(true, false, false),
        Err(ImageUnavailable::NoCredential)
    );
    assert!(image_generation_availability(true, true, false).is_ok());
    assert!(image_generation_availability(true, false, true).is_ok());
}

/// Scenario 未授權 Drive 仍提供工具 + 未授權 Drive 時要求生圖.
#[tokio::test]
async fn unconnected_drive_still_offers_tool_which_returns_connect_hint() {
    let rig = Rig::new(RigOpts::default()).await;
    let a = rig.agent("painter", CLAUDE).await;
    rig.enable(&a, true).await;
    rig.chat.push_response(tool_use_response(&[(
        "t1",
        IMAGE_TOOL_NAME,
        json!({"prompt": "a birthday card"}),
    )]));
    rig.chat
        .push_response(text_response("Please connect Google Drive first."));
    let out = rig.run(&a, "畫一張生日卡片").await;
    let _ = out;
    let reqs = rig.chat.requests();
    assert!(has_image_tool(&reqs[0]), "{:?}", names(&reqs[0]));
    assert_eq!(reqs.len(), 2, "the run continued after the tool error");
    let result = last_tool_result(&reqs[1]);
    assert!(result.contains("\"is_error\":true"), "{result}");
    assert!(result.contains("painter name Google"), "{result}");
    assert!(!result.contains("https://"), "{result}");
    assert!(rig.openai.requests().is_empty(), "provider not called");
    assert!(
        rig.usage_rows()
            .await
            .iter()
            .all(|r| r.0 != "image_generation"),
        "no image usage row"
    );
}

/// Scenario 開啟後下一次執行生效: the tool set is fixed at run start.
#[tokio::test]
async fn enabling_during_a_run_takes_effect_on_the_next_run() {
    let rig = Arc::new(
        Rig::new(RigOpts {
            exec_delay: Some(Duration::from_millis(1500)),
            ..Default::default()
        })
        .await,
    );
    let a = rig.agent("painter", CLAUDE).await;
    rig.connect_drive(&a).await;
    // Run 1: a slow bash call, during which the toggle is turned on.
    rig.chat.push_response(tool_use_response(&[(
        "b1",
        "bash",
        json!({"command": "sleep 1"}),
    )]));
    rig.chat.push_response(text_response("done"));
    let r = rig.clone();
    let a2 = a.clone();
    let run1 = tokio::spawn(async move { r.run(&a2, "work").await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    rig.enable(&a, true).await;
    run1.await.unwrap();
    let reqs = rig.chat.requests();
    assert_eq!(reqs.len(), 2);
    assert!(!has_image_tool(&reqs[0]));
    assert!(
        !has_image_tool(&reqs[1]),
        "the run in progress must not gain the tool"
    );
    // Run 2 starts after the change.
    rig.chat.push_response(text_response("ok"));
    rig.run(&a, "again").await;
    let reqs = rig.chat.requests();
    assert!(has_image_tool(reqs.last().unwrap()));
}

/// Turning the toggle off hides the tool from the next run.
#[tokio::test]
async fn disabling_hides_the_tool() {
    let rig = Rig::new(RigOpts::default()).await;
    let a = rig.agent("painter", CLAUDE).await;
    rig.connect_drive(&a).await;
    rig.enable(&a, true).await;
    rig.enable(&a, false).await;
    rig.chat.push_response(text_response("ok"));
    rig.run(&a, "hi").await;
    assert!(!has_image_tool(&rig.chat.requests()[0]));
}

// ========================================= credentials and metering E2E

/// Scenario Claude Agent 以租戶 OpenAI Key 生圖 + 以租戶 Key 生圖.
#[tokio::test]
async fn claude_agent_chats_on_platform_and_draws_with_tenant_key() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.set_openai_key(TENANT_OPENAI_KEY).await;
    let a = rig.agent("painter", CLAUDE).await;
    rig.connect_drive(&a).await;
    rig.enable(&a, true).await;
    rig.chat.push_response(tool_use_response(&[(
        "t1",
        IMAGE_TOOL_NAME,
        json!({"prompt": "a mug"}),
    )]));
    rig.chat.push_response(text_response("here it is"));
    rig.run(&a, "draw a mug").await;
    let reqs = rig.chat.requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs.iter().all(|r| r.model == PLATFORM),
        "chat on platform model"
    );
    let result = last_tool_result(&reqs[1]);
    assert!(!result.contains("\"is_error\":true"), "{result}");
    assert!(!result.contains(TENANT_OPENAI_KEY), "key in tool result");
    let img = rig.openai.image_requests();
    assert_eq!(img.len(), 1);
    assert_eq!(img[0].auth, format!("Bearer {TENANT_OPENAI_KEY}"));
    assert_eq!(
        rig.openai.requests().len(),
        1,
        "no chat call went to OpenAI"
    );
    let rows = rig.usage_rows().await;
    let image: Vec<_> = rows.iter().filter(|r| r.0 == "image_generation").collect();
    assert_eq!(image.len(), 1);
    assert_eq!(image[0].1, "tenant");
    assert_eq!(image[0].5, 0, "cost 0 with the tenant key");
    assert_eq!(image[0].4, IMAGE_MODEL);
}

/// Scenario 平台生圖 Key 不用於對話 + 沒有租戶 OpenAI Key 時生圖 + 平台生圖 metering.
#[tokio::test]
async fn gpt_agent_without_tenant_key_chats_on_platform_and_draws_with_platform_key() {
    let rig = Rig::new(RigOpts::default()).await;
    let a = rig.agent("gpt-painter", GPT).await;
    rig.connect_drive(&a).await;
    rig.enable(&a, true).await;
    rig.chat.push_response(tool_use_response(&[(
        "t1",
        IMAGE_TOOL_NAME,
        json!({"prompt": "a mug"}),
    )]));
    rig.chat.push_response(text_response("here it is"));
    let out = rig.run(&a, "draw a mug").await;
    let reqs = rig.chat.requests();
    assert_eq!(reqs.len(), 2, "chat went to the platform provider");
    assert!(reqs.iter().all(|r| r.model == PLATFORM));
    let all = rig.openai.requests();
    assert!(
        all.iter().all(|r| r.path.starts_with("/v1/images/")),
        "the platform image key was used for chat: {all:?}"
    );
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].auth, format!("Bearer {PLATFORM_IMAGE_KEY}"));

    let rows = rig.usage_rows().await;
    let chat_rows: Vec<_> = rows.iter().filter(|r| r.0 != "image_generation").collect();
    let image: Vec<_> = rows.iter().filter(|r| r.0 == "image_generation").collect();
    assert_eq!(image.len(), 1);
    assert_eq!(image[0].1, "platform");
    // 50*5 + 1000*8 + 4000*30 = 128_250 micro-USD
    assert_eq!(image[0].5, 128_250);
    assert_eq!((image[0].6, image[0].7), (1000, 4000));
    assert!(!chat_rows.is_empty());
    assert_eq!(image[0].3, chat_rows[0].3, "same run");
    assert_eq!(image[0].2, chat_rows[0].2, "same conversation");
    assert!(image[0].2.is_some());
    if let Some(conv) = out.conversation_id {
        assert_eq!(
            image[0].2.as_deref(),
            Some(conv.0.hyphenated().to_string().as_str())
        );
    }
    let chat_cost: i64 = chat_rows.iter().map(|r| r.5).sum();
    assert_eq!(
        rig.quota.state(rig.tenant).await.unwrap().spent_micros as i64,
        chat_cost + 128_250,
        "image cost counts toward the monthly quota"
    );
}

/// Scenario 生圖時租戶 Key 無效: no fallback to the platform image key.
#[tokio::test]
async fn revoked_tenant_key_does_not_fall_back_to_platform_image_key() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.set_openai_key("sk-proj-REVOKED-000000000000000000")
        .await;
    let a = rig.agent("painter", CLAUDE).await;
    rig.connect_drive(&a).await;
    rig.enable(&a, true).await;
    rig.chat.push_response(tool_use_response(&[(
        "t1",
        IMAGE_TOOL_NAME,
        json!({"prompt": "a mug"}),
    )]));
    rig.chat.push_response(tool_use_response(&[(
        "t2",
        IMAGE_TOOL_NAME,
        json!({"prompt": "a mug again"}),
    )]));
    rig.chat.push_response(text_response("sorry"));
    rig.run(&a, "draw").await;
    let img = rig.openai.image_requests();
    assert!(!img.is_empty());
    assert!(
        img.iter().all(|r| r.auth.contains("REVOKED")),
        "fell back to another key: {img:?}"
    );
    let info = rig
        .store
        .tenant(rig.tenant)
        .model_key(KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.status, agents_store::KeyStatus::Invalid);
    let reqs = rig.chat.requests();
    let result = last_tool_result(&reqs[1]);
    assert!(result.contains("\"is_error\":true"), "{result}");
    assert!(
        !result.contains("REVOKED-0000"),
        "key in tool result: {result}"
    );
}

/// Scenario 內容政策拒絕 (through the loop, task 6.4): the refusal is a tool
/// error the model sees, the run continues to a normal reply, and nothing
/// is saved to Drive.
#[tokio::test]
async fn content_policy_refusal_is_a_tool_error_and_the_run_continues() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.set_openai_key("sk-proj-MODERATED-00000000000000000")
        .await;
    let a = rig.agent("painter", CLAUDE).await;
    rig.connect_drive(&a).await;
    rig.enable(&a, true).await;
    rig.chat.push_response(tool_use_response(&[(
        "t1",
        IMAGE_TOOL_NAME,
        json!({"prompt": "something not allowed"}),
    )]));
    rig.chat
        .push_response(text_response("That request was refused; try another idea."));
    let out = rig.run(&a, "draw it").await;
    assert_eq!(
        rig.openai.image_requests().len(),
        1,
        "a content-policy refusal is not retried"
    );
    let reqs = rig.chat.requests();
    assert_eq!(
        reqs.len(),
        2,
        "the loop called the model again after the refusal"
    );
    let result = last_tool_result(&reqs[1]);
    assert!(result.contains("\"is_error\":true"), "{result}");
    assert!(result.contains("refused"), "{result}");
    assert!(
        !result.contains("MODERATED-0000"),
        "key in tool result: {result}"
    );
    assert!(
        matches!(
            &out.result,
            agents_agent_loop::RunResult::Reply { text, .. } if text.contains("refused")
        ),
        "run did not finish with the model's reply: {:?}",
        out.result
    );
}

/// Scenario 執行中額度用盡 (through the runner).
#[tokio::test]
async fn quota_reached_by_an_image_blocks_the_next_image_in_the_same_run() {
    // The first image (0.12825 USD) pushes the spend past 0.1 USD.
    let rig = Rig::new(RigOpts {
        quota: 100_000,
        ..Default::default()
    })
    .await;
    let a = rig.agent("painter", CLAUDE).await;
    rig.connect_drive(&a).await;
    rig.enable(&a, true).await;
    rig.chat.push_response(tool_use_response(&[(
        "t1",
        IMAGE_TOOL_NAME,
        json!({"prompt": "one"}),
    )]));
    rig.chat.push_response(tool_use_response(&[(
        "t2",
        IMAGE_TOOL_NAME,
        json!({"prompt": "two"}),
    )]));
    rig.chat.push_response(text_response("done"));
    rig.run(&a, "draw two").await;
    assert_eq!(
        rig.openai.image_requests().len(),
        1,
        "the second image must not reach the provider"
    );
    let reqs = rig.chat.requests();
    if reqs.len() >= 3 {
        let result = last_tool_result(&reqs[2]);
        assert!(result.contains("\"is_error\":true"), "{result}");
    }
}

// ================================================== startup checks

const MASTER_KEY_ENV: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

fn base_config(data: &str, extra: &str) -> String {
    format!(
        "data_dir = \"{data}\"\npublic_url = \"https://agents.example.com\"\n\
         [runtime_image]\nimage = \"x:1\"\n\
         [model_provider]\nkind = \"anthropic\"\nmodel = \"claude-sonnet-5\"\n\
         price.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\n\
         price.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n\
         {extra}"
    )
}

const IMG_PRICE: &str = "[image_generation.price]\ntext_input_per_mtok_micros = 5000000\n\
     image_input_per_mtok_micros = 8000000\nimage_output_per_mtok_micros = 30000000\n";

fn run_daemon(extra: &str, envs: &[(&str, &str)]) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, base_config(&data.display().to_string(), extra)).unwrap();
    let log = dir.path().join("out.log");
    let f = std::fs::File::create(&log).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(&path).arg("run");
    for k in [
        "AGENTS_CONFIG",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        PLATFORM_IMAGE_KEY_ENV,
        "AWS_BEARER_TOKEN_BEDROCK",
        "DISCORD_CLIENT_SECRET",
        "GOOGLE_CLIENT_SECRET",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("AGENTS_MASTER_KEY", MASTER_KEY_ENV)
        .env(
            "AGENTS_LINK_SIGNING_KEY",
            "fake-link-signing-key-0123456789",
        )
        .env("ANTHROPIC_API_KEY", "sk-ant-test-FAKE-0123456789abcdef")
        .env("NO_COLOR", "1")
        .env("DOCKER_HOST", "unix:///nonexistent/img-docker.sock");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdout(Stdio::from(f.try_clone().unwrap()))
        .stderr(Stdio::from(f))
        .spawn()
        .unwrap();
    let start = Instant::now();
    let ok = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st.success();
        }
        if start.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            let _ = child.wait();
            break true;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    (ok, std::fs::read_to_string(&log).unwrap_or_default())
}

/// Scenario 設定了平台生圖但缺少 Key (OPENAI_API_KEY does not count).
#[test]
fn platform_image_without_key_refuses_to_start() {
    let (ok, out) = run_daemon(
        &format!("[image_generation]\nplatform = true\n{IMG_PRICE}"),
        &[("OPENAI_API_KEY", "sk-FAKE-general-openai-key-0000")],
    );
    assert!(!ok, "must refuse to start: {out}");
    assert!(out.contains(PLATFORM_IMAGE_KEY_ENV), "names the key: {out}");
}

/// Scenario 啟用平台生圖但缺少單價.
#[test]
fn platform_image_without_price_refuses_to_start() {
    let (ok, out) = run_daemon(
        "[image_generation]\nplatform = true\n",
        &[(PLATFORM_IMAGE_KEY_ENV, "sk-FAKE-image-key-000000000000")],
    );
    assert!(!ok, "must refuse to start: {out}");
    assert!(
        out.to_lowercase().contains("price"),
        "names the price: {out}"
    );
    assert!(
        !out.contains("sk-FAKE-image-key-000000000000"),
        "key printed in logs: {out}"
    );
}

#[test]
fn platform_key_lookup_reads_only_the_image_env_var() {
    let cfg = Config::parse(&base_config(
        "/var/lib/agents",
        &format!("[image_generation]\nplatform = true\n{IMG_PRICE}"),
    ))
    .unwrap();
    let err = agentsd::app::image_platform_key_with(&cfg, |name| {
        (name == "OPENAI_API_KEY").then(|| "sk-general".to_owned())
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains(PLATFORM_IMAGE_KEY_ENV), "{err}");
    let key = agentsd::app::image_platform_key_with(&cfg, |name| {
        (name == PLATFORM_IMAGE_KEY_ENV).then(|| "sk-image".to_owned())
    })
    .unwrap();
    assert_eq!(key.as_deref(), Some("sk-image"));
    // platform = false: no key needed, none read.
    let cfg = Config::parse(&base_config("/var/lib/agents", "[image_generation]\n")).unwrap();
    assert_eq!(
        agentsd::app::image_platform_key_with(&cfg, |_| Some("x".into())).unwrap(),
        None
    );
}

#[test]
fn config_rejects_platform_image_without_price() {
    let err = Config::parse(&base_config(
        "/var/lib/agents",
        "[image_generation]\nplatform = true\n",
    ))
    .unwrap_err();
    assert!(err.contains("price"), "{err}");
}

/// The platform image key is never written in the config file.
#[test]
fn config_has_no_place_for_the_image_key() {
    let err = Config::parse(&base_config(
        "/var/lib/agents",
        &format!("[image_generation]\nplatform = true\napi_key = \"sk-x\"\n{IMG_PRICE}"),
    ));
    assert!(err.is_err(), "an api_key field must be rejected");
}
