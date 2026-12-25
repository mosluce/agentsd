//! Tests of the `generate_image` tool (image-generation tasks 4.2, 4.3,
//! 6.1–6.4) with a fake Images client, a fake Drive and the fake sandbox;
//! one group drives the real `OpenAiImages` against a local axum server,
//! and one Docker-gated test checks symlink escapes in a real sandbox.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_connector_gdrive::{LinkSharing, SharingFailure, UploadTarget, UploadedFile};
use agents_core::config::ImagePrices;
use agents_core::connector::ToolError;
use agents_core::sandbox::ToolSandbox;
use agents_core::testing::agent_spec;
use agents_core::testing_tool_sandbox::{FakeToolSandbox, output};
use agents_core::tool::{LazySandbox, Tool, ToolCategory, ToolContext, ToolOutput};
use agents_core::workspace_file::{EXIT_OUTSIDE, EXIT_TOO_LARGE};
use agents_core::{AgentSpec, RunId};
use agents_model::{
    GeneratedImage, ImageError, ImageOutcome, ImageRequest, ImageUsage, InputImageBytes,
    OpenAiImages, ProviderError, RetryPolicy,
};
use agents_store::testing::register_test_agents;
use agents_store::{
    CredentialSource, KeyProvider, KeyStatus, MasterKey, NewModelKey, SecretString, Store,
    UsageSummary,
};
use agents_tenancy::quota::QuotaTracker;
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::input::{self, ImageFormat};
use crate::tool::{
    Credential, DriveUploader, GenerateImageTool, ImagesApi, QUOTA_USED_UP, REFUSED,
    TENANT_KEY_INVALID, TENANT_KEY_OUT_OF_QUOTA, UNAVAILABLE,
};
use crate::{
    ImageGeneration, ImageGenerationDeps, ImageSettings, SUPPORTED_QUALITIES, SUPPORTED_SIZES,
    image_cost_micros, image_usage_record,
};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\ngenerated-image\x00\xff";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0photo-bytes";
const WEBP: &[u8] = b"RIFF\x10\x00\x00\x00WEBPVP8 ";
const PDF: &[u8] = b"%PDF-1.7\n...";
const TENANT_KEY: &str = "sk-proj-TENANTFAKEKEY0123456789abcd";
const PLATFORM_KEY: &str = "sk-proj-PLATFORMFAKEKEY0123456789ab";

/// Spec prices: text input 5, image input 8, image output 30 USD / MTok.
fn spec_prices() -> ImagePrices {
    ImagePrices {
        text_input_per_mtok_micros: 5_000_000,
        text_cached_input_per_mtok_micros: 1_250_000,
        image_input_per_mtok_micros: 8_000_000,
        image_cached_input_per_mtok_micros: 2_000_000,
        image_output_per_mtok_micros: 30_000_000,
    }
}

/// Spec usage: text 100, image input 1000, output 4000 -> 128 500 micros.
fn spec_usage() -> ImageUsage {
    ImageUsage {
        text_input_tokens: 100,
        image_input_tokens: 1000,
        output_tokens: 4000,
        ..Default::default()
    }
}

fn settings(platform: bool) -> ImageSettings {
    ImageSettings {
        model: "gpt-image-2.6".into(),
        timeout: Duration::from_secs(30),
        max_input_images: 2,
        max_input_image_bytes: 1024,
        platform_prices: platform.then(spec_prices),
        openai_base_url: None,
    }
}

fn ok_outcome() -> ImageOutcome {
    ImageOutcome {
        result: Ok(GeneratedImage {
            png: PNG.to_vec(),
            revised_prompt: Some("a white coffee mug, studio light".into()),
        }),
        usage: vec![spec_usage()],
    }
}

fn err_outcome(e: ImageError, usage: Vec<ImageUsage>) -> ImageOutcome {
    ImageOutcome {
        result: Err(e),
        usage,
    }
}

// ----- fakes -----------------------------------------------------------

#[derive(Debug, Clone)]
struct ImagesCall {
    req: ImageRequest,
    inputs: Vec<InputImageBytes>,
    edit: bool,
}

#[derive(Default)]
struct FakeImages {
    calls: Mutex<Vec<ImagesCall>>,
    outcomes: Mutex<VecDeque<ImageOutcome>>,
}

impl FakeImages {
    fn push(&self, o: ImageOutcome) {
        self.outcomes.lock().unwrap().push_back(o);
    }

    fn calls(&self) -> Vec<ImagesCall> {
        self.calls.lock().unwrap().clone()
    }

    fn next(&self, call: ImagesCall) -> ImageOutcome {
        self.calls.lock().unwrap().push(call);
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(ok_outcome)
    }
}

struct SharedImages(Arc<FakeImages>);

#[async_trait]
impl ImagesApi for SharedImages {
    async fn generate(&self, req: &ImageRequest) -> ImageOutcome {
        self.0.next(ImagesCall {
            req: req.clone(),
            inputs: vec![],
            edit: false,
        })
    }

    async fn edit(&self, req: &ImageRequest, images: &[InputImageBytes]) -> ImageOutcome {
        self.0.next(ImagesCall {
            req: req.clone(),
            inputs: images.to_vec(),
            edit: true,
        })
    }
}

struct FakeDrive {
    ready_error: Mutex<Option<ToolError>>,
    upload_error: Mutex<Option<ToolError>>,
    targets: Mutex<Vec<UploadTarget>>,
    uploads: Mutex<Vec<(UploadTarget, Vec<u8>)>>,
    /// Sharing of uploaded files (shared by link unless set).
    sharing: Mutex<LinkSharing>,
}

impl Default for FakeDrive {
    fn default() -> Self {
        Self {
            ready_error: Mutex::default(),
            upload_error: Mutex::default(),
            targets: Mutex::default(),
            uploads: Mutex::default(),
            sharing: Mutex::new(LinkSharing::AnyoneWithLink),
        }
    }
}

impl FakeDrive {
    fn targets(&self) -> Vec<UploadTarget> {
        self.targets.lock().unwrap().clone()
    }

    fn uploads(&self) -> Vec<(UploadTarget, Vec<u8>)> {
        self.uploads.lock().unwrap().clone()
    }
}

#[async_trait]
impl DriveUploader for FakeDrive {
    type Prepared = UploadTarget;

    async fn ensure_upload_ready(
        &self,
        _spec: &AgentSpec,
        target: UploadTarget,
    ) -> Result<UploadTarget, ToolError> {
        self.targets.lock().unwrap().push(target.clone());
        match self.ready_error.lock().unwrap().take() {
            Some(e) => Err(e),
            None => Ok(target),
        }
    }

