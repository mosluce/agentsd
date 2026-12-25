//! Blind acceptance tests (platform-fixed-model) for the daemon: startup
//! checks of the platform model (model-provider 平台指定模型與 effort, 平台層
//! provider 設定; usage-metering 依價格表計算成本 "設定了多組單價") and the
//! monthly quota for agents that run on the platform model
//! (tenant-model-credentials 移除 OpenAI Key; usage-metering 每租戶月度額度).
//!
//! Startup runs the real `agentsd` binary with a controlled environment;
//! runtime uses `AgentRunner` with the production `TenantKeyResolver` and a
//! fake platform provider. All keys are fake.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agents_agent_loop::testing::{FakeProvider, text_response};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing, RunOutcome, RunResult,
    TenantKeyResolver,
};
use agents_core::agent::Effort;
use agents_core::config::{Config, PricingEntry, ProviderKind as ConfigKind};
use agents_core::sandbox::NetworkMode;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentSpec, PlatformModel, ResourceLimits, TenantId};
use agents_model::ProviderSet;
use agents_scheduler::{GateDecision, RunGate, SkipReason};
use agents_store::{
    AgentDefinition, CredentialSource, KeyProvider, MasterKey, NewModelKey, SecretString, Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agentsd::platform::PlatformGate;
use agentsd::runner::{AgentRunner, RunnerDeps};
use tokio::sync::watch;

const MASTER_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const FAKE_ANTHROPIC: &str = "sk-ant-test-FAKE-0123456789abcdef";

const PRICE: &str = "price.input_per_mtok_micros = 4000000\n\
    price.output_per_mtok_micros = 20000000\n\
    price.cache_write_per_mtok_micros = 5000000\n\
    price.cache_read_per_mtok_micros = 200000\n";

fn config_text(data: &str, provider_table: &str, extra: &str) -> String {
    format!(
        "data_dir = \"{data}\"\npublic_url = \"https://agents.example.com\"\n\
         [runtime_image]\nimage = \"x:1\"\n\
         [model_provider]\n{provider_table}{extra}"
    )
}

/// Runs `agentsd run` with `provider_table` (+ `extra` top-level text)
/// and returns (exit success or still running after a few seconds, output).
fn run_daemon(provider_table: &str, extra: &str, anthropic_key: Option<&str>) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let path = dir.path().join("agents.toml");
    std::fs::write(
        &path,
        config_text(&data.display().to_string(), provider_table, extra),
    )
    .unwrap();
    let log = dir.path().join("out.log");
    let f = std::fs::File::create(&log).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(&path).arg("run");
    for k in [
        "AGENTS_CONFIG",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
        "DISCORD_CLIENT_SECRET",
        "GOOGLE_CLIENT_SECRET",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("AGENTS_MASTER_KEY", MASTER_KEY)
        .env(
            "AGENTS_LINK_SIGNING_KEY",
            "fake-link-signing-key-0123456789",
        )
        .env("NO_COLOR", "1")
        .env("DOCKER_HOST", "unix:///nonexistent/pfm-docker.sock");
    if let Some(k) = anthropic_key {
        cmd.env("ANTHROPIC_API_KEY", k);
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

fn parse(provider_table: &str, extra: &str) -> Result<Config, String> {
    Config::parse(&config_text("/var/lib/agents", provider_table, extra))
}

// ----- startup checks ----------------------------------------------------------

/// model-provider "設定平台模型": a known Claude model with a price passes
/// the platform-model check, and its model/effort/price are what the
/// platform uses.
#[test]
fn valid_platform_model_passes_the_check() {
    let cfg = parse(
        &format!(
            "kind = \"bedrock\"\nregion = \"us-east-1\"\nmodel = \"claude-sonnet-5\"\n\
             effort = \"medium\"\n{PRICE}"
        ),
        "",
    )
    .unwrap();
    agentsd::app::check_platform_model(&cfg).unwrap();
    assert_eq!(
        cfg.platform_model(),
        PlatformModel {
            model: "claude-sonnet-5".into(),
            effort: Effort::Medium
        }
    );
    let pricing = cfg.platform_pricing();
    assert_eq!(pricing.len(), 1, "only the platform model's price");
    assert_eq!(pricing[0].model, "claude-sonnet-5");
    assert_eq!(pricing[0].provider, ConfigKind::Bedrock);
}

/// model-provider "平台模型不在目錄中".
#[test]
fn unknown_platform_model_refuses_to_start() {
    let (ok, out) = run_daemon(
        &format!("kind = \"anthropic\"\nmodel = \"claude-imaginary-9\"\n{PRICE}"),
        "",
        Some(FAKE_ANTHROPIC),
    );
    assert!(!ok, "must refuse to start:\n{out}");
    assert!(
        out.contains("claude-imaginary-9"),
        "names the model:\n{out}"
    );
    assert!(out.contains("model"), "{out}");
}

/// model-provider "平台模型不屬於平台 provider 的家族".
#[test]
fn openai_platform_model_with_anthropic_provider_refuses_to_start() {
    let (ok, out) = run_daemon(
        &format!("kind = \"anthropic\"\nmodel = \"gpt-6.1-sol\"\n{PRICE}"),
        "",
        Some(FAKE_ANTHROPIC),
    );
    assert!(!ok, "must refuse to start:\n{out}");
    assert!(out.contains("gpt-6.1-sol"), "{out}");
    assert!(out.contains("anthropic"), "names the provider:\n{out}");
    // And the check itself (no binary).
    let cfg = parse(
        &format!("kind = \"anthropic\"\nmodel = \"gpt-6.1-sol\"\n{PRICE}"),
        "",
    );
    if let Ok(cfg) = cfg {
        assert!(agentsd::app::check_platform_model(&cfg).is_err());
    }
}

/// model-provider "平台模型沒有單價".
#[test]
fn platform_model_without_price_refuses_to_start() {
    let (ok, out) = run_daemon(
        "kind = \"anthropic\"\nmodel = \"claude-sonnet-5\"\n",
        "",
        Some(FAKE_ANTHROPIC),
    );
    assert!(!ok, "must refuse to start:\n{out}");
    assert!(out.contains("price"), "points at the missing price:\n{out}");
}

/// usage-metering "設定了多組單價": the legacy `[[pricing]]` table is refused
/// with a hint that only the platform model's price is needed.
#[test]
fn legacy_pricing_table_refuses_to_start() {
    let legacy = "\n[[pricing]]\nprovider = \"anthropic\"\nmodel = \"claude-opus-5-5\"\n\
        input_per_mtok_micros = 1\noutput_per_mtok_micros = 2\n\
        cache_write_per_mtok_micros = 3\ncache_read_per_mtok_micros = 4\n\
        [[pricing]]\nprovider = \"anthropic\"\nmodel = \"claude-sonnet-5\"\n\
        input_per_mtok_micros = 1\noutput_per_mtok_micros = 2\n\
        cache_write_per_mtok_micros = 3\ncache_read_per_mtok_micros = 4\n";
    let (ok, out) = run_daemon(
        &format!("kind = \"anthropic\"\nmodel = \"claude-sonnet-5\"\n{PRICE}"),
        legacy,
        Some(FAKE_ANTHROPIC),
    );
    assert!(!ok, "must refuse to start:\n{out}");
    assert!(out.contains("pricing"), "{out}");
    assert!(
        out.contains("model_provider.price"),
        "explains where the one price goes:\n{out}"
    );
}

/// model-provider "缺少 provider 憑證".
#[test]
fn missing_platform_credentials_refuse_to_start() {
    let (ok, out) = run_daemon(
        &format!("kind = \"anthropic\"\nmodel = \"claude-sonnet-5\"\n{PRICE}"),
        "",
        None,
    );
    assert!(!ok, "must refuse to start:\n{out}");
    assert!(
        out.contains("ANTHROPIC_API_KEY"),
        "names the variable:\n{out}"
    );
}

// ----- runtime: quota for agents on the platform model ---------------------------

const CLAUDE: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6.1-sol";
const PLATFORM: &str = "claude-sonnet-5";
const MASTER: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";

fn def(slug: &str, model: &str, effort: Effort) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: model.into(),
        effort,
        network: NetworkMode::None,
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    store: Store,
    directory: Arc<AgentDirectory>,
    runner: Arc<AgentRunner>,
    quota: Arc<QuotaTracker>,
    resolver: Arc<TenantKeyResolver>,
    platform: FakeProvider,
    _shutdown: watch::Sender<bool>,
    tenant: TenantId,
}

impl Rig {
    async fn new(quota: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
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
        let quota = Arc::new(QuotaTracker::new(store.clone(), quota));
        let platform = FakeProvider::new();
        let resolver = Arc::new(
            TenantKeyResolver::new(
                store.clone(),
                MasterKey::from_base64(MASTER).unwrap(),
                ProviderSet::single(Arc::new(platform.clone())),
                agents_model::shared_http_client(),
            )
            // Never reached in these tests; keeps tenant keys off the internet.
            .with_anthropic_base_url("http://127.0.0.1:9".to_owned())
            .with_openai_base_url("http://127.0.0.1:9".to_owned()),
        );
        let (shutdown, shutdown_rx) = watch::channel(false);
        let agent_loop = AgentLoop::with_resolver(
            resolver.clone(),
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
                run_timeout: Duration::from_secs(30),
                ..LoopLimits::default()
            },
        )
        .with_platform_model(PlatformModel {
            model: PLATFORM.into(),
            effort: Effort::Medium,
        });
        let runner = AgentRunner::new(RunnerDeps {
            agent_loop,
            store: store.clone(),
            directory: directory.clone(),
            quota: quota.clone(),
            limiter: Arc::new(RunLimiter::new(store.clone(), 10, 10)),
            sandbox: Arc::new(FakeToolSandbox::new()),
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
            image_generation: None,
            sandbox_tools: agents_agent_loop::tools::sandbox_tools(),
            shutdown: shutdown_rx,
        });
        Self {
            _dir: dir,
            store,
            directory,
            runner,
            quota,
            resolver,
            platform,
            _shutdown: shutdown,
            tenant,
        }
    }

    async fn agent(&self, slug: &str, model: &str, effort: Effort) -> AgentSpec {
        self.directory
            .create(self.tenant, def(slug, model, effort))
            .await
            .unwrap()
    }

    async fn set_key(&self, provider: KeyProvider) {
        self.store
            .tenant(self.tenant)
            .set_model_key(
                &MasterKey::from_base64(MASTER).unwrap(),
                &NewModelKey {
                    provider,
                    key: SecretString::new("sk-test-FAKE-0123456789abcdef"),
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

    fn gate(&self) -> PlatformGate {
        PlatformGate {
            store: self.store.clone(),
            directory: self.directory.clone(),
            quota: self.quota.clone(),
            resolver: self.resolver.clone(),
        }
    }
}

/// tenant-model-credentials "移除 OpenAI Key" / "兩邊都沒有 OpenAI 憑證":
/// through the runner, an agent saved with `gpt-6.1-sol` and no OpenAI key
/// answers on the platform model and its cost counts toward the quota.
#[tokio::test]
async fn openai_agent_without_key_runs_on_platform_and_counts_toward_quota() {
    let rig = Rig::new(1_000_000_000).await;
    let agent = rig.agent("gpt", GPT, Effort::High).await;
    rig.platform.push_response(text_response("platform answer"));

    let out = rig.run(&agent, "hi").await;

    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "platform answer".into(),
            incomplete: false
        }
    );
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));
    let reqs = rig.platform.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].model, PLATFORM);
    assert_eq!(reqs[0].effort.as_deref(), Some("medium"));
    // 100 in * $4/M + 10 out * $20/M = 600 micro-USD.
    assert_eq!(rig.quota.state(rig.tenant).await.unwrap().spent_micros, 600);
}

