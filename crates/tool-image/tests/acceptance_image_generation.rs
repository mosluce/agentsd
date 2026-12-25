//! Blind acceptance tests for the `generate_image` tool (image-generation).
//!
//! Derived only from openspec/changes/image-generation/specs (image-generation,
//! tenant-model-credentials, usage-metering, model-provider) and the public
//! interfaces of `agents_tool_image`, `agents_connector_gdrive` and
//! `agents_store`. OpenAI and Google are local axum fakes; keys are fake.
//! Tests that need a real filesystem in the sandbox (input images,
//! symlinks) run in Docker behind the `skip_without_docker` gate.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::Duration;

use agents_connector_gdrive::{CONNECTOR_ID, Gdrive, GdriveSettings, GoogleEndpoints};
use agents_core::config::ImagePrices;
use agents_core::sandbox::{ExecRequest, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{LazySandbox, Tool, ToolCategory, ToolContext, ToolOutput};
use agents_core::{AgentSpec, RunId};
use agents_store::testing::{TestTenantExt, register_test_agents};
use agents_store::{
    DriveFileSource, KeyProvider, KeyStatus, MasterKey, NewModelKey, SecretString, Store,
};
use agents_tenancy::quota::QuotaTracker;
use agents_tool_image::{ImageGeneration, ImageGenerationDeps, ImageSettings};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use url::Url;

const PLATFORM_KEY: &str = "sk-PLATFORM-IMAGE-KEY-0123456789abcdefXYZ";
const TENANT_KEY: &str = "sk-proj-TENANT-OPENAI-KEY-9876543210zyxwvQ";
const MODEL: &str = "gpt-image-2.6";
const CLIENT_SECRET: &str = "SECRET-CLIENT";
const REFRESH: &str = "1//REFRESH-acc";
const PROMPT: &str = "white-background coffee mug product photo ZQX-UNIQUE-PROMPT";

/// 1x1 PNG.
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn png_bytes() -> Vec<u8> {
    STANDARD.decode(PNG_B64).unwrap()
}

fn master_key() -> MasterKey {
    MasterKey::from_base64(&STANDARD.encode([7u8; 32])).unwrap()
}

/// Spec example prices (USD per MTok): text in 5, image in 8, image out 30.
fn prices() -> ImagePrices {
    ImagePrices {
        text_input_per_mtok_micros: 5_000_000,
        text_cached_input_per_mtok_micros: 0,
        image_input_per_mtok_micros: 8_000_000,
        image_cached_input_per_mtok_micros: 0,
        image_output_per_mtok_micros: 30_000_000,
    }
}

// ------------------------------------------------------------ OpenAI fake

#[derive(Clone, Debug)]
struct OaResponse {
    status: u16,
    body: String,
    delay: Option<Duration>,
}

impl OaResponse {
    fn ok(text: u64, image: u64, output: u64) -> Self {
        Self {
            status: 200,
            body: json!({
                "created": 1_700_000_000,
                "data": [{"b64_json": PNG_B64}],
                "usage": {
                    "input_tokens": text + image,
                    "input_tokens_details": {"text_tokens": text, "image_tokens": image},
                    "output_tokens": output,
                    "total_tokens": text + image + output
                }
            })
            .to_string(),
            delay: None,
        }
    }

    fn error(status: u16, code: &str, typ: &str, message: &str) -> Self {
        Self {
            status,
            body: json!({"error": {"message": message, "type": typ, "param": null, "code": code}})
                .to_string(),
            delay: None,
        }
    }
}

#[derive(Clone, Debug)]
struct OaRequest {
    path: String,
    auth: String,
    content_type: String,
    body: Vec<u8>,
}

#[derive(Default)]
struct OaInner {
    script: Mutex<VecDeque<OaResponse>>,
    requests: Mutex<Vec<OaRequest>>,
    /// Response used when the script is empty.
    fallback: Mutex<Option<OaResponse>>,
}

#[derive(Clone)]
struct OpenAiFake {
    base: String,
    inner: Arc<OaInner>,
}

impl OpenAiFake {
    async fn start() -> Self {
        let inner = Arc::new(OaInner::default());
        let app = Router::new().fallback(oa_handle).with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base: format!("http://{addr}"),
            inner,
        }
    }

    fn push(&self, r: OaResponse) {
        self.inner.script.lock().unwrap().push_back(r);
    }

    fn always(&self, r: OaResponse) {
        *self.inner.fallback.lock().unwrap() = Some(r);
    }

    fn requests(&self) -> Vec<OaRequest> {
        self.inner.requests.lock().unwrap().clone()
    }
}

async fn oa_handle(
    State(inner): State<Arc<OaInner>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let h = |n: header::HeaderName| {
        headers
            .get(n)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    inner.requests.lock().unwrap().push(OaRequest {
        path: uri.path().to_owned(),
        auth: h(header::AUTHORIZATION),
        content_type: h(header::CONTENT_TYPE),
        body: body.to_vec(),
    });
    let next = inner.script.lock().unwrap().pop_front();
    let r = next
        .or_else(|| inner.fallback.lock().unwrap().clone())
        .unwrap_or_else(|| OaResponse::error(500, "server_error", "server_error", "no script"));
    if let Some(d) = r.delay {
        tokio::time::sleep(d).await;
    }
    Response::builder()
        .status(StatusCode::from_u16(r.status).unwrap())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r.body))
        .unwrap()
}

// ------------------------------------------------------------ Google fake

const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

#[derive(Debug, Clone)]
struct GFile {
    name: String,
    mime: String,
    parent: Option<String>,
    content: Vec<u8>,
}

#[derive(Default)]
struct GState {
    files: HashMap<String, GFile>,
    access: HashMap<String, String>,
    issued: u64,
    created: u64,
    upload_fails: bool,
    drive_requests: usize,
    uploads: usize,
}

#[derive(Clone, Default)]
struct GoogleFake(Arc<Mutex<GState>>);