    async fn upload_prepared(
        &self,
        prepared: UploadTarget,
        bytes: Vec<u8>,
    ) -> Result<UploadedFile, ToolError> {
        if let Some(e) = self.upload_error.lock().unwrap().take() {
            return Err(e);
        }
        self.uploads.lock().unwrap().push((prepared.clone(), bytes));
        let folder = prepared
            .folder_path
            .clone()
            .map(|p| ("folder-images".to_owned(), p));
        Ok(UploadedFile {
            id: "file-1".into(),
            name: prepared.name,
            mime_type: prepared.mime_type,
            web_view_link: "https://drive.google.com/file/d/file-1/view".into(),
            folder,
            sharing: *self.sharing.lock().unwrap(),
        })
    }
}

// ----- rig ---------------------------------------------------------------

struct Rig {
    store: Store,
    quota: Arc<QuotaTracker>,
    images: Arc<FakeImages>,
    drive: Arc<FakeDrive>,
    sandbox: FakeToolSandbox,
    lazy: LazySandbox,
    agent: AgentSpec,
    run_id: RunId,
    conversation: uuid::Uuid,
    tool: GenerateImageTool<FakeDrive>,
    _dir: tempfile::TempDir,
    db_path: std::path::PathBuf,
}

/// A rig whose tool uses `credential`; the tenant's quota is
/// `quota_micros`. The store is a file so rows can be inspected with SQL.
async fn rig_with(credential: Credential, platform: bool, quota_micros: u64) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("agents.db");
    let store = Store::open(&db_path).await.unwrap();
    let agent = agent_spec("painter");
    register_test_agents(&store, std::slice::from_ref(&agent))
        .await
        .unwrap();
    let quota = Arc::new(QuotaTracker::new(store.clone(), quota_micros));
    let images = Arc::new(FakeImages::default());
    let drive = Arc::new(FakeDrive::default());
    let sandbox = FakeToolSandbox::new();
    let run_id = RunId::new();
    let lazy = LazySandbox::new(
        Arc::new(sandbox.clone()),
        agent.clone(),
        run_id,
        Duration::from_secs(5),
    );
    let tool = GenerateImageTool::new(
        Arc::new(settings(platform)),
        Box::new(SharedImages(images.clone())),
        drive.clone(),
        credential,
        store.clone(),
        quota.clone(),
    );
    Rig {
        store,
        quota,
        images,
        drive,
        sandbox,
        lazy,
        agent,
        run_id,
        conversation: uuid::Uuid::new_v4(),
        tool,
        _dir: dir,
        db_path,
    }
}

async fn platform_rig() -> Rig {
    rig_with(Credential::Platform, true, 10_000_000).await
}

/// A tenant-key rig; the tenant has a registered OpenAI key (version 1).
async fn tenant_rig(marked_invalid: bool, quota_micros: u64) -> Rig {
    let rig = rig_with(Credential::tenant(1, marked_invalid), false, quota_micros).await;
    rig.store
        .tenant(rig.agent.tenant_id)
        .set_model_key(
            &master(),
            &NewModelKey {
                provider: KeyProvider::OpenAi,
                key: SecretString::new(TENANT_KEY),
                created_by: "owner".into(),
            },
        )
        .await
        .unwrap();
    if marked_invalid {
        rig.store
            .tenant(rig.agent.tenant_id)
            .set_model_key_status(KeyProvider::OpenAi, 1, KeyStatus::Invalid, Some("x"))
            .await
            .unwrap();
    }
    rig
}

fn master() -> MasterKey {
    MasterKey::from_bytes(&[7u8; 32]).unwrap()
}

impl Rig {
    fn ctx(&self) -> ToolContext<'_> {
        ToolContext {
            agent: &self.agent,
            run_id: self.run_id,
            conversation_id: Some(self.conversation),
            sandbox: &self.lazy,
            max_result_bytes: 100_000,
        }
    }

    async fn call(&self, input: Value) -> ToolOutput {
        self.tool.call(&self.ctx(), input).await.unwrap()
    }

    async fn usage(&self, source: CredentialSource) -> UsageSummary {
        self.store
            .tenant(self.agent.tenant_id)
            .month_usage_by_source(chrono::Utc::now(), source)
            .await
            .unwrap()
    }

    async fn calls_recorded(&self) -> u64 {
        self.usage(CredentialSource::Platform).await.calls
            + self.usage(CredentialSource::Tenant).await.calls
    }

    async fn key_status(&self) -> KeyStatus {
        self.store
            .tenant(self.agent.tenant_id)
            .model_key(KeyProvider::OpenAi)
            .await
            .unwrap()
            .unwrap()
            .status
    }

    /// `(call_kind, source, input, cache_read, output, image_in, image_out,
    /// cost, conversation_id, provider, model)` of every usage row.
    async fn rows(&self) -> Vec<UsageRow> {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", self.db_path.display()))
            .await
            .unwrap();
        let rows: Vec<UsageRow> = sqlx::query_as(
            "SELECT call_kind, credential_source, input_tokens, cache_read_tokens,
                    cache_creation_tokens, output_tokens, image_input_tokens,
                    image_output_tokens, cost_micros, conversation_id, run_id, provider, model
             FROM model_usage ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        rows
    }

    /// Execs that ran in the sandbox: `(path argument, stdin)`.
    fn execs(&self) -> Vec<(String, Option<Vec<u8>>)> {
        self.sandbox
            .execs()
            .into_iter()
            .map(|e| (e.request.argv[4].clone(), e.request.stdin.clone()))
            .collect()
    }

    fn assert_nothing_spent(&self) {
        assert!(self.images.calls().is_empty(), "provider was called");
        assert!(self.drive.uploads().is_empty(), "something was uploaded");
    }
}

#[derive(Debug, sqlx::FromRow)]
struct UsageRow {
    call_kind: String,
    credential_source: String,
    input_tokens: i64,
    cache_read_tokens: i64,
    cache_creation_tokens: i64,
    output_tokens: i64,
    image_input_tokens: i64,
    image_output_tokens: i64,
    cost_micros: i64,
    conversation_id: Option<String>,
    run_id: String,
    provider: String,
    model: String,
}

fn parse_ok(out: &ToolOutput) -> Value {
    assert!(!out.is_error, "unexpected error: {}", out.content);
    serde_json::from_str(&out.content).unwrap()
}

fn assert_no_key(text: &str) {
    assert!(!text.contains(TENANT_KEY), "tenant key leaked: {text}");
    assert!(!text.contains(PLATFORM_KEY), "platform key leaked: {text}");
}

// ----- 4.2 cost and record mapping ----------------------------------------

#[test]
fn spec_image_cost_is_0_1285_usd() {
    let prices = ImagePrices {
        text_cached_input_per_mtok_micros: 0,
        image_cached_input_per_mtok_micros: 0,
        ..spec_prices()
    };
    assert_eq!(image_cost_micros(&spec_usage(), &prices), 128_500);
}