/// Quota gating (usage-metering 每租戶月度額度, agent-runtime 超過月度額度不開始
/// 執行): an agent without a key for its model's family — even one saved with
/// an OpenAI model — is blocked when the quota is used up, in chat and for
/// schedules; an agent whose family has a tenant key is not.
#[tokio::test]
async fn exhausted_quota_blocks_platform_model_runs_even_for_openai_agents() {
    let rig = Rig::new(0).await;
    let gpt = rig.agent("gpt", GPT, Effort::High).await;
    let claude = rig.agent("claude", CLAUDE, Effort::Max).await;
    assert!(rig.quota.exhausted(rig.tenant).await);

    rig.platform.push_response(text_response("never"));
    for a in [&gpt, &claude] {
        let out = rig.run(a, "hi").await;
        assert!(
            matches!(out.result, RunResult::QuotaExhausted { .. }),
            "{}: {:?}",
            a.id,
            out.result
        );
    }
    assert_eq!(rig.platform.request_count(), 0, "no model call");

    let gate = rig.gate();
    assert_eq!(
        gate.check(rig.tenant, gpt.key).await,
        GateDecision::Skip(SkipReason::Quota)
    );
    assert_eq!(
        gate.check(rig.tenant, claude.key).await,
        GateDecision::Skip(SkipReason::Quota)
    );

    // An Anthropic key: the Claude agent uses it, the quota does not apply;
    // the OpenAI agent still runs on the platform model and stays blocked.
    rig.set_key(KeyProvider::Anthropic).await;
    assert_eq!(gate.check(rig.tenant, claude.key).await, GateDecision::Run);
    assert_eq!(
        gate.check(rig.tenant, gpt.key).await,
        GateDecision::Skip(SkipReason::Quota)
    );
    let out = rig.run(&gpt, "hi").await;
    assert!(
        matches!(out.result, RunResult::QuotaExhausted { .. }),
        "{:?}",
        out.result
    );
}
