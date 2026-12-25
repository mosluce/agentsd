//! tenant-byok-providers 3.3 / 3.4 at the runner level: the monthly quota
//! only applies to runs with platform credentials (agent-runtime
//! "額度用盡時使用租戶 Key 的 Agent", "額度用盡時排程到期"), and tenant-key
//! credential failures get their own user-facing texts and mark the key
//! invalid (tenant-model-credentials "Key 被撤銷", "租戶的 provider 帳戶額度用盡").

use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing, ProviderResolver,
    ResolvedProvider, RunOutcome, RunResult, TenantKeyRef,
};
use agents_core::agent::Effort;
use agents_core::config::{PricingEntry, ProviderKind as ConfigKind};
use agents_core::sandbox::NetworkMode;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentSpec, ResourceLimits, TenantId};
use agents_model::{ModelFamily, ProviderError, ProviderKind, model_family};
use agents_scheduler::{GateDecision, RunGate, SkipReason};
use agents_store::{
    AgentDefinition, CredentialSource, KeyProvider, KeyStatus, MasterKey, NewModelKey,
    SecretString, Store, StoreError,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agentsd::messages;
use agentsd::platform::PlatformGate;
use agentsd::runner::{AgentRunner, RunnerDeps};
use async_trait::async_trait;
use tokio::sync::watch;

const CLAUDE: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6.1-sol";
const MASTER: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";

/// Claude: the platform provider. OpenAI: the tenant's key when one is
/// registered (served by a fake), otherwise unavailable.
struct TestResolver {
    store: Store,
    platform: FakeProvider,
    tenant_openai: FakeProvider,
}

impl TestResolver {
    async fn tenant_key(&self, tenant: TenantId) -> Result<Option<TenantKeyRef>, StoreError> {
        Ok(self
            .store
            .tenant(tenant)
            .model_key(KeyProvider::OpenAi)
            .await?
            .map(|k| TenantKeyRef {
                provider: KeyProvider::OpenAi,
                version: k.version,
                marked_invalid: k.status == KeyStatus::Invalid,
            }))
    }
}

#[async_trait]
impl ProviderResolver for TestResolver {
    async fn resolve(
        &self,
        tenant: TenantId,
        model: &str,
    ) -> Result<Option<ResolvedProvider>, StoreError> {
        Ok(match model_family(model) {
            Some(ModelFamily::Claude) => Some(ResolvedProvider {
                provider: Arc::new(self.platform.clone()),
                source: CredentialSource::Platform,
                key: None,
            }),
            Some(ModelFamily::OpenAi) => {
                self.tenant_key(tenant).await?.map(|key| ResolvedProvider {
                    provider: Arc::new(self.tenant_openai.clone()),
                    source: CredentialSource::Tenant,
                    key: Some(key),
                })
            }
            None => None,
        })
    }

    async fn planned_source(
        &self,
        tenant: TenantId,
        model: &str,
    ) -> Result<Option<CredentialSource>, StoreError> {
        Ok(self.resolve(tenant, model).await?.map(|r| r.source))
    }

    fn platform_kind(&self, family: ModelFamily) -> Option<ProviderKind> {
        (family == ModelFamily::Claude).then_some(ProviderKind::Anthropic)
    }

    fn platform(&self, family: ModelFamily) -> Option<ResolvedProvider> {
        (family == ModelFamily::Claude).then(|| ResolvedProvider {
            provider: Arc::new(self.platform.clone()),
            source: CredentialSource::Platform,
            key: None,
        })
    }
}

fn def(slug: &str, model: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: model.into(),
        effort: Effort::Medium,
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
    resolver: Arc<TestResolver>,
    _shutdown: watch::Sender<bool>,
    tenant: TenantId,
}

impl Rig {
    /// A tenant whose monthly quota (`quota` micro-USD) applies.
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
        let resolver = Arc::new(TestResolver {
            store: store.clone(),
            platform: FakeProvider::new(),
            tenant_openai: FakeProvider::with_kind(ProviderKind::OpenAi),
        });
        let (shutdown, shutdown_rx) = watch::channel(false);
        let runner = AgentRunner::new(RunnerDeps {
            agent_loop: AgentLoop::with_resolver(
                resolver.clone(),
                store.clone(),
                Pricing::new(vec![PricingEntry {
                    provider: ConfigKind::Anthropic,
                    model: CLAUDE.into(),
                    input_per_mtok_micros: 4_000_000,
                    output_per_mtok_micros: 20_000_000,
                    cache_write_per_mtok_micros: 5_000_000,
                    cache_read_per_mtok_micros: 200_000,
                }]),
                LoopLimits {
                    run_timeout: Duration::from_secs(30),
                    ..LoopLimits::default()
                },
            ),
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
            _shutdown: shutdown,
            tenant,
        }
    }

    async fn agent(&self, slug: &str, model: &str) -> AgentSpec {
        self.directory
            .create(self.tenant, def(slug, model))
            .await
            .unwrap()
    }

    async fn register_openai_key(&self) {
        self.store
            .tenant(self.tenant)
            .set_model_key(
                &MasterKey::from_base64(MASTER).unwrap(),
                &NewModelKey {
                    provider: KeyProvider::OpenAi,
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

    async fn key_status(&self) -> KeyStatus {
        self.store
            .tenant(self.tenant)
            .model_key(KeyProvider::OpenAi)
            .await
            .unwrap()
            .unwrap()
            .status
    }
}

/// agent-runtime "額度用盡時使用租戶 Key 的 Agent" and "額度已用盡時收到訊息".
#[tokio::test]
async fn exhausted_quota_blocks_platform_runs_only() {
    // A quota of 0: used up from the start.
    let rig = Rig::new(0).await;
    rig.register_openai_key().await;
    let byok = rig.agent("byok", GPT).await;
    let platform = rig.agent("plat", CLAUDE).await;
    assert!(rig.quota.exhausted(rig.tenant).await);

    rig.resolver
        .tenant_openai
        .push_response(text_response("answered with the workspace key"));
    let out = rig.run(&byok, "hi").await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "answered with the workspace key".into(),
            incomplete: false
        }
    );
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));

    rig.resolver.platform.push_response(text_response("never"));
    let out = rig.run(&platform, "hi").await;
    assert_eq!(
        out.result,
        RunResult::QuotaExhausted {
            text: String::new()
        }
    );
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));
    assert_eq!(out.conversation_id, None, "nothing was stored");
    assert_eq!(rig.resolver.platform.request_count(), 0);
    assert_eq!(
        messages::outcome_text(&out, Duration::from_secs(60)),
        messages::TENANT_QUOTA_EXHAUSTED
    );

    // Tenant-key usage never counts toward the quota spend.
    assert_eq!(rig.quota.state(rig.tenant).await.unwrap().spent_micros, 0);
}