impl GoogleFake {
    fn state(&self) -> MutexGuard<'_, GState> {
        self.0.lock().unwrap()
    }

    fn add_folder(&self, id: &str, name: &str, parent: Option<&str>) {
        self.state().files.insert(
            id.into(),
            GFile {
                name: name.into(),
                mime: FOLDER_MIME.into(),
                parent: parent.map(Into::into),
                content: vec![],
            },
        );
    }

    /// Non-trashed children of `parent` (`None` = root) named `name`.
    fn children_named(&self, parent: Option<&str>, name: &str) -> Vec<(String, GFile)> {
        self.state()
            .files
            .iter()
            .filter(|(_, f)| f.parent.as_deref() == parent && f.name == name)
            .map(|(id, f)| (id.clone(), f.clone()))
            .collect()
    }

    fn files_with_mime(&self, mime: &str) -> Vec<(String, GFile)> {
        self.state()
            .files
            .iter()
            .filter(|(_, f)| f.mime == mime)
            .map(|(id, f)| (id.clone(), f.clone()))
            .collect()
    }
}

fn gjson(status: StatusCode, v: Value) -> Response {
    (status, axum::Json(v)).into_response()
}

fn gerr(status: StatusCode, msg: &str) -> Response {
    gjson(
        status,
        json!({"error": {"code": status.as_u16(), "message": msg}}),
    )
}

fn parse_child_query(q: &str) -> Option<(String, String, String)> {
    let mut lits = Vec::new();
    let mut chars = q.chars();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut lit = String::new();
        loop {
            match chars.next()? {
                '\\' => lit.push(chars.next()?),
                '\'' => break,
                c => lit.push(c),
            }
        }
        lits.push(lit);
    }
    if lits.len() != 3 || !q.contains("in parents") {
        return None;
    }
    Some((lits[0].clone(), lits[1].clone(), lits[2].clone()))
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

async fn g_handle(
    State(g): State<GoogleFake>,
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
    let query: HashMap<String, String> =
        url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .into_owned()
            .collect();
    let mut s = g.state();
    if path == "token" && method == Method::POST {
        let form: HashMap<String, String> =
            url::form_urlencoded::parse(&body).into_owned().collect();
        if form.get("grant_type").map(String::as_str) != Some("refresh_token")
            || form.get("refresh_token").map(String::as_str) != Some(REFRESH)
        {
            return gjson(StatusCode::BAD_REQUEST, json!({"error": "invalid_grant"}));
        }
        if form.get("client_secret").map(String::as_str) != Some(CLIENT_SECRET) {
            return gjson(StatusCode::UNAUTHORIZED, json!({"error": "invalid_client"}));
        }
        s.issued += 1;
        let access = format!("ya29.ACCESS-{}", s.issued);
        s.access.insert(access.clone(), REFRESH.into());
        return gjson(
            StatusCode::OK,
            json!({"access_token": access, "expires_in": 3600, "token_type": "Bearer",
                   "scope": "https://www.googleapis.com/auth/drive.file"}),
        );
    }
    s.drive_requests += 1;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|a| a.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_owned();
    if !s.access.contains_key(&bearer) {
        return gerr(StatusCode::UNAUTHORIZED, "Invalid Credentials");
    }
    let segs: Vec<&str> = path.split('/').collect();
    match (method, segs.as_slice()) {
        (Method::GET, ["drive", "v3", "files"]) => {
            let Some((parent, name, mime)) = query.get("q").and_then(|q| parse_child_query(q))
            else {
                return gerr(StatusCode::BAD_REQUEST, "Invalid Value");
            };
            let parent = (parent != "root").then_some(parent);
            let files: Vec<Value> = s
                .files
                .iter()
                .filter(|(_, f)| f.parent == parent && f.name == name && f.mime == mime)
                .map(|(id, f)| json!({"id": id, "name": f.name, "mimeType": f.mime}))
                .collect();
            gjson(StatusCode::OK, json!({"files": files}))
        }
        (Method::POST, ["drive", "v3", "files"]) => {
            let Ok(meta) = serde_json::from_slice::<Value>(&body) else {
                return gerr(StatusCode::BAD_REQUEST, "bad metadata");
            };
            s.created += 1;
            let id = format!("folder-new-{}", s.created);
            let f = GFile {
                name: meta["name"].as_str().unwrap_or_default().into(),
                mime: meta["mimeType"].as_str().unwrap_or_default().into(),
                parent: meta["parents"][0].as_str().map(Into::into),
                content: vec![],
            };
            let out = json!({"id": id, "name": f.name, "mimeType": f.mime});
            s.files.insert(id, f);
            gjson(StatusCode::OK, out)
        }
        (Method::GET, ["drive", "v3", "files", id]) => match s.files.get(*id) {
            None => gerr(StatusCode::NOT_FOUND, "File not found"),
            Some(f) => gjson(
                StatusCode::OK,
                json!({"id": id, "name": f.name, "mimeType": f.mime}),
            ),
        },
        (Method::POST, ["upload", "drive", "v3", "files"]) => {
            s.uploads += 1;
            if s.upload_fails {
                return gerr(StatusCode::INTERNAL_SERVER_ERROR, "Backend Error");
            }
            // Metadata = the first JSON object in the multipart body.
            let start = find_sub(&body, b"{").unwrap_or(0);
            let end = find_sub(&body[start..], b"}\r\n").map_or(body.len(), |e| start + e + 1);
            let meta: Value = serde_json::from_slice(&body[start..end]).unwrap_or(json!({}));
            s.created += 1;
            let id = format!("created-{}", s.created);
            let f = GFile {
                name: meta["name"].as_str().unwrap_or_default().into(),
                mime: meta["mimeType"].as_str().unwrap_or("image/png").into(),
                parent: meta["parents"][0].as_str().map(Into::into),
                content: body.to_vec(),
            };
            let out = json!({"id": id, "name": f.name, "mimeType": f.mime});
            s.files.insert(id, f);
            gjson(StatusCode::OK, out)
        }
        _ => gerr(StatusCode::NOT_FOUND, "no such endpoint"),
    }
}

