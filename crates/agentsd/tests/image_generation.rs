//! image-generation 7.1 – 7.3: which runs get `generate_image` (over the
//! real store, directory, runner and image generation; fake model provider
//! and tool sandbox), what the system prompt says about it, and the
//! end-to-end "Drive not connected" path against a mock OpenAI Images
//! server (spec "生圖工具的提供條件", "Agent 知道自己能否生圖",
//! "未授權 Drive 時引導串接").

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_agent_loop::{AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing};
use agents_connector_gdrive::{Gdrive, GdriveSettings, GoogleEndpoints};
use agents_core::agent::Effort;
use agents_core::channel::InboundRoute;
use agents_core::config::{ImagePrices, PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::image::IMAGE_TOOL_NAME;
use agents_core::sandbox::NetworkMode;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentSpec, ResourceLimits, TenantId};
use agents_model::{CreateOutcome, MessagesRequest, ModelProvider, ProviderKind};
use agents_store::{
    AgentDefinition, CredentialSource, KeyProvider, MasterKey, NewModelKey, SecretString, Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agents_tool_image::{ImageGeneration, ImageGenerationDeps, ImageSettings};
use agentsd::runner::{AgentRunner, RunKind, RunnerDeps};
use agentsd::schedule_tools::ChatOrigin;
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::watch;

const MODEL: &str = "claude-opus-5-5";
const OWNER: &str = "owner-1";
const TENANT_KEY: &str = "sk-proj-TENANTFAKEKEY0123456789abcd";
const PLATFORM_KEY: &str = "sk-proj-PLATFORMFAKEKEY0123456789ab";
/// The agent's display name, which the Drive hint must name.
const PAINTER: &str = "小畫家";

fn pricing() -> Pricing {
    Pricing::new(vec![PricingEntry {
        provider: ConfigProviderKind::Anthropic,
        model: MODEL.into(),
        input_per_mtok_micros: 4_000_000,
        output_per_mtok_micros: 20_000_000,
        cache_write_per_mtok_micros: 5_000_000,
        cache_read_per_mtok_micros: 200_000,
    }])
}

fn master() -> MasterKey {
    MasterKey::from_bytes(&[7u8; 32]).unwrap()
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

fn def(slug: &str, name: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: name.into(),
        model: MODEL.into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: format!("You are {name}."),
        // No connectors: the agent has not enabled (or connected) Drive.
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

fn chat() -> RunKind {
    RunKind::Chat(ChatOrigin {
        requester: OWNER.into(),
        channel_kind: "discord".into(),
        guild_id: Some("guild-1".into()),
        channel_id: "chan-1".into(),
        thread_id: "thread-1".into(),
        route: InboundRoute::Bound,
        requester_name: Some("Ada".into()),
        source_excerpt: Some("畫一張生日卡片".into()),
    })
}

fn target() -> ConversationTarget {
    ConversationTarget::Continue {
        channel_kind: "discord".into(),
        conversation_key: "thread-1".into(),
    }
}

/// A provider that turns the agent's image toggle on during its first
/// call (an "in-progress run"), then answers from the script.
struct TogglingProvider {
    inner: FakeProvider,
    store: Store,
    agent: Mutex<Option<AgentSpec>>,
    toggled: AtomicBool,
}

#[async_trait]
impl ModelProvider for TogglingProvider {
    fn kind(&self) -> ProviderKind {
        self.inner.kind()
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        let agent = self.agent.lock().unwrap().clone();
        if let Some(agent) = agent
            && !self.toggled.swap(true, Ordering::SeqCst)
        {
            assert!(
                self.store
                    .tenant(agent.tenant_id)
                    .set_image_generation_enabled(agent.key, true)
                    .await
                    .unwrap()
            );
        }
        self.inner.create(req).await
    }
}

/// How the rig's platform is set up.
#[derive(Clone)]
struct Platform {
    /// The operator configured `[google]` (Drive).
    drive: bool,
    /// The platform image key (`[image_generation] platform = true`).
    platform_key: bool,
    /// `[model_provider.openai] base_url` override (the mock server).
    openai_base_url: Option<String>,
}

impl Platform {
    fn drive_only() -> Self {
        Self {
            drive: true,
            platform_key: false,
            openai_base_url: None,
        }
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    db_path: std::path::PathBuf,
    store: Store,
    runner: Arc<AgentRunner>,
    provider: FakeProvider,
    toggling: Arc<TogglingProvider>,
    _shutdown: watch::Sender<bool>,
    tenant: TenantId,
    painter: AgentSpec,
}

impl Rig {
    async fn new(platform: Platform) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("agents.db");
        let store = Store::open(&db_path).await.unwrap();
        let tenant = store.operator().create_tenant("A", OWNER).await.unwrap().id;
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
        let painter = directory
            .create(tenant, def("painter", PAINTER))
            .await
            .unwrap();
        let provider = FakeProvider::new();
        let toggling = Arc::new(TogglingProvider {
            inner: provider.clone(),
            store: store.clone(),
            agent: Mutex::new(None),
            toggled: AtomicBool::new(false),
        });
        let quota = Arc::new(QuotaTracker::new(store.clone(), 50_000_000));
        let image_generation = platform.drive.then(|| {
            let gdrive = Gdrive::new(
                GdriveSettings {
                    public_url: url::Url::parse("https://agents.example").unwrap(),
                    client_id: "cid".into(),
                    client_secret: SecretString::new("secret"),
                    api_key: "api".into(),
                    project_number: "1".into(),
                    link_signing_key: SecretString::new("link-key-0123456789abcdef0123456789"),
                    master_key: master(),
                    // Never contacted: the agent has not connected Drive.
                    endpoints: GoogleEndpoints::under(
                        &url::Url::parse("http://127.0.0.1:1/").unwrap(),
                    ),
                    link_ttl: Duration::from_secs(600),
                    max_file_bytes: 1024 * 1024,
                    max_read_chars: agents_connector_gdrive::GdriveSettings::DEFAULT_MAX_READ_CHARS,
                    http_timeout: Duration::from_secs(5),
                },
                store.clone(),
            )
            .unwrap();
            Arc::new(ImageGeneration::new(ImageGenerationDeps {
                settings: ImageSettings {
                    model: agents_core::image::DEFAULT_IMAGE_MODEL.into(),
                    timeout: Duration::from_secs(30),
                    max_input_images: 4,
                    max_input_image_bytes: 1024 * 1024,
                    platform_prices: platform.platform_key.then(prices),
                    openai_base_url: platform.openai_base_url.clone(),
                },
                platform_key: platform.platform_key.then(|| PLATFORM_KEY.to_owned()),
                gdrive: gdrive.connector(),
                store: store.clone(),
                master_key: master(),
                quota: quota.clone(),
                http: reqwest::Client::new(),
            }))
        });
        let (shutdown, shutdown_rx) = watch::channel(false);
        let runner = AgentRunner::new(RunnerDeps {
            agent_loop: AgentLoop::new(
                toggling.clone(),
                store.clone(),
                pricing(),
                LoopLimits {
                    run_timeout: Duration::from_secs(30),
                    ..LoopLimits::default()
                },
            ),
            store: store.clone(),
            directory,
            quota,
            limiter: Arc::new(RunLimiter::new(store.clone(), 4, 4)),
            sandbox: Arc::new(FakeToolSandbox::new()),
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
            runner,
            provider,
            toggling,
            _shutdown: shutdown,
            tenant,
            painter,
        }
    }

    async fn set_toggle(&self, on: bool) {
        assert!(
            self.store
                .tenant(self.tenant)
                .set_image_generation_enabled(self.painter.key, on)
                .await
                .unwrap()
        );
    }

    async fn add_tenant_openai_key(&self) {
        self.store
            .tenant(self.tenant)
            .set_model_key(
                &master(),
                &NewModelKey {
                    provider: KeyProvider::OpenAi,
                    key: SecretString::new(TENANT_KEY),
                    created_by: OWNER.into(),
                },
            )
            .await
            .unwrap();
    }

    async fn tool_names(&self, kind: &RunKind) -> Vec<String> {
        self.runner
            .tools_for(&self.painter, kind)
            .await
            .iter()
            .map(|t| t.name().to_owned())
            .collect()
    }

    /// Whether chat and scheduled runs are offered `generate_image`
    /// (asserting they agree).
    async fn offered(&self) -> bool {
        let chat = self
            .tool_names(&chat())
            .await
            .contains(&IMAGE_TOOL_NAME.to_owned());
        let scheduled = self
            .tool_names(&RunKind::Scheduled)
            .await
            .contains(&IMAGE_TOOL_NAME.to_owned());
        assert_eq!(chat, scheduled, "chat and scheduled runs agree");
        chat
    }

    async fn run_chat(&self, text: &str) {
        let outcome = self
            .runner
            .run_as(
                &self.painter,
                target(),
                text.into(),
                MessageContext::default(),
                chat(),
            )
            .await;
        assert!(
            matches!(outcome.result, agents_agent_loop::RunResult::Reply { .. }),
            "{:?}",
            outcome.result
        );
    }

    async fn image_usage_rows(&self) -> i64 {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", self.db_path.display()))
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM model_usage WHERE call_kind = 'image_generation'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        n
    }
}

fn tool_names_of(req: &MessagesRequest) -> Vec<String> {
    req.tools
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect()
}

fn system_text(req: &MessagesRequest) -> String {
    req.system
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

// ----- 7.1 which runs get the tool --------------------------------------------

/// Spec "新 Agent 預設不能生圖": a new agent's toggle is off, so no run
/// gets the tool, even with every credential available.
#[tokio::test]
async fn new_agent_cannot_generate_images_by_default() {
    let rig = Rig::new(Platform {
        drive: true,
        platform_key: true,
        openai_base_url: None,
    })
    .await;
    rig.add_tenant_openai_key().await;
    assert_eq!(
        rig.store
            .tenant(rig.tenant)
            .image_generation_enabled(rig.painter.key)
            .await
            .unwrap(),
        Some(false)
    );
    assert!(!rig.offered().await);
}

/// Spec "開關開啟但沒有任何憑證": toggle on, no tenant OpenAI key and no
/// platform image key: no tool.
#[tokio::test]
async fn toggle_on_without_any_credential_offers_nothing() {
    let rig = Rig::new(Platform::drive_only()).await;
    rig.set_toggle(true).await;
    assert!(!rig.offered().await);
}

/// Spec "只有平台生圖可用": toggle on, no tenant key, platform image key
/// configured: offered.
#[tokio::test]
async fn platform_image_key_alone_offers_the_tool() {
    let rig = Rig::new(Platform {
        drive: true,
        platform_key: true,
        openai_base_url: None,
    })
    .await;
    rig.set_toggle(true).await;
    assert!(rig.offered().await);
}

/// A tenant OpenAI key alone (no platform image key) also offers it.
#[tokio::test]
async fn tenant_openai_key_alone_offers_the_tool() {
    let rig = Rig::new(Platform::drive_only()).await;
    rig.set_toggle(true).await;
    assert!(!rig.offered().await);
    rig.add_tenant_openai_key().await;
    assert!(rig.offered().await);
    // Turning the toggle off again removes it.
    rig.set_toggle(false).await;
    assert!(!rig.offered().await);
}

/// Spec "平台未啟用 Google Drive": toggle on and a tenant OpenAI key, but
/// the platform has no Drive (so no image generation was wired): no tool.
#[tokio::test]
async fn platform_without_drive_offers_nothing() {
    let rig = Rig::new(Platform {
        drive: false,
        platform_key: true,
        openai_base_url: None,
    })
    .await;
    rig.add_tenant_openai_key().await;
    rig.set_toggle(true).await;
    assert!(!rig.offered().await);
}

/// Spec "未授權 Drive 仍提供工具": the agent neither enabled the gdrive
/// connector nor connected Drive, yet the tool is offered.
#[tokio::test]
async fn agent_without_drive_still_gets_the_tool() {
    let rig = Rig::new(Platform {
        drive: true,
        platform_key: true,
        openai_base_url: None,
    })
    .await;
    assert!(
        !rig.painter
            .has_connector(agents_connector_gdrive::CONNECTOR_ID)
    );
    rig.set_toggle(true).await;
    let names = rig.tool_names(&chat()).await;
    assert!(names.contains(&IMAGE_TOOL_NAME.to_owned()), "{names:?}");
    // No Drive tools come with it.
    assert!(!names.iter().any(|n| n.starts_with("gdrive_")), "{names:?}");
}

/// A toggle that cannot be read is off (logged), whatever the credentials.
#[tokio::test]
async fn unreadable_toggle_offers_nothing() {
    let rig = Rig::new(Platform {
        drive: true,
        platform_key: true,
        openai_base_url: None,
    })
    .await;
    rig.set_toggle(true).await;
    assert!(rig.offered().await);
    // An agent the store does not know (deleted meanwhile): `None` => off.
    let mut ghost = rig.painter.clone();
    ghost.key = agents_core::AgentKey::random();
    let names: Vec<String> = rig
        .runner
        .tools_for(&ghost, &RunKind::Scheduled)
        .await
        .iter()
        .map(|t| t.name().to_owned())
        .collect();
    assert!(!names.contains(&IMAGE_TOOL_NAME.to_owned()), "{names:?}");
}

/// Spec "開啟後下一次執行生效": turning the toggle on while a run is in
/// progress does not change that run (tools and prompt are decided when it
/// starts); the next run gets the tool and the image section.
#[tokio::test]
async fn toggle_applies_from_the_next_run() {
    let rig = Rig::new(Platform {
        drive: true,
        platform_key: true,
        openai_base_url: None,
    })
    .await;
    *rig.toggling.agent.lock().unwrap() = Some(rig.painter.clone());
    // Run 1: the toggle is turned on during its first model call; it makes
    // a second call after a tool round.
    rig.provider.push_response(tool_use_response(&[(
        "t1",
        "bash",
        json!({"command": "echo hi"}),
    )]));
    rig.provider.push_response(text_response("done"));
    rig.run_chat("hello").await;
    assert!(rig.toggling.toggled.load(Ordering::SeqCst));
    let first = rig.provider.requests();
    assert_eq!(first.len(), 2);
    for req in &first {
        assert!(
            !tool_names_of(req).contains(&IMAGE_TOOL_NAME.to_owned()),
            "in-progress run unchanged"
        );
        assert!(!system_text(req).contains("# Image generation"));
    }

    // Run 2: offered, and the system prompt says so.
    rig.provider.push_response(text_response("sure"));
    rig.run_chat("can you draw?").await;
    let req = rig.provider.requests().pop().unwrap();
    assert!(tool_names_of(&req).contains(&IMAGE_TOOL_NAME.to_owned()));
    let system = system_text(&req);
    assert!(system.contains("# Image generation"), "{system}");
    assert!(system.contains("`generate_image`"), "{system}");
}

// ----- 7.2 the system prompt follows the tools ---------------------------------

/// Spec "未提供工具時不提及生圖": toggle off and the user asks "你能幫我畫
/// 圖嗎": the system prompt says nothing about image generation and no
/// image tool is callable.
#[tokio::test]
async fn prompt_does_not_mention_images_without_the_tool() {
    let rig = Rig::new(Platform {
        drive: true,
        platform_key: true,
        openai_base_url: None,
    })
    .await;
    rig.provider.push_response(text_response("我沒辦法畫圖。"));
    rig.run_chat("你能幫我畫圖嗎").await;
    let req = rig.provider.requests().pop().unwrap();
    assert!(!tool_names_of(&req).contains(&IMAGE_TOOL_NAME.to_owned()));
    let system = system_text(&req).to_lowercase();
    assert!(!system.contains("image"), "{system}");
    assert!(!system.contains("generate_image"), "{system}");
    assert!(!system.contains("draw"), "{system}");
}

// ----- 7.3 Drive not connected, end to end ---------------------------------------

/// A mock OpenAI Images server that counts every request.
async fn mock_openai() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = axum::Router::new().fallback(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "unexpected image request",
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), hits)
}

/// The text of the tool result for `tool_use_id` in `req`'s messages.
fn tool_result(req: &MessagesRequest, tool_use_id: &str) -> (String, bool) {
    for msg in &req.messages {
        let Some(blocks) = msg["content"].as_array() else {
            continue;
        };
        for b in blocks {
            if b["type"] == "tool_result" && b["tool_use_id"] == tool_use_id {
                let text = match &b["content"] {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    other => other.to_string(),
                };
                return (text, b["is_error"].as_bool().unwrap_or(false));
            }
        }
    }
    panic!("no tool result for {tool_use_id}");
}

/// Spec "未授權 Drive 時要求生圖": toggle on, platform image key, the agent
/// has not connected Drive; the user asks for a birthday card. The tool
/// returns the console hint naming "<agent> Google 服務" (no URL, no slash
/// command), the Images API is never called and no image usage is
/// recorded; the run goes on and the agent replies.
#[tokio::test]
async fn drive_not_connected_returns_the_console_hint_and_spends_nothing() {
    let (base, hits) = mock_openai().await;
    let rig = Rig::new(Platform {
        drive: true,
        platform_key: true,
        openai_base_url: Some(base),
    })
    .await;
    rig.set_toggle(true).await;
    rig.provider.push_response(tool_use_response(&[(
        "img1",
        IMAGE_TOOL_NAME,
        json!({"prompt": "a birthday card with balloons"}),
    )]));
    rig.provider
        .push_response(text_response("請先在 console 連接 Google Drive。"));
    rig.run_chat("畫一張生日卡片").await;

    let requests = rig.provider.requests();
    assert_eq!(requests.len(), 2, "the run continued after the tool error");
    assert!(tool_names_of(&requests[0]).contains(&IMAGE_TOOL_NAME.to_owned()));
    assert!(system_text(&requests[0]).contains("# Image generation"));

    let (text, is_error) = tool_result(&requests[1], "img1");
    assert!(is_error, "{text}");
    assert!(text.contains(&format!("{PAINTER} Google 服務")), "{text}");
    assert!(text.contains("Google Drive"), "{text}");
    assert!(!text.contains("http"), "no URL: {text}");
    assert!(!text.contains("://"), "no URL: {text}");
    assert!(
        !text.split_whitespace().any(|w| w.starts_with('/')),
        "no slash command: {text}"
    );
    assert!(
        !text.contains(PLATFORM_KEY) && !text.contains("sk-"),
        "{text}"
    );

    assert_eq!(hits.load(Ordering::SeqCst), 0, "no image request");
    assert_eq!(rig.image_usage_rows().await, 0, "no image usage rows");
    let usage = rig
        .store
        .tenant(rig.tenant)
        .month_usage_by_source(chrono::Utc::now(), CredentialSource::Platform)
        .await
        .unwrap();
    // Only the two chat model calls were metered.
    assert_eq!(usage.calls, 2);
}