/// agent-runtime "額度用盡時排程到期": only schedules of platform-source
/// agents are skipped.
#[tokio::test]
async fn gate_skips_only_platform_schedules_when_the_quota_is_used_up() {
    let rig = Rig::new(0).await;
    rig.register_openai_key().await;
    let byok = rig.agent("byok", GPT).await;
    let platform = rig.agent("plat", CLAUDE).await;
    let gate = rig.gate();
    assert_eq!(gate.check(rig.tenant, byok.key).await, GateDecision::Run);
    assert_eq!(
        gate.check(rig.tenant, platform.key).await,
        GateDecision::Skip(SkipReason::Quota)
    );
    // Without the key the OpenAI agent is unavailable; it is not a tenant
    // run, so the quota skip applies as before.
    rig.store
        .tenant(rig.tenant)
        .remove_model_key(KeyProvider::OpenAi)
        .await
        .unwrap();
    assert_eq!(
        gate.check(rig.tenant, byok.key).await,
        GateDecision::Skip(SkipReason::Quota)
    );

    // With quota left everything runs.
    let rich = Rig::new(1_000_000_000).await;
    let platform = rich.agent("plat", CLAUDE).await;
    assert_eq!(
        rich.gate().check(rich.tenant, platform.key).await,
        GateDecision::Run
    );
}

/// tenant-model-credentials "Key 被撤銷" and "租戶的 provider 帳戶額度用盡":
/// workspace-key texts, the key marked invalid, platform texts unchanged.
#[tokio::test]
async fn tenant_key_failures_have_their_own_texts() {
    let rig = Rig::new(1_000_000_000).await;
    rig.register_openai_key().await;
    let byok = rig.agent("byok", GPT).await;
    let t = Duration::from_secs(60);

    rig.resolver
        .tenant_openai
        .push_error(ProviderError::Auth("invalid_api_key".into()), vec![]);
    let out = rig.run(&byok, "hi").await;
    assert_eq!(
        messages::outcome_text(&out, t),
        messages::TENANT_KEY_INVALID
    );
    assert_eq!(rig.key_status().await, KeyStatus::Invalid);
    assert_eq!(rig.resolver.platform.request_count(), 0, "no fallback");

    // A later success marks the key valid again.
    rig.resolver
        .tenant_openai
        .push_response(text_response("ok"));
    assert!(rig.run(&byok, "again").await.result.is_success());
    assert_eq!(rig.key_status().await, KeyStatus::Valid);

    rig.resolver.tenant_openai.push_error(
        ProviderError::QuotaExhausted("insufficient_quota".into()),
        vec![],
    );
    let out = rig.run(&byok, "more").await;
    assert_eq!(
        messages::outcome_text(&out, t),
        messages::TENANT_KEY_QUOTA_EXHAUSTED
    );
    assert_eq!(rig.key_status().await, KeyStatus::Invalid);

    // The platform's own credential failures keep the platform texts.
    let platform = rig.agent("plat", CLAUDE).await;
    rig.resolver
        .platform
        .push_error(ProviderError::Auth("bad".into()), vec![]);
    let out = rig.run(&platform, "hi").await;
    assert_eq!(
        messages::outcome_text(&out, t),
        messages::PROVIDER_MISCONFIGURED
    );
    rig.resolver
        .platform
        .push_error(ProviderError::QuotaExhausted("credit".into()), vec![]);
    let out = rig.run(&platform, "hi").await;
    assert_eq!(messages::outcome_text(&out, t), messages::QUOTA_EXHAUSTED);
}