async fn start_google() -> (GoogleFake, Url) {
    let g = GoogleFake::default();
    let app = Router::new().fallback(g_handle).with_state(g.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (g, Url::parse(&format!("http://{addr}/g/")).unwrap())
}

fn gdrive_settings(url: &Url) -> GdriveSettings {
    GdriveSettings {
        public_url: Url::parse("https://agents.example.com").unwrap(),
        client_id: "client-123.apps.googleusercontent.com".into(),
        client_secret: SecretString::new(CLIENT_SECRET),
        api_key: "browser-api-key".into(),
        project_number: "987654321".into(),
        link_signing_key: SecretString::new("link-key"),
        master_key: master_key(),
        endpoints: GoogleEndpoints::under(url),
        link_ttl: GdriveSettings::DEFAULT_LINK_TTL,
        max_file_bytes: GdriveSettings::DEFAULT_MAX_FILE_BYTES,
        max_read_chars: agents_connector_gdrive::GdriveSettings::DEFAULT_MAX_READ_CHARS,
        http_timeout: Duration::from_secs(10),
    }
}

// ------------------------------------------------------------------ rig

struct RigOpts {
    platform: bool,
    tenant_key: bool,
    drive_connected: bool,
    quota_micros: u64,
    timeout: Duration,
}

impl Default for RigOpts {
    fn default() -> Self {
        Self {
            platform: true,
            tenant_key: false,
            drive_connected: true,
            quota_micros: 1_000_000_000,
            timeout: Duration::from_secs(60),
        }
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    db_path: PathBuf,
    store: Store,
    openai: OpenAiFake,
    google: GoogleFake,
    generation: ImageGeneration,
    quota: Arc<QuotaTracker>,
    spec: AgentSpec,
    conversation: uuid::Uuid,
}

const AGENT: &str = "img-agent";
const AGENT_NAME: &str = "Marketing Helper";

impl Rig {
    async fn new(o: RigOpts) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("agents.db");
        let store = Store::open(&db_path).await.unwrap();
        let mut spec = agent_spec(AGENT);
        spec.name = AGENT_NAME.into();
        spec.connectors = vec![CONNECTOR_ID.to_owned()];
        register_test_agents(&store, std::slice::from_ref(&spec))
            .await
            .unwrap();
        store
            .tenant(spec.tenant_id)
            .set_image_generation_enabled(spec.key, true)
            .await
            .unwrap();
        if o.tenant_key {
            store
                .tenant(spec.tenant_id)
                .set_model_key(
                    &master_key(),
                    &NewModelKey {
                        provider: KeyProvider::OpenAi,
                        key: SecretString::new(TENANT_KEY),
                        created_by: "discord-user-1".into(),
                    },
                )
                .await
                .unwrap();
        }
        let (google, gurl) = start_google().await;
        let agent_store = store.tenant(spec.tenant_id).agent(spec.key).await.unwrap();
        if o.drive_connected {
            agent_store
                .save_drive_credential(
                    &master_key(),
                    &SecretString::new(REFRESH),
                    &["https://www.googleapis.com/auth/drive.file".to_owned()],
                )
                .await
                .unwrap();
        }
        let gdrive = Gdrive::new(gdrive_settings(&gurl), store.clone()).unwrap();
        let openai = OpenAiFake::start().await;
        let quota = Arc::new(QuotaTracker::new(store.clone(), o.quota_micros));
        let generation = ImageGeneration::new(ImageGenerationDeps {
            settings: ImageSettings {
                model: MODEL.into(),
                timeout: o.timeout,
                max_input_images: 4,
                max_input_image_bytes: 5 * 1024 * 1024,
                platform_prices: o.platform.then(prices),
                openai_base_url: Some(openai.base.clone()),
            },
            platform_key: o.platform.then(|| PLATFORM_KEY.to_owned()),
            gdrive: gdrive.connector(),
            store: store.clone(),
            master_key: master_key(),
            quota: quota.clone(),
            http: reqwest::Client::new(),
        });
        let conv = store
            .create_conversation(&spec.id, "discord", "chan-1")
            .await
            .unwrap();
        Self {
            _dir: dir,
            db_path,
            store,
            openai,
            google,
            generation,
            quota,
            spec,
            conversation: conv.id.0,
        }
    }

    async fn tool(&self) -> Arc<dyn Tool> {
        self.generation
            .tool_for(&self.spec)
            .await
            .expect("a credential is available, so a tool is provided")
    }

    async fn call_with(&self, sandbox: &LazySandbox, run_id: RunId, input: Value) -> ToolOutput {
        let tool = self.tool().await;
        let ctx = ToolContext {
            agent: &self.spec,
            run_id,
            conversation_id: Some(self.conversation),
            sandbox,
            max_result_bytes: 64 * 1024,
        };
        tool.call(&ctx, input)
            .await
            .expect("tool errors are tool results, not fatal")
    }

    /// Calls the tool with a fake sandbox (no input images).
    async fn call(&self, input: Value) -> (ToolOutput, RunId) {
        let run_id = RunId::new();
        let sandbox = LazySandbox::new(
            Arc::new(FakeToolSandbox::new()),
            self.spec.clone(),
            run_id,
            Duration::from_secs(30),
        );
        (self.call_with(&sandbox, run_id, input).await, run_id)
    }

    async fn usage_rows(&self) -> Vec<UsageRow> {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", self.db_path.display()))
            .await
            .unwrap();
        let rows = sqlx::query_as::<_, UsageRow>(
            "SELECT agent_key, conversation_id, run_id, provider, model, input_tokens,
                    output_tokens, cache_creation_tokens, cache_read_tokens, cost_micros,
                    credential_source, call_kind, image_input_tokens, image_output_tokens
             FROM model_usage ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        rows
    }

    fn db_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let p = PathBuf::from(format!("{}{suffix}", self.db_path.display()));
            if let Ok(b) = std::fs::read(&p) {
                out.extend(b);
            }
        }
        out
    }
}

#[derive(Debug, sqlx::FromRow)]
#[allow(dead_code)]
struct UsageRow {
    agent_key: String,
    conversation_id: Option<String>,
    run_id: String,
    provider: String,
    model: String,
    input_tokens: i64,
    output_tokens: i64,
    cache_creation_tokens: i64,
    cache_read_tokens: i64,
    cost_micros: i64,
    credential_source: String,
    call_kind: String,
    image_input_tokens: i64,
    image_output_tokens: i64,
}