#[test]
fn cached_tokens_are_priced_separately_and_rounded_once() {
    let usage = ImageUsage {
        text_input_tokens: 100,
        cached_text_input_tokens: 40,
        image_input_tokens: 1000,
        cached_image_input_tokens: 600,
        output_tokens: 1,
    };
    // 60*5 + 40*1.25 + 400*8 + 600*2 + 1*30 = 300 + 50 + 3200 + 1200 + 30
    assert_eq!(image_cost_micros(&usage, &spec_prices()), 4_780);
    // Half-up once on the total: 1 text token at 0.5 µ$ + 1 image token at
    // 0.5 µ$ is 1 µ$, never 0 + 0 or 1 + 1.
    let half = ImagePrices {
        text_input_per_mtok_micros: 500_000,
        text_cached_input_per_mtok_micros: 0,
        image_input_per_mtok_micros: 500_000,
        image_cached_input_per_mtok_micros: 0,
        image_output_per_mtok_micros: 0,
    };
    let one_each = ImageUsage {
        text_input_tokens: 1,
        image_input_tokens: 1,
        ..Default::default()
    };
    assert_eq!(image_cost_micros(&one_each, &half), 1);
    let one = ImageUsage {
        text_input_tokens: 1,
        ..Default::default()
    };
    assert_eq!(image_cost_micros(&one, &half), 1, "0.5 rounds up");
}

#[test]
fn record_mapping_follows_d7() {
    let usage = ImageUsage {
        text_input_tokens: 50,
        cached_text_input_tokens: 10,
        image_input_tokens: 1000,
        cached_image_input_tokens: 200,
        output_tokens: 4000,
    };
    let agent = agent_spec("a");
    let run = RunId::new();
    let (rec, img) = image_usage_record(&usage, agent.key, None, run, "gpt-image-2.6", None);
    assert_eq!(rec.provider, "openai");
    assert_eq!(rec.model, "gpt-image-2.6");
    assert_eq!(rec.input_tokens, 40);
    assert_eq!(rec.cache_read_tokens, 210);
    assert_eq!(rec.cache_creation_tokens, 0);
    assert_eq!(rec.output_tokens, 4000);
    assert_eq!(rec.cost_micros, 0, "tenant key costs 0");
    assert_eq!(img.image_input_tokens, 800);
    assert_eq!(img.image_output_tokens, 4000);
    let (rec, _) = image_usage_record(
        &usage,
        agent.key,
        None,
        run,
        "gpt-image-2.6",
        Some(&spec_prices()),
    );
    assert_eq!(rec.cost_micros, image_cost_micros(&usage, &spec_prices()));
}

// ----- 6.1 definition and the happy paths -----------------------------------

#[tokio::test]
async fn definition_is_fixed_and_the_tool_is_a_platform_image_tool() {
    let rig = platform_rig().await;
    let def = rig.tool.definition();
    assert_eq!(
        serde_json::to_string(&def).unwrap(),
        serde_json::to_string(&rig.tool.definition()).unwrap(),
        "byte-stable"
    );
    assert_eq!(def["name"], "generate_image");
    assert_eq!(rig.tool.name(), "generate_image");
    // Sizes follow a rule (task 1 spike), not a fixed list: no enum.
    assert!(def["input_schema"]["properties"]["size"]["enum"].is_null());
    let size_doc = def["input_schema"]["properties"]["size"]["description"]
        .as_str()
        .unwrap();
    for s in SUPPORTED_SIZES.iter().filter(|s| **s != "auto") {
        assert!(size_doc.contains(s), "{size_doc}");
    }
    assert_eq!(
        def["input_schema"]["properties"]["quality"]["enum"],
        json!(SUPPORTED_QUALITIES)
    );
    assert_eq!(def["input_schema"]["required"], json!(["prompt"]));
    assert!(!rig.tool.uses_sandbox());
    assert_eq!(rig.tool.category(), ToolCategory::Images);
    // The same for every instance (no per-run or per-key content).
    let other = tenant_rig(false, 0).await;
    assert_eq!(
        serde_json::to_string(&other.tool.definition()).unwrap(),
        serde_json::to_string(&def).unwrap()
    );
}

#[tokio::test]
async fn text_to_image_is_generated_saved_and_uploaded_to_the_images_folder() {
    let rig = platform_rig().await;
    let out = rig
        .call(json!({"prompt": "White mug product photo", "size": "1024x1024", "quality": "high"}))
        .await;
    let v = parse_ok(&out);
    assert_no_key(&out.content);

    let calls = rig.images.calls();
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].edit, "no input images -> generations");
    assert_eq!(calls[0].req.model, "gpt-image-2.6");
    assert_eq!(calls[0].req.prompt, "White mug product photo");
    assert_eq!(calls[0].req.size.as_deref(), Some("1024x1024"));
    assert_eq!(calls[0].req.quality.as_deref(), Some("high"));

    // Unspecified location: `images` under My Drive root.
    let targets = rig.drive.targets();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].folder_id, None);
    assert_eq!(targets[0].folder_path.as_deref(), Some("images"));
    assert_eq!(targets[0].mime_type, "image/png");
    assert!(targets[0].name.ends_with(".png"), "{}", targets[0].name);
    let uploads = rig.drive.uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].1, PNG);

    // Written to the workspace before the upload.
    let expected = format!(
        "/workspace/images/{}/1-white-mug-product-photo.png",
        rig.run_id
    );
    let execs = rig.execs();
    assert_eq!(execs.len(), 1);
    assert_eq!(execs[0].0, expected);
    assert_eq!(execs[0].1.as_deref(), Some(PNG));

    assert_eq!(v["file_id"], "file-1");
    assert_eq!(
        v["drive_link"],
        "https://drive.google.com/file/d/file-1/view"
    );
    assert_eq!(v["workspace_path"], json!(expected));
    assert_eq!(v["folder"]["name"], "images");
    assert_eq!(v["revised_prompt"], "a white coffee mug, studio light");
    assert!(v["name"].as_str().unwrap().ends_with(".png"));

    // A second image of the run gets the next number.
    rig.call(json!({"prompt": "White mug product photo"})).await;
    assert_eq!(
        rig.execs()[1].0,
        format!(
            "/workspace/images/{}/2-white-mug-product-photo.png",
            rig.run_id
        )
    );
}

#[tokio::test]
async fn shared_image_result_says_anyone_with_the_link_can_view() {
    // gdrive-share-link 4.1 / D3.
    let rig = platform_rig().await;
    let v = parse_ok(&rig.call(json!({"prompt": "mug"})).await);
    assert_eq!(v["sharing"], "anyone_with_link");
    assert!(v.get("sharing_note").is_none(), "{v}");
    let note = v["note"].as_str().unwrap();
    assert!(note.contains("drive_link"), "{note}");
    assert!(note.contains("anyone with the link"), "{note}");
    assert!(!note.contains("not shared"), "{note}");
}

#[tokio::test]
async fn private_image_result_tells_who_can_open_the_link() {
    // gdrive-share-link 4.1 / D3: default off, and sharing blocked by the
    // organization's policy.
    for (sharing, expected) in [
        (LinkSharing::Private { reason: None }, "authorized"),
        (
            LinkSharing::Private {
                reason: Some(SharingFailure::OrgPolicy),
            },
            "organization's sharing policy",
        ),
    ] {
        let rig = platform_rig().await;
        *rig.drive.sharing.lock().unwrap() = sharing;
        let v = parse_ok(&rig.call(json!({"prompt": "mug"})).await);
        assert_eq!(v["sharing"], "private");
        let sharing_note = v["sharing_note"].as_str().unwrap();
        assert!(sharing_note.contains(expected), "{sharing_note}");
        let note = v["note"].as_str().unwrap();
        assert!(note.contains("drive_link"), "{note}");
        assert!(note.contains("not shared by link"), "{note}");
        assert!(
            note.contains("only the Google account that authorized"),
            "{note}"
        );
        assert!(!note.contains("anyone with the link can view"), "{note}");
    }
}

#[tokio::test]
async fn named_image_in_a_chosen_folder_keeps_the_given_name_and_path() {
    let rig = platform_rig().await;
    let out = rig
        .call(json!({
            "prompt": "生日卡片",
            "name": "Birthday card.png",
            "folder_id": "folder-9",
        }))
        .await;
    parse_ok(&out);
    let t = &rig.drive.targets()[0];
    assert_eq!(t.name, "Birthday card.png");
    assert_eq!(t.folder_id.as_deref(), Some("folder-9"));
    assert_eq!(
        t.folder_path, None,
        "a chosen folder gets no default sub-path"
    );
    assert_eq!(
        rig.execs()[0].0,
        format!("/workspace/images/{}/1-birthday-card.png", rig.run_id)
    );

    // Non-ASCII prompt without a name still gets a usable file name.
    let rig = platform_rig().await;
    rig.call(json!({"prompt": "生日卡片", "folder_path": "cards/2026"}))
        .await;
    let t = &rig.drive.targets()[0];
    assert_eq!(t.folder_path.as_deref(), Some("cards/2026"));
    assert!(t.name.starts_with("image-"), "{}", t.name);
    assert_eq!(
        rig.execs()[0].0,
        format!("/workspace/images/{}/1-image.png", rig.run_id)
    );
}

#[tokio::test]
async fn editing_a_user_photo_sends_it_as_input() {
    let rig = platform_rig().await;
    rig.sandbox.push_exec(Ok(output(0, JPEG, b"")));
    let out = rig
        .call(json!({
            "prompt": "Replace the background with a beach",
            "input_images": ["/workspace/inbox/m1/photo.jpg"],
        }))
        .await;
    parse_ok(&out);
    let calls = rig.images.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].edit, "input images -> edits");
    assert_eq!(calls[0].inputs.len(), 1);
    assert_eq!(calls[0].inputs[0].bytes, JPEG);
    assert_eq!(calls[0].inputs[0].mime_type, "image/jpeg");
    assert_eq!(calls[0].inputs[0].file_name, "input-1.jpg");
    let execs = rig.execs();
    assert_eq!(execs[0].0, "/workspace/inbox/m1/photo.jpg");
    assert_eq!(rig.drive.uploads().len(), 1);
}

// ----- 6.1 / 6.2 failures before the provider ------------------------------

#[tokio::test]
async fn unsupported_size_or_quality_lists_the_supported_values_and_calls_nothing() {
    let rig = platform_rig().await;
    let out = rig.call(json!({"prompt": "x", "size": "4096x4096"})).await;
    assert!(out.is_error);
    for s in SUPPORTED_SIZES {
        assert!(out.content.contains(s), "{}", out.content);
    }
    let out = rig.call(json!({"prompt": "x", "quality": "ultra"})).await;
    assert!(out.is_error);
    for q in SUPPORTED_QUALITIES {
        assert!(out.content.contains(q), "{}", out.content);
    }
    let out = rig.call(json!({"prompt": "   "})).await;
    assert!(out.is_error && out.content.contains("prompt"));
    let out = rig.call(json!({"prompt": "x", "n": 3})).await;
    assert!(out.is_error && out.content.contains("invalid arguments"));
    rig.assert_nothing_spent();
    assert!(rig.drive.targets().is_empty());
    assert!(rig.execs().is_empty(), "the sandbox was used");
    assert_eq!(rig.calls_recorded().await, 0);
}

#[tokio::test]
async fn input_image_count_and_lexical_paths_are_checked_before_anything_else() {
    let rig = platform_rig().await;
    let out = rig
        .call(json!({"prompt": "x", "input_images": ["/workspace/a.png", "/workspace/b.png", "/workspace/c.png"]}))
        .await;
    assert!(
        out.is_error && out.content.contains("at most 2"),
        "{}",
        out.content
    );
    for path in ["/etc/passwd", "/workspace/../etc/passwd", "inbox/a.png"] {
        let out = rig
            .call(json!({"prompt": "x", "input_images": [path]}))
            .await;
        assert!(out.is_error, "{path}");
        assert!(out.content.contains("input_images[0]") || out.content.contains("outside"));
    }
    rig.assert_nothing_spent();
    assert!(rig.drive.targets().is_empty());
    assert!(rig.execs().is_empty());
    assert_eq!(rig.calls_recorded().await, 0);
}