fn assert_no_secret(text: &str) {
    for secret in [
        PLATFORM_KEY,
        TENANT_KEY,
        "PLATFORM-IMAGE-KEY",
        "TENANT-OPENAI-KEY",
    ] {
        assert!(
            !text.contains(secret),
            "credential leaked into tool output: {text}"
        );
    }
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

// ================================================================ tests

#[tokio::test]
async fn tool_identity_is_generate_image_in_images_category() {
    let rig = Rig::new(RigOpts::default()).await;
    let tool = rig.tool().await;
    assert_eq!(tool.name(), "generate_image");
    assert_eq!(tool.definition()["name"], "generate_image");
    assert_eq!(tool.category(), ToolCategory::Images);
    let schema = tool.definition()["input_schema"].to_string();
    assert!(schema.contains("prompt"), "schema: {schema}");
    assert!(schema.contains("input_images"), "schema: {schema}");
}

/// Scenario 依文字生圖 + 未指定位置.
#[tokio::test]
async fn text_to_image_saves_into_images_folder_at_root() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.openai.push(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": PROMPT})).await;
    assert!(!out.is_error, "{}", out.content);

    let reqs = rig.openai.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1/images/generations");
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["prompt"], PROMPT);

    // An `images` folder at the root, created by the agent.
    let folders = rig.google.children_named(None, "images");
    assert_eq!(folders.len(), 1, "one images folder at the root");
    assert_eq!(folders[0].1.mime, FOLDER_MIME);
    let pngs = rig.google.files_with_mime("image/png");
    assert_eq!(pngs.len(), 1, "one image uploaded");
    let (file_id, file) = &pngs[0];
    assert_eq!(file.parent.as_deref(), Some(folders[0].0.as_str()));
    assert!(
        find_sub(&file.content, &png_bytes()).is_some(),
        "uploaded content is the generated PNG"
    );

    // Result: link, file id and workspace path.
    assert!(out.content.contains(file_id.as_str()), "{}", out.content);
    assert!(
        out.content
            .contains(&format!("https://drive.google.com/file/d/{file_id}/view")),
        "{}",
        out.content
    );
    assert!(out.content.contains("/workspace/"), "{}", out.content);

    // Added to the allow-list as created by the agent.
    let agent = rig
        .store
        .tenant(rig.spec.tenant_id)
        .agent(rig.spec.key)
        .await
        .unwrap();
    let files = agent.list_drive_files().await.unwrap();
    let entry = files
        .iter()
        .find(|f| &f.file_id == file_id)
        .expect("image in the allow-list");
    assert_eq!(entry.source, DriveFileSource::Created);
}

#[tokio::test]
async fn second_image_reuses_existing_images_folder() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.openai.always(OaResponse::ok(50, 0, 4000));
    let (a, _) = rig.call(json!({"prompt": "one"})).await;
    let (b, _) = rig.call(json!({"prompt": "two"})).await;
    assert!(!a.is_error && !b.is_error, "{} / {}", a.content, b.content);
    assert_eq!(rig.google.children_named(None, "images").len(), 1);
    assert_eq!(rig.google.files_with_mime("image/png").len(), 2);
}

/// Scenario 不支援的尺寸 (and quality).
#[tokio::test]
async fn unsupported_size_or_quality_is_rejected_without_provider_call() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.openai.always(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": "x", "size": "999x333"})).await;
    assert!(out.is_error, "{}", out.content);
    for s in agents_tool_image::SUPPORTED_SIZES {
        assert!(out.content.contains(s), "lists size {s}: {}", out.content);
    }
    let (out, _) = rig.call(json!({"prompt": "x", "quality": "ultra"})).await;
    assert!(out.is_error, "{}", out.content);
    for q in agents_tool_image::SUPPORTED_QUALITIES {
        assert!(
            out.content.contains(q),
            "lists quality {q}: {}",
            out.content
        );
    }
    assert!(rig.openai.requests().is_empty(), "no provider request");
    assert!(rig.usage_rows().await.is_empty());
}

#[tokio::test]
async fn supported_size_and_quality_are_sent() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.openai.push(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig
        .call(json!({"prompt": "x", "size": "1536x1024", "quality": "high"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let body: Value = serde_json::from_slice(&rig.openai.requests()[0].body).unwrap();
    assert_eq!(body["size"], "1536x1024");
    assert_eq!(body["quality"], "high");
}

/// Scenario 指定的資料夾不可存取.
#[tokio::test]
async fn folder_outside_allow_list_fails_before_provider() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.google.add_folder("not-allowed-folder", "Secret", None);
    rig.openai.always(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig
        .call(json!({"prompt": "x", "folder_id": "not-allowed-folder"}))
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(rig.openai.requests().is_empty(), "no provider request");
    assert!(rig.usage_rows().await.is_empty());
}

/// Same placement rules as Drive create: folder in the allow-list plus a
/// relative sub-path.
#[tokio::test]
async fn allowed_folder_with_relative_path_is_used() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.google.add_folder("allowed-folder", "Campaign", None);
    rig.store
        .tenant(rig.spec.tenant_id)
        .agent(rig.spec.key)
        .await
        .unwrap()
        .add_drive_file(
            "allowed-folder",
            "Campaign",
            FOLDER_MIME,
            DriveFileSource::Picked,
        )
        .await
        .unwrap();
    rig.openai.push(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig
        .call(json!({"prompt": "x", "folder_id": "allowed-folder", "folder_path": "2026/autumn"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let y = rig.google.children_named(Some("allowed-folder"), "2026");
    assert_eq!(y.len(), 1, "sub-folder 2026 created");
    let a = rig.google.children_named(Some(y[0].0.as_str()), "autumn");
    assert_eq!(a.len(), 1, "sub-folder autumn created");
    let pngs = rig.google.files_with_mime("image/png");
    assert_eq!(pngs.len(), 1);
    assert_eq!(pngs[0].1.parent.as_deref(), Some(a[0].0.as_str()));
    assert!(rig.google.children_named(None, "images").is_empty());
}

/// Scenario 上傳 Drive 失敗.
#[tokio::test]
async fn drive_upload_failure_returns_workspace_path_and_still_meters() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.google.state().upload_fails = true;
    rig.openai.push(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.contains("/workspace/"), "{}", out.content);
    assert_eq!(rig.openai.requests().len(), 1);
    let rows = rig.usage_rows().await;
    assert_eq!(rows.len(), 1, "usage recorded although the upload failed");
    assert_eq!(rows[0].call_kind, "image_generation");
}

/// Scenario 未授權 Drive 時要求生圖.
#[tokio::test]
async fn drive_not_connected_returns_console_hint_without_provider_call() {
    let rig = Rig::new(RigOpts {
        drive_connected: false,
        ..Default::default()
    })
    .await;
    rig.openai.always(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": "birthday card"})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains(&format!("{AGENT_NAME} Google")),
        "tells to search '<agent name> Google ...' in the console: {}",
        out.content
    );
    assert!(out.content.contains("Drive"), "{}", out.content);
    assert!(
        !out.content.contains("http://") && !out.content.contains("https://"),
        "no URL: {}",
        out.content
    );
    assert!(
        !out.content.contains("/drive") && !out.content.contains("/connect"),
        "no slash command: {}",
        out.content
    );
    assert!(rig.openai.requests().is_empty(), "provider not called");
    assert!(rig.usage_rows().await.is_empty(), "no usage row");
}

/// Same, for an agent that does not even have the Drive connector enabled.
#[tokio::test]
async fn agent_without_drive_connector_gets_the_same_hint() {
    let mut rig = Rig::new(RigOpts {
        drive_connected: false,
        ..Default::default()
    })
    .await;
    rig.spec.connectors.clear();
    rig.openai.always(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": "birthday card"})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains(&format!("{AGENT_NAME} Google")),
        "{}",
        out.content
    );
    assert!(!out.content.contains("https://"), "{}", out.content);
    assert!(rig.openai.requests().is_empty());
    assert!(rig.usage_rows().await.is_empty());
}

/// Scenario 內容政策拒絕.
#[tokio::test]
async fn content_policy_refusal_is_a_tool_error_and_run_continues() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.openai.push(OaResponse::error(
        400,
        "moderation_blocked",
        "image_generation_user_error",
        "Your request was rejected as a result of our safety system.",
    ));
    rig.openai.push(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error, "{}", out.content);
    let l = lower(&out.content);
    assert!(
        l.contains("refus") || l.contains("reject") || out.content.contains("拒絕"),
        "says the request was refused: {}",
        out.content
    );
    assert_eq!(rig.openai.requests().len(), 1, "a refusal is not retried");
    assert!(rig.google.files_with_mime("image/png").is_empty());
    // The run goes on: the agent can retry with another prompt.
    let (out, _) = rig.call(json!({"prompt": "y"})).await;
    assert!(!out.is_error, "{}", out.content);
}

/// Scenario 服務過載.
#[tokio::test]
async fn overload_until_retries_exhausted_is_temporarily_unavailable() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.openai.always(OaResponse::error(
        503,
        "server_overloaded",
        "server_error",
        "The server is overloaded",
    ));
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(rig.openai.requests().len() > 1, "transient errors retried");
    let l = lower(&out.content);
    assert!(
        l.contains("temporar") || l.contains("unavailable") || out.content.contains("暫時"),
        "temporarily unavailable: {}",
        out.content
    );
    assert!(rig.google.files_with_mime("image/png").is_empty());
    assert_eq!(rig.google.state().uploads, 0, "nothing saved to Drive");
}

/// 單次生圖 MUST 有時間上限.
#[tokio::test]
async fn slow_provider_times_out() {
    let rig = Rig::new(RigOpts {
        timeout: Duration::from_secs(2),
        ..Default::default()
    })
    .await;
    let mut slow = OaResponse::ok(50, 0, 4000);
    slow.delay = Some(Duration::from_secs(20));
    rig.openai.always(slow);
    let started = std::time::Instant::now();
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(started.elapsed() < Duration::from_secs(15), "bounded");
    assert!(out.is_error, "{}", out.content);
    let l = lower(&out.content);
    assert!(
        l.contains("time") || out.content.contains("逾時") || out.content.contains("超時"),
        "{}",
        out.content
    );
}

// ------------------------------------------------- credentials & metering

/// Scenario 沒有租戶 OpenAI Key 時生圖 + usage 平台生圖.
#[tokio::test]
async fn platform_key_used_without_tenant_key_and_metered_with_cost() {
    let rig = Rig::new(RigOpts::default()).await;
    // Edit-like usage numbers of the spec: text 50, image 1000, output 4000.
    rig.openai.push(OaResponse::ok(50, 1000, 4000));
    let (out, run_id) = rig.call(json!({"prompt": PROMPT})).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.openai.requests()[0].auth,
        format!("Bearer {PLATFORM_KEY}")
    );
    let rows = rig.usage_rows().await;
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(r.call_kind, "image_generation");
    assert_eq!(r.provider, "openai");
    assert_eq!(r.model, MODEL);
    assert_eq!(r.credential_source, "platform");
    assert_eq!(r.agent_key, rig.spec.key.to_string());
    assert_eq!(r.run_id, run_id.0.hyphenated().to_string());
    assert_eq!(
        r.conversation_id.as_deref(),
        Some(rig.conversation.hyphenated().to_string().as_str())
    );
    assert_eq!(r.input_tokens, 50, "text input");
    assert_eq!(r.image_input_tokens, 1000);
    assert_eq!(r.image_output_tokens, 4000);
    assert_eq!(r.output_tokens, 4000);
    assert_eq!(r.cache_creation_tokens, 0);
    assert_eq!(r.cache_read_tokens, 0);
    // 50*5 + 1000*8 + 4000*30 = 128_250 micro-USD
    assert_eq!(r.cost_micros, 128_250);
    // Counted toward the tenant's monthly spend.
    let st = rig.quota.state(rig.spec.tenant_id).await.unwrap();
    assert_eq!(st.spent_micros, 128_250);
}

/// usage-metering: 紀錄 MUST NOT 包含圖片內容或描述文字.
#[tokio::test]
async fn usage_rows_contain_no_prompt_or_image() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.openai.push(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": PROMPT})).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(rig.usage_rows().await.len(), 1);
    let db = rig.db_bytes();
    assert!(
        find_sub(&db, b"ZQX-UNIQUE-PROMPT").is_none(),
        "prompt stored in the database"
    );
    assert!(
        find_sub(&db, &png_bytes()[..16]).is_none() && find_sub(&db, PNG_B64.as_bytes()).is_none(),
        "image stored in the database"
    );
}

/// Scenario 計算生圖成本 (0.1285 USD).
#[test]
fn image_cost_example_is_0_1285_usd() {
    let usage = agents_model::ImageUsage {
        text_input_tokens: 100,
        image_input_tokens: 1000,
        output_tokens: 4000,
        ..Default::default()
    };
    assert_eq!(
        agents_tool_image::image_cost_micros(&usage, &prices()),
        128_500
    );
}

#[test]
fn image_usage_record_mapping_with_and_without_prices() {
    let spec = agent_spec(AGENT);
    let run = RunId::new();
    let usage = agents_model::ImageUsage {
        text_input_tokens: 100,
        image_input_tokens: 1000,
        output_tokens: 4000,
        ..Default::default()
    };
    let (rec, img) =
        agents_tool_image::image_usage_record(&usage, spec.key, None, run, MODEL, Some(&prices()));
    assert_eq!(rec.provider, "openai");
    assert_eq!(rec.model, MODEL);
    assert_eq!(rec.input_tokens, 100);
    assert_eq!(rec.output_tokens, 4000);
    assert_eq!(rec.cost_micros, 128_500);
    assert_eq!(img.image_input_tokens, 1000);
    assert_eq!(img.image_output_tokens, 4000);
    let (rec, _) = agents_tool_image::image_usage_record(&usage, spec.key, None, run, MODEL, None);
    assert_eq!(rec.cost_micros, 0, "tenant key: cost 0");
}

/// Scenario Claude Agent 以租戶 OpenAI Key 生圖 + 以租戶 Key 生圖.
#[tokio::test]
async fn tenant_key_preferred_and_metered_at_zero_cost() {
    let rig = Rig::new(RigOpts {
        tenant_key: true,
        ..Default::default()
    })
    .await;
    rig.openai.push(OaResponse::ok(50, 1000, 4000));
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.openai.requests()[0].auth,
        format!("Bearer {TENANT_KEY}")
    );
    let rows = rig.usage_rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].call_kind, "image_generation");
    assert_eq!(rows[0].credential_source, "tenant");
    assert_eq!(rows[0].cost_micros, 0);
    assert_eq!(rows[0].image_output_tokens, 4000);
    let st = rig.quota.state(rig.spec.tenant_id).await.unwrap();
    assert_eq!(st.spent_micros, 0, "tenant key spend not counted");
}