#[tokio::test]
async fn drive_not_connected_returns_the_console_hint_without_calling_the_provider() {
    let rig = platform_rig().await;
    *rig.drive.ready_error.lock().unwrap() = Some(ToolError::NotAuthorized(
        "ask a workspace member to search \"painter Google services\" in the console and \
         connect Google Drive there"
            .into(),
    ));
    let out = rig.call(json!({"prompt": "a birthday card"})).await;
    assert!(out.is_error);
    assert!(
        out.content.contains("saved to Google Drive"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("painter Google services"),
        "{}",
        out.content
    );
    assert!(!out.content.contains("http"), "{}", out.content);
    rig.assert_nothing_spent();
    assert!(rig.execs().is_empty());
    assert_eq!(rig.calls_recorded().await, 0, "no usage row");
}

#[tokio::test]
async fn inaccessible_folder_fails_without_calling_the_provider() {
    let rig = platform_rig().await;
    *rig.drive.ready_error.lock().unwrap() = Some(ToolError::ResourceNotAuthorized(
        "folder folder-x is not in the agent's file list".into(),
    ));
    let out = rig
        .call(json!({"prompt": "x", "folder_id": "folder-x"}))
        .await;
    assert!(out.is_error);
    assert!(out.content.contains("folder-x"), "{}", out.content);
    rig.assert_nothing_spent();
    assert_eq!(rig.calls_recorded().await, 0);
}

#[tokio::test]
async fn sandbox_refusals_of_input_images_stop_before_the_provider() {
    let rig = platform_rig().await;
    // A symlink resolving outside the workspace (reported by the prelude).
    rig.sandbox
        .push_exec(Ok(output(EXIT_OUTSIDE, b"", b"/etc/passwd")));
    let out = rig
        .call(json!({"prompt": "x", "input_images": ["/workspace/link.png"]}))
        .await;
    assert!(out.is_error);
    assert!(
        out.content.contains("/workspace/link.png"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("outside /workspace"),
        "{}",
        out.content
    );
    // Too large.
    rig.sandbox
        .push_exec(Ok(output(EXIT_TOO_LARGE, b"", b"5000")));
    let out = rig
        .call(json!({"prompt": "x", "input_images": ["/workspace/big.png"]}))
        .await;
    assert!(
        out.is_error && out.content.contains("too large"),
        "{}",
        out.content
    );
    // The limit is passed to the sandbox script.
    assert_eq!(rig.sandbox.execs()[1].request.argv[5], "1024");
    // Not an image.
    rig.sandbox.push_exec(Ok(output(0, PDF, b"")));
    let out = rig
        .call(json!({"prompt": "x", "input_images": ["/workspace/inbox/1/doc.pdf"]}))
        .await;
    assert!(out.is_error);
    assert!(out.content.contains("doc.pdf"), "{}", out.content);
    assert!(out.content.contains("PNG, JPEG or WebP"), "{}", out.content);
    // A PNG renamed .jpg is still accepted by its bytes, as PNG.
    rig.sandbox.push_exec(Ok(output(0, PNG, b"")));
    rig.sandbox.push_exec(Ok(output(0, WEBP, b"")));
    let out = rig
        .call(json!({"prompt": "x", "input_images": ["/workspace/a.jpg", "/workspace/b.bin"]}))
        .await;
    parse_ok(&out);
    let call = &rig.images.calls()[0];
    assert_eq!(call.inputs[0].mime_type, "image/png");
    assert_eq!(call.inputs[1].mime_type, "image/webp");
    assert_eq!(
        rig.images.calls().len(),
        1,
        "only the valid call reached it"
    );
}

#[test]
fn magic_bytes_and_slugs() {
    assert_eq!(ImageFormat::sniff(PNG), Some(ImageFormat::Png));
    assert_eq!(ImageFormat::sniff(JPEG), Some(ImageFormat::Jpeg));
    assert_eq!(ImageFormat::sniff(WEBP), Some(ImageFormat::WebP));
    assert_eq!(ImageFormat::sniff(PDF), None);
    assert_eq!(ImageFormat::sniff(b"GIF89a....."), None);
    assert_eq!(ImageFormat::sniff(b"RIFF\0\0\0\0WAVE"), None);
    assert_eq!(ImageFormat::sniff(b""), None);

    assert_eq!(
        input::slug("White mug, product photo!").as_deref(),
        Some("white-mug-product-photo")
    );
    assert_eq!(input::slug("生日卡片"), None);
    assert_eq!(input::slug("  --a--b--  ").as_deref(), Some("a-b"));
    let long = input::slug(&"word ".repeat(40)).unwrap();
    assert!(long.len() <= 40 && !long.ends_with('-'), "{long}");
}

#[test]
fn lexical_checks_need_no_io() {
    let ok = input::parse(
        json!({"prompt": "p", "input_images": ["/workspace/inbox/m1/a.png"], "size": "auto", "quality": "low", "name": " x.PNG "}),
        4,
    )
    .unwrap();
    assert_eq!(ok.name.as_deref(), Some("x"));
    assert!(
        input::parse(
            json!({"prompt": "p", "input_images": ["/workspace/../etc/x"]}),
            4
        )
        .is_err()
    );
    assert!(
        input::parse(
            json!({"prompt": "p", "input_images": ["/workspace/a\nb"]}),
            4
        )
        .is_err()
    );
    assert!(input::parse(json!({"prompt": "p", "name": ".png"}), 4).is_err());
    assert!(input::parse(json!({"prompt": "x".repeat(32_001)}), 4).is_err());
    assert!(input::parse(json!({}), 4).is_err());
}

// ----- 6.3 credentials and quota -------------------------------------------

#[tokio::test]
async fn platform_quota_used_up_mid_run_blocks_the_next_image() {
    // Quota 0.1 USD: the first image (0.1285 USD) is allowed, then spent.
    let rig = rig_with(Credential::Platform, true, 100_000).await;
    let out = rig.call(json!({"prompt": "first"})).await;
    parse_ok(&out);
    let out = rig.call(json!({"prompt": "second"})).await;
    assert!(out.is_error);
    assert_eq!(out.content, QUOTA_USED_UP);
    assert!(out.content.contains("monthly quota is used up"));
    assert_eq!(rig.images.calls().len(), 1, "no request for the second");
    assert_eq!(rig.drive.uploads().len(), 1);
    let spent = rig.quota.state(rig.agent.tenant_id).await.unwrap();
    assert_eq!(spent.spent_micros, 128_500);
}

/// usage-metering「月度額度用完時以加購餘額生圖」 (tenant-quota-topup 2.3).
#[tokio::test]
async fn platform_image_uses_the_topup_once_the_monthly_quota_is_spent() {
    // Monthly quota 0: only the 0.2 USD top-up allows platform images.
    let rig = rig_with(Credential::Platform, true, 0).await;
    let tenant = rig.agent.tenant_id;
    assert!(rig.quota.exhausted(tenant).await);
    rig.store
        .operator()
        .add_quota_entry(tenant, 200_000, "test top-up")
        .await
        .unwrap()
        .unwrap();
    rig.quota.refresh_limits(tenant).await.unwrap();

    parse_ok(&rig.call(json!({"prompt": "first"})).await);
    let state = rig.quota.state(tenant).await.unwrap();
    assert_eq!(state.spent_micros, 128_500);
    assert!(state.on_topup());

    // 0.0715 USD is left, so the second image is still allowed (and runs
    // over); after it the top-up is spent and the third is refused before
    // the provider.
    let out = rig.call(json!({"prompt": "second"})).await;
    parse_ok(&out);
    let out = rig.call(json!({"prompt": "third"})).await;
    assert!(out.is_error);
    assert_eq!(out.content, QUOTA_USED_UP);
    assert_eq!(rig.images.calls().len(), 2);
}

#[tokio::test]
async fn tenant_key_is_not_limited_by_the_platform_quota() {
    let rig = tenant_rig(false, 0).await;
    assert!(rig.quota.exhausted(rig.agent.tenant_id).await);
    let out = rig.call(json!({"prompt": "still works"})).await;
    parse_ok(&out);
    assert_eq!(rig.images.calls().len(), 1);
    let tenant = rig.usage(CredentialSource::Tenant).await;
    assert_eq!(tenant.calls, 1);
    assert_eq!(tenant.cost_micros, 0);
    assert_eq!(rig.usage(CredentialSource::Platform).await.calls, 0);
}

#[tokio::test]
async fn revoked_tenant_key_is_reported_and_marked_invalid_without_fallback() {
    let rig = tenant_rig(false, 10_000_000).await;
    rig.images.push(err_outcome(
        ImageError::Provider(ProviderError::Auth("invalid_api_key".into())),
        vec![],
    ));
    let out = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error);
    assert_eq!(out.content, TENANT_KEY_INVALID);
    assert!(
        out.content
            .contains("the workspace's OpenAI API key is invalid")
    );
    assert_eq!(
        rig.images.calls().len(),
        1,
        "no retry, no platform fallback"
    );
    assert_eq!(rig.key_status().await, KeyStatus::Invalid);
    assert!(rig.drive.uploads().is_empty());
    assert!(rig.execs().is_empty(), "nothing written");

    // A later success with the same key marks it valid again.
    let out = rig.call(json!({"prompt": "y"})).await;
    parse_ok(&out);
    assert_eq!(rig.key_status().await, KeyStatus::Valid);
}

#[tokio::test]
async fn tenant_key_out_of_quota_is_reported_and_marked_invalid() {
    let rig = tenant_rig(false, 10_000_000).await;
    rig.images.push(err_outcome(
        ImageError::Provider(ProviderError::QuotaExhausted("insufficient_quota".into())),
        vec![],
    ));
    let out = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error);
    assert_eq!(out.content, TENANT_KEY_OUT_OF_QUOTA);
    assert!(out.content.contains("is out of quota"));
    assert_eq!(rig.key_status().await, KeyStatus::Invalid);
}