/// Tenant key works even when the platform image key is not configured.
#[tokio::test]
async fn tenant_key_only_offers_tool() {
    let rig = Rig::new(RigOpts {
        platform: false,
        tenant_key: true,
        ..Default::default()
    })
    .await;
    assert!(!rig.generation.platform_key_enabled());
    rig.openai.push(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.openai.requests()[0].auth,
        format!("Bearer {TENANT_KEY}")
    );
}

/// Neither credential: no tool.
#[tokio::test]
async fn no_credential_no_tool() {
    let rig = Rig::new(RigOpts {
        platform: false,
        tenant_key: false,
        ..Default::default()
    })
    .await;
    assert!(!rig.generation.platform_key_enabled());
    assert!(rig.generation.tool_for(&rig.spec).await.is_none());
}

/// Scenario 生圖時租戶 Key 無效.
#[tokio::test]
async fn revoked_tenant_key_is_reported_and_not_replaced_by_platform_key() {
    let rig = Rig::new(RigOpts {
        tenant_key: true,
        ..Default::default()
    })
    .await;
    rig.openai.always(OaResponse::error(
        401,
        "invalid_api_key",
        "invalid_request_error",
        "Incorrect API key provided.",
    ));
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("workspace 的 API Key 無效")
            || (lower(&out.content).contains("workspace")
                && lower(&out.content).contains("key")
                && lower(&out.content).contains("invalid")),
        "{}",
        out.content
    );
    let reqs = rig.openai.requests();
    assert_eq!(reqs.len(), 1, "not retried");
    assert!(
        reqs.iter()
            .all(|r| r.auth == format!("Bearer {TENANT_KEY}")),
        "never fell back to the platform key"
    );
    let info = rig
        .store
        .tenant(rig.spec.tenant_id)
        .model_key(KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        info.status,
        KeyStatus::Invalid,
        "console shows the key invalid"
    );
    assert_no_secret(&out.content);
}

/// Scenario 租戶的 provider 帳戶額度用盡 (for image requests).
#[tokio::test]
async fn tenant_key_out_of_quota_is_reported_distinctly() {
    let rig = Rig::new(RigOpts {
        tenant_key: true,
        ..Default::default()
    })
    .await;
    rig.openai.always(OaResponse::error(
        429,
        "insufficient_quota",
        "insufficient_quota",
        "You exceeded your current quota, please check your plan and billing details.",
    ));
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("workspace 的 API Key 額度已用盡")
            || (lower(&out.content).contains("workspace")
                && lower(&out.content).contains("key")
                && lower(&out.content).contains("quota")),
        "{}",
        out.content
    );
    assert_eq!(rig.openai.requests().len(), 1, "not retried");
    assert!(
        rig.openai
            .requests()
            .iter()
            .all(|r| r.auth == format!("Bearer {TENANT_KEY}"))
    );
}

/// Scenario 執行中額度用盡.
#[tokio::test]
async fn platform_quota_reached_during_run_blocks_next_image() {
    // Quota 0.1 USD; the first image costs 0.1285 USD.
    let rig = Rig::new(RigOpts {
        quota_micros: 100_000,
        ..Default::default()
    })
    .await;
    rig.openai.always(OaResponse::ok(100, 1000, 4000));
    let run_id = RunId::new();
    let sandbox = LazySandbox::new(
        Arc::new(FakeToolSandbox::new()),
        rig.spec.clone(),
        run_id,
        Duration::from_secs(30),
    );
    let tool = rig.tool().await;
    let ctx = ToolContext {
        agent: &rig.spec,
        run_id,
        conversation_id: Some(rig.conversation),
        sandbox: &sandbox,
        max_result_bytes: 64 * 1024,
    };
    let first = tool.call(&ctx, json!({"prompt": "one"})).await.unwrap();
    assert!(!first.is_error, "{}", first.content);
    let second = tool.call(&ctx, json!({"prompt": "two"})).await.unwrap();
    assert!(second.is_error, "{}", second.content);
    assert!(
        second.content.contains("本月額度已用盡") || lower(&second.content).contains("quota"),
        "{}",
        second.content
    );
    assert_eq!(rig.openai.requests().len(), 1, "second call not sent");
    assert_eq!(rig.usage_rows().await.len(), 1);
}