#[tokio::test]
async fn success_with_a_key_marked_invalid_marks_it_valid() {
    let rig = tenant_rig(true, 10_000_000).await;
    assert_eq!(rig.key_status().await, KeyStatus::Invalid);
    parse_ok(&rig.call(json!({"prompt": "x"})).await);
    assert_eq!(rig.key_status().await, KeyStatus::Valid);
}

#[tokio::test]
async fn platform_key_failures_never_touch_tenant_keys() {
    let rig = platform_rig().await;
    rig.images.push(err_outcome(
        ImageError::Provider(ProviderError::Auth("bad platform key".into())),
        vec![],
    ));
    let out = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error);
    assert_eq!(out.content, UNAVAILABLE);
}

/// `ImageGeneration` with a real (never contacted) Drive connector.
async fn generation(store: &Store, platform_key: Option<&str>) -> ImageGeneration {
    let gdrive = agents_connector_gdrive::Gdrive::new(
        agents_connector_gdrive::GdriveSettings {
            public_url: url::Url::parse("https://agents.example").unwrap(),
            client_id: "cid".into(),
            client_secret: SecretString::new("secret"),
            api_key: "api".into(),
            project_number: "1".into(),
            link_signing_key: SecretString::new("link-key-0123456789abcdef0123456789"),
            master_key: master(),
            endpoints: agents_connector_gdrive::GoogleEndpoints::default(),
            link_ttl: Duration::from_secs(600),
            max_file_bytes: 1024,
            max_read_chars: agents_connector_gdrive::GdriveSettings::DEFAULT_MAX_READ_CHARS,
            http_timeout: Duration::from_secs(5),
        },
        store.clone(),
    )
    .unwrap();
    ImageGeneration::new(ImageGenerationDeps {
        settings: settings(platform_key.is_some()),
        platform_key: platform_key.map(str::to_owned),
        gdrive: gdrive.connector(),
        store: store.clone(),
        master_key: master(),
        quota: Arc::new(QuotaTracker::new(store.clone(), 1_000_000)),
        http: reqwest::Client::new(),
    })
}

#[tokio::test]
async fn credential_is_chosen_at_run_start() {
    let store = Store::open_in_memory().await.unwrap();
    let agent = agent_spec("painter");
    register_test_agents(&store, std::slice::from_ref(&agent))
        .await
        .unwrap();

    // Neither credential: no tool.
    let none = generation(&store, None).await;
    assert!(!none.platform_key_enabled());
    assert!(none.tool_for(&agent).await.is_none());

    // Only the platform image key.
    let platform = generation(&store, Some(PLATFORM_KEY)).await;
    assert!(platform.platform_key_enabled());
    let (key, cred) = platform.resolve_credential(&agent).await.unwrap();
    assert_eq!(key, PLATFORM_KEY);
    assert!(matches!(cred, Credential::Platform));
    let tool = platform.tool_for(&agent).await.unwrap();
    assert_eq!(tool.name(), "generate_image");
    assert_no_key(&serde_json::to_string(&tool.definition()).unwrap());

    // A tenant OpenAI key wins over the platform key, even when invalid.
    let ts = store.tenant(agent.tenant_id);
    ts.set_model_key(
        &master(),
        &NewModelKey {
            provider: KeyProvider::OpenAi,
            key: SecretString::new(TENANT_KEY),
            created_by: "owner".into(),
        },
    )
    .await
    .unwrap();
    ts.set_model_key_status(KeyProvider::OpenAi, 1, KeyStatus::Invalid, Some("revoked"))
        .await
        .unwrap();
    let (key, cred) = platform.resolve_credential(&agent).await.unwrap();
    assert_eq!(key, TENANT_KEY);
    match cred {
        Credential::Tenant {
            version,
            marked_invalid,
        } => {
            assert_eq!(version, 1);
            assert!(marked_invalid.into_inner());
        }
        Credential::Platform => panic!("tenant key expected"),
    }
    // Tenant key without the platform image key: offered too.
    assert!(none.tool_for(&agent).await.is_some());

    // A key that cannot be decrypted fails closed (no platform fallback).
    let wrong_master = ImageGeneration::new(ImageGenerationDeps {
        master_key: MasterKey::from_bytes(&[9u8; 32]).unwrap(),
        ..deps_of(&platform, &store)
    });
    assert!(wrong_master.tool_for(&agent).await.is_none());
}

fn deps_of(g: &ImageGeneration, store: &Store) -> ImageGenerationDeps {
    ImageGenerationDeps {
        settings: g.deps.settings.clone(),
        platform_key: g.deps.platform_key.clone(),
        gdrive: g.deps.gdrive.clone(),
        store: store.clone(),
        master_key: master(),
        quota: g.deps.quota.clone(),
        http: g.deps.http.clone(),
    }
}

// ----- 4.3 usage recording ---------------------------------------------------