/// Scenario 租戶 Key 不受平台額度限制.
#[tokio::test]
async fn tenant_key_ignores_exhausted_platform_quota() {
    let rig = Rig::new(RigOpts {
        tenant_key: true,
        quota_micros: 0,
        ..Default::default()
    })
    .await;
    assert!(rig.quota.exhausted(rig.spec.tenant_id).await);
    rig.openai.push(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(rig.openai.requests().len(), 1);
}

/// Platform key with exhausted quota: refused before the provider.
#[tokio::test]
async fn platform_key_with_exhausted_quota_is_refused() {
    let rig = Rig::new(RigOpts {
        quota_micros: 0,
        ..Default::default()
    })
    .await;
    rig.openai.always(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("本月額度已用盡") || lower(&out.content).contains("quota"),
        "{}",
        out.content
    );
    assert!(rig.openai.requests().is_empty());
    assert!(rig.usage_rows().await.is_empty());
}

/// Scenario 生圖錯誤不洩漏 Key (platform and tenant keys).
#[tokio::test]
async fn provider_error_echoing_key_is_masked_in_tool_result() {
    for tenant in [false, true] {
        let rig = Rig::new(RigOpts {
            tenant_key: tenant,
            ..Default::default()
        })
        .await;
        let key = if tenant { TENANT_KEY } else { PLATFORM_KEY };
        rig.openai.always(OaResponse::error(
            400,
            "invalid_value",
            "invalid_request_error",
            &format!("Invalid request made with key {key} (Bearer {key})"),
        ));
        let (out, _) = rig.call(json!({"prompt": "x"})).await;
        assert!(out.is_error, "{}", out.content);
        assert_no_secret(&out.content);
        rig.openai.always(OaResponse::error(
            401,
            "invalid_api_key",
            "invalid_request_error",
            &format!("Incorrect API key provided: {key}"),
        ));
        let (out, _) = rig.call(json!({"prompt": "x"})).await;
        assert!(out.is_error, "{}", out.content);
        assert_no_secret(&out.content);
    }
}

/// Successful results never carry a credential either.
#[tokio::test]
async fn successful_result_has_no_credential() {
    let rig = Rig::new(RigOpts::default()).await;
    rig.openai.push(OaResponse::ok(50, 0, 4000));
    let (out, _) = rig.call(json!({"prompt": "x"})).await;
    assert!(!out.is_error, "{}", out.content);
    assert_no_secret(&out.content);
    assert_no_secret(&rig.tool().await.definition().to_string());
}

// -------------------------------------------------- input images (Docker)

const TOOL_IMAGE: &str = "agents-tools:dev";

fn docker_available() -> bool {
    Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn skip_without_docker() -> bool {
    if docker_available() {
        return false;
    }
    assert!(
        std::env::var("AGENTS_TEST_REQUIRE_DOCKER").as_deref() != Ok("1"),
        "no Docker engine reachable but AGENTS_TEST_REQUIRE_DOCKER=1"
    );
    eprintln!("SKIPPED: no Docker engine reachable");
    true
}

fn ensure_tool_image() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        let present = Command::new("docker")
            .args(["image", "inspect", TOOL_IMAGE])
            .output()
            .is_ok_and(|o| o.status.success());
        if present {
            return;
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        let status = Command::new("docker")
            .args(["build", "-q", "-t", TOOL_IMAGE])
            .arg(&dir)
            .status();
        assert!(
            status.is_ok_and(|s| s.success()),
            "cannot build {TOOL_IMAGE}"
        );
    });
}

struct DockerCleanup(String, String);

impl Drop for DockerCleanup {
    fn drop(&mut self) {
        let label = format!("label={}={}", agents_sandbox::LABEL_INSTANCE, self.0);
        let ids = Command::new("docker")
            .args(["ps", "-aq", "--filter", &label])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        for id in ids.split_whitespace() {
            let _ = Command::new("docker").args(["rm", "-f", id]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.1])
            .output();
    }
}

struct DockerRun {
    _cleanup: DockerCleanup,
    _data: tempfile::TempDir,
    sandbox: LazySandbox,
    run_id: RunId,
}

async fn docker_run(rig: &mut Rig) -> DockerRun {
    ensure_tool_image();
    let prefix = format!("aig{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let data = tempfile::tempdir().unwrap();
    let mut config = agents_sandbox::SandboxConfig::new(TOOL_IMAGE, data.path());
    config.runtime = agents_sandbox::test_runtime();
    config.network = format!("agents-aig-{prefix}");
    config.instance = prefix.clone();
    let cleanup = DockerCleanup(prefix, config.network.clone());
    let sb = agents_sandbox::DockerToolSandbox::connect(config)
        .unwrap()
        .with_egress_probe(Arc::new(agents_sandbox::AssumeEgressIsolated));
    rig.spec.workspace_dir = data
        .path()
        .join("agents")
        .join(rig.spec.id.as_str())
        .join("workspace");
    let run_id = RunId::new();
    let sb: Arc<dyn ToolSandbox> = Arc::new(sb);
    let sandbox = LazySandbox::new(sb, rig.spec.clone(), run_id, Duration::from_secs(60));
    DockerRun {
        _cleanup: cleanup,
        _data: data,
        sandbox,
        run_id,
    }
}

async fn sh(run: &DockerRun, script: &str, stdin: Option<Vec<u8>>) {
    let session = run.sandbox.session().await.unwrap();
    let mut req = ExecRequest::shell(script);
    req.stdin = stdin;
    let out = session.exec(req, Duration::from_secs(60)).await.unwrap();
    assert_eq!(
        out.exit_code,
        Some(0),
        "{script}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Scenario 以使用者的圖片改圖.
#[tokio::test]
async fn edit_with_inbox_photo_sends_it_to_the_edits_endpoint() {
    if skip_without_docker() {
        return;
    }
    let mut rig = Rig::new(RigOpts::default()).await;
    let run = docker_run(&mut rig).await;
    sh(
        &run,
        "mkdir -p /workspace/inbox/1 && cat > /workspace/inbox/1/photo.png",
        Some(png_bytes()),
    )
    .await;
    rig.openai.push(OaResponse::ok(50, 1000, 4000));
    let out = rig
        .call_with(
            &run.sandbox,
            run.run_id,
            json!({"prompt": "change the background to a beach",
                   "input_images": ["/workspace/inbox/1/photo.png"]}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let reqs = rig.openai.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1/images/edits");
    assert!(
        reqs[0].content_type.starts_with("multipart/form-data"),
        "{}",
        reqs[0].content_type
    );
    assert!(
        find_sub(&reqs[0].body, &png_bytes()).is_some(),
        "the photo is the edit input"
    );
    assert!(find_sub(&reqs[0].body, b"change the background to a beach").is_some());
    assert_eq!(rig.google.files_with_mime("image/png").len(), 1, "saved");
    let rows = rig.usage_rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].image_input_tokens, 1000);
    let _ = run.sandbox.stop().await;
}

/// Scenario 路徑逃出 workspace.
#[tokio::test]
async fn symlink_escaping_workspace_is_rejected() {
    if skip_without_docker() {
        return;
    }
    let mut rig = Rig::new(RigOpts::default()).await;
    let run = docker_run(&mut rig).await;
    sh(&run, "ln -sf /etc/passwd /workspace/link.png", None).await;
    rig.openai.always(OaResponse::ok(50, 1000, 4000));
    let out = rig
        .call_with(
            &run.sandbox,
            run.run_id,
            json!({"prompt": "x", "input_images": ["/workspace/link.png"]}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("/workspace/link.png"),
        "{}",
        out.content
    );
    assert!(
        lower(&out.content).contains("workspace"),
        "says it is outside the workspace: {}",
        out.content
    );
    assert!(!out.content.contains("root:x:0:0"), "host file leaked");
    assert!(rig.openai.requests().is_empty(), "no provider request");
    assert!(rig.usage_rows().await.is_empty());
    let _ = run.sandbox.stop().await;
}

/// Paths outside /workspace (host or container files) are rejected.
#[tokio::test]
async fn absolute_path_outside_workspace_is_rejected() {
    if skip_without_docker() {
        return;
    }
    let mut rig = Rig::new(RigOpts::default()).await;
    let run = docker_run(&mut rig).await;
    rig.openai.always(OaResponse::ok(50, 1000, 4000));
    for path in ["/etc/passwd", "/workspace/../etc/passwd", "inbox/photo.png"] {
        let out = rig
            .call_with(
                &run.sandbox,
                run.run_id,
                json!({"prompt": "x", "input_images": [path]}),
            )
            .await;
        assert!(out.is_error, "{path}: {}", out.content);
        assert!(!out.content.contains("root:x:0:0"), "host file leaked");
    }
    assert!(rig.openai.requests().is_empty(), "no provider request");
    let _ = run.sandbox.stop().await;
}

/// Scenario 不支援的格式.
#[tokio::test]
async fn pdf_input_is_rejected_with_supported_formats() {
    if skip_without_docker() {
        return;
    }
    let mut rig = Rig::new(RigOpts::default()).await;
    let run = docker_run(&mut rig).await;
    sh(
        &run,
        "mkdir -p /workspace/inbox/1 && printf '%%PDF-1.4\\n%%EOF\\n' > /workspace/inbox/1/doc.pdf",
        None,
    )
    .await;
    rig.openai.always(OaResponse::ok(50, 1000, 4000));
    let out = rig
        .call_with(
            &run.sandbox,
            run.run_id,
            json!({"prompt": "x", "input_images": ["/workspace/inbox/1/doc.pdf"]}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("doc.pdf"),
        "names the file: {}",
        out.content
    );
    for f in ["PNG", "JPEG", "WebP"] {
        assert!(out.content.contains(f), "lists {f}: {}", out.content);
    }
    assert!(rig.openai.requests().is_empty(), "no provider request");
    let _ = run.sandbox.stop().await;
}

/// Count and size limits on input images.
#[tokio::test]
async fn too_many_or_too_large_input_images_are_rejected() {
    if skip_without_docker() {
        return;
    }
    let mut rig = Rig::new(RigOpts::default()).await;
    let run = docker_run(&mut rig).await;
    sh(
        &run,
        "mkdir -p /workspace/in && cat > /workspace/in/a.png && for i in 1 2 3 4 5; do cp /workspace/in/a.png /workspace/in/p$i.png; done",
        Some(png_bytes()),
    )
    .await;
    // 6 MiB file with a PNG header (limit is 5 MiB).
    let mut big = png_bytes();
    big.resize(6 * 1024 * 1024, 0);
    sh(&run, "cat > /workspace/in/big.png", Some(big)).await;
    rig.openai.always(OaResponse::ok(50, 1000, 4000));
    let five: Vec<String> = (1..=5).map(|i| format!("/workspace/in/p{i}.png")).collect();
    let out = rig
        .call_with(
            &run.sandbox,
            run.run_id,
            json!({"prompt": "x", "input_images": five}),
        )
        .await;
    assert!(out.is_error, "more than 4 images: {}", out.content);
    let out = rig
        .call_with(
            &run.sandbox,
            run.run_id,
            json!({"prompt": "x", "input_images": ["/workspace/in/big.png"]}),
        )
        .await;
    assert!(out.is_error, "too large: {}", out.content);
    assert!(out.content.contains("big.png"), "{}", out.content);
    assert!(rig.openai.requests().is_empty(), "no provider request");
    let _ = run.sandbox.stop().await;
}

/// The generated image is saved in the workspace (the path in the result
/// exists in the sandbox and holds the PNG).
#[tokio::test]
async fn generated_image_is_written_to_the_workspace() {
    if skip_without_docker() {
        return;
    }
    let mut rig = Rig::new(RigOpts::default()).await;
    let run = docker_run(&mut rig).await;
    rig.openai.push(OaResponse::ok(50, 0, 4000));
    let out = rig
        .call_with(&run.sandbox, run.run_id, json!({"prompt": "x"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    let path: String = out
        .content
        .split(|c: char| c.is_whitespace() || c == '"' || c == '`' || c == ',' || c == ')')
        .find(|w| w.starts_with("/workspace/"))
        .expect("workspace path in the result")
        .trim_end_matches(['.', ';'])
        .to_owned();
    let session = run.sandbox.session().await.unwrap();
    let mut read = ExecRequest::new(["cat", path.as_str()]);
    read.max_output_bytes = 1024 * 1024;
    let got = session.exec(read, Duration::from_secs(30)).await.unwrap();
    assert_eq!(got.exit_code, Some(0), "{path} readable");
    assert_eq!(got.stdout, png_bytes(), "workspace holds the PNG");
    let _ = run.sandbox.stop().await;
}