#[tokio::test]
async fn platform_image_usage_is_recorded_priced_and_attributed() {
    let rig = platform_rig().await;
    parse_ok(&rig.call(json!({"prompt": "x"})).await);
    let rows = rig.rows().await;
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(r.call_kind, "image_generation");
    assert_eq!(r.credential_source, "platform");
    assert_eq!(r.provider, "openai");
    assert_eq!(r.model, "gpt-image-2.6");
    assert_eq!(
        (
            r.input_tokens,
            r.cache_read_tokens,
            r.cache_creation_tokens,
            r.output_tokens
        ),
        (100, 0, 0, 4000)
    );
    assert_eq!((r.image_input_tokens, r.image_output_tokens), (1000, 4000));
    assert_eq!(r.cost_micros, 128_500);
    assert_eq!(
        r.conversation_id.as_deref(),
        Some(rig.conversation.to_string().as_str())
    );
    assert_eq!(r.run_id, rig.run_id.to_string());
    // Counted in the existing totals and the quota.
    let platform = rig.usage(CredentialSource::Platform).await;
    assert_eq!((platform.calls, platform.cost_micros), (1, 128_500));
    assert_eq!(platform.input_tokens, 100);
    assert_eq!(platform.output_tokens, 4000);
    assert_eq!(
        rig.quota
            .state(rig.agent.tenant_id)
            .await
            .unwrap()
            .spent_micros,
        128_500
    );
}

#[tokio::test]
async fn tenant_image_usage_costs_zero_and_is_unpriced() {
    let rig = tenant_rig(false, 10_000_000).await;
    parse_ok(&rig.call(json!({"prompt": "x"})).await);
    let rows = rig.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].credential_source, "tenant");
    assert_eq!(rows[0].call_kind, "image_generation");
    assert_eq!(rows[0].cost_micros, 0);
    assert_eq!(rows[0].image_input_tokens, 1000);
    assert_eq!(
        rig.quota
            .state(rig.agent.tenant_id)
            .await
            .unwrap()
            .spent_micros,
        0
    );
}

#[tokio::test]
async fn every_attempt_with_usage_is_recorded_even_when_the_call_fails() {
    let rig = platform_rig().await;
    rig.images.push(err_outcome(
        ImageError::Timeout(Duration::from_secs(30)),
        vec![spec_usage(), spec_usage()],
    ));
    let out = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error);
    assert!(
        out.content.contains("timed out after 30s"),
        "{}",
        out.content
    );
    assert_eq!(rig.rows().await.len(), 2);
    assert!(rig.drive.uploads().is_empty());
}

// ----- 6.1 / 6.4 failures after the provider ----------------------------------

#[tokio::test]
async fn failed_drive_upload_keeps_usage_and_returns_the_workspace_path() {
    let rig = platform_rig().await;
    *rig.drive.upload_error.lock().unwrap() = Some(ToolError::Other(
        "Google Drive error 500: backend error".into(),
    ));
    let out = rig.call(json!({"prompt": "Mug"})).await;
    assert!(out.is_error);
    let path = format!("/workspace/images/{}/1-mug.png", rig.run_id);
    assert!(out.content.contains(&path), "{}", out.content);
    assert!(out.content.contains("upload"), "{}", out.content);
    assert_eq!(rig.execs()[0].0, path, "saved before the upload");
    assert_eq!(rig.rows().await.len(), 1, "usage recorded");
}

#[tokio::test]
async fn content_policy_refusal_is_a_tool_error_not_fatal() {
    let rig = platform_rig().await;
    rig.images.push(err_outcome(
        ImageError::Refused("moderation_blocked".into()),
        vec![],
    ));
    // `call` returns Ok(ToolOutput) (the loop continues), not ToolFatal.
    let out = rig
        .tool
        .call(&rig.ctx(), json!({"prompt": "x"}))
        .await
        .unwrap();
    assert!(out.is_error);
    assert_eq!(out.content, REFUSED);
    assert!(
        out.content
            .contains("the image request was refused by the provider's content policy")
    );
    assert!(rig.drive.uploads().is_empty());
    assert!(rig.execs().is_empty());
    // The agent can rephrase and try again.
    parse_ok(&rig.call(json!({"prompt": "y"})).await);
}

#[tokio::test]
async fn overload_after_retries_reports_unavailable_and_saves_nothing() {
    let rig = platform_rig().await;
    rig.images.push(err_outcome(
        ImageError::Provider(ProviderError::Transient {
            retry_after: None,
            message: "overloaded".into(),
        }),
        vec![],
    ));
    let out = rig.call(json!({"prompt": "x"})).await;
    assert!(out.is_error);
    assert_eq!(out.content, UNAVAILABLE);
    assert!(
        out.content
            .contains("image service temporarily unavailable")
    );
    assert!(rig.drive.uploads().is_empty());
    assert!(rig.execs().is_empty());
}

// ----- the real OpenAiImages against a local server --------------------------

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    authorization: String,
    content_type: String,
}

#[derive(Default)]
struct MockState {
    responses: Mutex<VecDeque<(u16, String)>>,
    seen: Mutex<Vec<Seen>>,
}

async fn mock_openai(responses: Vec<(u16, String)>) -> (String, Arc<MockState>) {
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, Uri};
    use axum::response::IntoResponse;

    async fn handle(
        State(s): State<Arc<MockState>>,
        uri: Uri,
        headers: HeaderMap,
    ) -> axum::response::Response {
        let h = |n: &str| {
            headers
                .get(n)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned()
        };
        s.seen.lock().unwrap().push(Seen {
            path: uri.path().to_owned(),
            authorization: h("authorization"),
            content_type: h("content-type"),
        });
        let (status, body) = s
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or((500, "{}".into()));
        (
            StatusCode::from_u16(status).unwrap(),
            [("content-type", "application/json")],
            body,
        )
            .into_response()
    }

    let state = Arc::new(MockState {
        responses: Mutex::new(responses.into()),
        seen: Mutex::new(Vec::new()),
    });
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), state)
}

fn ok_body() -> String {
    use base64::Engine as _;
    json!({
        "created": 1,
        "data": [{"b64_json": base64::engine::general_purpose::STANDARD.encode(PNG)}],
        "usage": {
            "input_tokens": 1100,
            "output_tokens": 4000,
            "input_tokens_details": {"text_tokens": 100, "image_tokens": 1000}
        }
    })
    .to_string()
}

fn real_tool(
    rig: &Rig,
    base: &str,
    key: &str,
    credential: Credential,
) -> GenerateImageTool<FakeDrive> {
    let client = OpenAiImages::new(key.into(), reqwest::Client::new())
        .with_base_url(base)
        .with_retry_policy(RetryPolicy::deterministic(
            2,
            Duration::from_millis(1),
            Duration::from_millis(5),
        ))
        .with_timeout(Duration::from_secs(20));
    GenerateImageTool::new(
        Arc::new(settings(matches!(credential, Credential::Platform))),
        Box::new(client),
        rig.drive.clone(),
        credential,
        rig.store.clone(),
        rig.quota.clone(),
    )
}

#[tokio::test]
async fn real_client_generates_edits_and_records_usage() {
    let rig = platform_rig().await;
    let (base, mock) = mock_openai(vec![(200, ok_body()), (200, ok_body())]).await;
    let tool = real_tool(&rig, &base, PLATFORM_KEY, Credential::Platform);

    let out = tool
        .call(&rig.ctx(), json!({"prompt": "a red bicycle"}))
        .await
        .unwrap();
    parse_ok(&out);
    assert_no_key(&out.content);
    rig.sandbox.push_exec(Ok(output(0, JPEG, b"")));
    let out = tool
        .call(
            &rig.ctx(),
            json!({"prompt": "make it blue", "input_images": ["/workspace/inbox/1/p.jpg"]}),
        )
        .await
        .unwrap();
    parse_ok(&out);

    let seen = mock.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].path, "/v1/images/generations");
    assert!(seen[0].content_type.starts_with("application/json"));
    assert_eq!(seen[1].path, "/v1/images/edits");
    assert!(seen[1].content_type.starts_with("multipart/form-data"));
    for s in &seen {
        assert_eq!(s.authorization, format!("Bearer {PLATFORM_KEY}"));
    }
    let uploads = rig.drive.uploads();
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0].1, PNG, "decoded b64_json");
    let rows = rig.rows().await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.cost_micros == 128_500));
}

#[tokio::test]
async fn real_client_overload_and_revoked_tenant_key() {
    let rig = tenant_rig(false, 10_000_000).await;
    let overloaded =
        json!({"error": {"message": "overloaded", "type": "server_error"}}).to_string();
    let revoked = json!({"error": {
        "message": format!("Incorrect API key provided: {TENANT_KEY}"),
        "type": "invalid_request_error",
        "code": "invalid_api_key"
    }})
    .to_string();
    let refused = json!({"error": {
        "message": "Your request was rejected by the safety system.",
        "type": "image_generation_user_error",
        "code": "moderation_blocked"
    }})
    .to_string();
    let (base, mock) = mock_openai(vec![
        (503, overloaded.clone()),
        (503, overloaded.clone()),
        (503, overloaded),
        (400, refused),
        (401, revoked),
    ])
    .await;
    let tool = real_tool(&rig, &base, TENANT_KEY, Credential::tenant(1, false));

    let out = tool.call(&rig.ctx(), json!({"prompt": "x"})).await.unwrap();
    assert!(out.is_error);
    assert_eq!(out.content, UNAVAILABLE);
    assert_eq!(mock.seen.lock().unwrap().len(), 3, "retried, then gave up");
    assert_eq!(
        rig.key_status().await,
        KeyStatus::Valid,
        "overload says nothing about the key"
    );

    let out = tool.call(&rig.ctx(), json!({"prompt": "x"})).await.unwrap();
    assert_eq!(out.content, REFUSED);

    let out = tool.call(&rig.ctx(), json!({"prompt": "x"})).await.unwrap();
    assert_eq!(out.content, TENANT_KEY_INVALID);
    assert_no_key(&out.content);
    assert_eq!(rig.key_status().await, KeyStatus::Invalid);
    assert_eq!(mock.seen.lock().unwrap().len(), 5);
    assert!(rig.drive.uploads().is_empty());
    assert!(rig.execs().is_empty());
}

// ----- Docker: symlink escape in a real sandbox -----------------------------

mod docker {
    use std::path::Path;
    use std::process::Command;
    use std::sync::Once;

    use agents_core::sandbox::{ExecRequest, NetworkMode};
    use agents_sandbox::{AssumeEgressIsolated, DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};

    use super::*;

    const TOOL_IMAGE: &str = "agents-tools:dev";
    const REQUIRE_DOCKER_ENV: &str = "AGENTS_TEST_REQUIRE_DOCKER";

    /// True when a Docker-backed test should return early (no engine);
    /// panics instead with `AGENTS_TEST_REQUIRE_DOCKER=1` (Lima).
    fn skip_without_docker() -> bool {
        let up = Command::new("docker")
            .args(["version", "--format", "{{.Server.Version}}"])
            .output()
            .is_ok_and(|o| o.status.success());
        if up {
            return false;
        }
        assert!(
            std::env::var(REQUIRE_DOCKER_ENV).as_deref() != Ok("1"),
            "no Docker engine reachable but {REQUIRE_DOCKER_ENV}=1"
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

    struct Cleanup(String, String);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let label = format!("label={LABEL_INSTANCE}={}", self.0);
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

    #[tokio::test]
    async fn symlink_escape_and_bad_format_are_refused_in_a_real_sandbox() {
        if skip_without_docker() {
            return;
        }
        ensure_tool_image();
        let prefix = format!("aig{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-aig-{prefix}");
        config.instance = prefix.clone();
        let _cleanup = Cleanup(prefix.clone(), config.network.clone());
        let sandbox: Arc<dyn ToolSandbox> = Arc::new(
            DockerToolSandbox::connect(config)
                .unwrap()
                .with_egress_probe(Arc::new(AssumeEgressIsolated)),
        );

        let mut rig = platform_rig().await;
        let mut agent = agent_spec(&format!("{prefix}-img"));
        agent.network = NetworkMode::None;
        agent.workspace_dir = data_dir
            .path()
            .join("agents")
            .join(agent.id.as_str())
            .join("workspace");
        rig.agent = agent.clone();
        rig.lazy = LazySandbox::new(sandbox, agent, rig.run_id, Duration::from_secs(60));

        let session = rig.lazy.session().await.unwrap();
        let setup = session
            .exec(
                ExecRequest::shell(
                    "mkdir -p /workspace/inbox/1 && ln -s /etc/passwd /workspace/link.png \
                     && printf '%%PDF-1.7 x' > /workspace/inbox/1/doc.pdf \
                     && printf '\\211PNG\\r\\n\\032\\nreal' > /workspace/inbox/1/ok.png",
                ),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert_eq!(
            setup.exit_code,
            Some(0),
            "{}",
            String::from_utf8_lossy(&setup.stderr)
        );

        let out = rig
            .call(json!({"prompt": "x", "input_images": ["/workspace/link.png"]}))
            .await;
        assert!(out.is_error);
        assert!(
            out.content.contains("outside /workspace"),
            "{}",
            out.content
        );
        assert!(
            !out.content.contains("root:"),
            "file content leaked: {}",
            out.content
        );

        let out = rig
            .call(json!({"prompt": "x", "input_images": ["/workspace/inbox/1/doc.pdf"]}))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("PNG, JPEG or WebP"), "{}", out.content);
        assert!(rig.images.calls().is_empty(), "provider called");

        // A real PNG goes through, and the result lands in the workspace.
        let out = rig
            .call(json!({"prompt": "x", "input_images": ["/workspace/inbox/1/ok.png"]}))
            .await;
        let v = parse_ok(&out);
        assert_eq!(
            rig.images.calls()[0].inputs[0].bytes,
            b"\x89PNG\r\n\x1a\nreal"
        );
        let saved = v["workspace_path"].as_str().unwrap().to_owned();
        let check = rig
            .lazy
            .session()
            .await
            .unwrap()
            .exec(
                ExecRequest::new(["cat", saved.as_str()]),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert_eq!(check.stdout, PNG);

        let Rig { lazy, .. } = rig;
        lazy.stop().await.unwrap();
    }
}
