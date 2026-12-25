//! tenant-byok-providers 3.1-3.4: credential resolution per run, run-time
//! availability, metering by credential source and tenant-key failures.
//!
//! Tenant keys are stored with a test master key; tenant providers talk to a
//! local fake API server (tests/common/openai.rs). All keys are fake.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agents_agent_loop::testing::{FakeProvider, text_response};
use agents_agent_loop::{
    AgentLoop, BudgetGuard, PlatformResolver, Pricing, ProviderResolver, RunResult,
    TenantKeyResolver,
};
use agents_core::AgentSpec;
use agents_core::config::{PricingEntry, ProviderKind as ConfigKind};
use agents_model::{ModelFamily, ProviderError, ProviderKind, ProviderSet, RetryPolicy};
use agents_store::{
    CredentialSource, KeyProvider, KeyStatus, MasterKey, NewModelKey, SecretString,
};
use async_trait::async_trait;
use common::openai::{FakeOpenAi, TENANT_ANTHROPIC_KEY, TENANT_OPENAI_KEY};
use common::*;

/// 32 bytes of 0x07, base64.
const MASTER: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
const GPT: &str = "gpt-6.1-sol";

fn master() -> MasterKey {
    MasterKey::from_base64(MASTER).unwrap()
}

fn price(provider: ConfigKind, model: &str) -> PricingEntry {
    PricingEntry {
        provider,
        model: model.into(),
        input_per_mtok_micros: 4_000_000,
        output_per_mtok_micros: 20_000_000,
        cache_write_per_mtok_micros: 5_000_000,
        cache_read_per_mtok_micros: 200_000,
    }
}

async fn register_key(h: &Harness, provider: KeyProvider, key: &str) -> i64 {
    h.store
        .tenant(h.agent.tenant_id)
        .set_model_key(
            &master(),
            &NewModelKey {
                provider,
                key: SecretString::new(key),
                created_by: "u1".into(),
            },
        )
        .await
        .unwrap()
        .version
}

fn fast_retry() -> RetryPolicy {
    RetryPolicy::deterministic(
        3,
        std::time::Duration::from_millis(1),
        std::time::Duration::from_millis(2),
    )
}

/// Tenant keys first (served by `api`), then `platform`.
fn resolver(h: &Harness, platform: ProviderSet, api: &FakeOpenAi) -> Arc<TenantKeyResolver> {
    Arc::new(
        TenantKeyResolver::new(
            h.store.clone(),
            master(),
            platform,
            agents_model::shared_http_client(),
        )
        .with_anthropic_base_url(api.base.clone())
        .with_openai_base_url(api.base.clone())
        .with_retry_policy(fast_retry()),
    )
}

fn agent_loop(h: &Harness, resolver: Arc<dyn ProviderResolver>, pricing: Pricing) -> AgentLoop {
    AgentLoop::with_resolver(resolver, h.store.clone(), pricing, h.limits)
}

#[derive(Debug, PartialEq)]
struct Row {
    provider: String,
    model: String,
    cost: i64,
    source: String,
    priced: bool,
}

async fn rows(h: &Harness) -> Vec<Row> {
    let url = format!("sqlite://{}", h.db_path().display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let rows: Vec<(String, String, i64, String, i64)> = sqlx::query_as(
        "SELECT provider, model, cost_micros, credential_source, priced FROM model_usage ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    rows.into_iter()
        .map(|(provider, model, cost, source, priced)| Row {
            provider,
            model,
            cost,
            source,
            priced: priced != 0,
        })
        .collect()
}

/// Counts the guard's calls; refuses everything (an exhausted quota).
#[derive(Default)]
struct Exhausted {
    checks: AtomicU64,
    recorded: AtomicU64,
}

#[async_trait]
impl BudgetGuard for Exhausted {
    async fn allows(&self, _agent: &AgentSpec) -> bool {
        self.checks.fetch_add(1, Ordering::SeqCst);
        false
    }

    async fn recorded(&self, _agent: &AgentSpec, _cost_micros: u64) {
        self.recorded.fetch_add(1, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------- 3.1

/// tenant-model-credentials "租戶有 Anthropic Key": the platform uses
/// Bedrock, the call goes to the Anthropic API with the tenant's key.
#[tokio::test]
async fn tenant_anthropic_key_bypasses_bedrock() {
    let h = Harness::new().await;
    let api = FakeOpenAi::start().await;
    let bedrock = FakeProvider::with_kind(ProviderKind::Bedrock);
    let r = resolver(&h, ProviderSet::single(Arc::new(bedrock.clone())), &api);
    let version = register_key(&h, KeyProvider::Anthropic, TENANT_ANTHROPIC_KEY).await;

    let resolved = r.resolve(h.agent.tenant_id, MODEL).await.unwrap().unwrap();
    assert_eq!(resolved.provider.kind(), ProviderKind::Anthropic);
    assert_eq!(resolved.source, CredentialSource::Tenant);
    assert_eq!(resolved.key.unwrap().version, version);
    assert_eq!(resolved.key.unwrap().provider, KeyProvider::Anthropic);

    // Through the loop: no price is needed for the tenant source.
    api.push_anthropic_text("hello from the tenant key");
    let lp = agent_loop(&h, r, Pricing::default());
    let out = lp.run(h.input("a", "hi", vec![])).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "hello from the tenant key".into(),
            incomplete: false
        }
    );
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(bedrock.request_count(), 0, "Bedrock is not used");
    let reqs = api.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1/messages");
    assert_eq!(reqs[0].api_key.as_deref(), Some(TENANT_ANTHROPIC_KEY));
    assert_eq!(
        rows(&h).await,
        [Row {
            provider: "anthropic".into(),
            model: MODEL.into(),
            cost: 0,
            source: "tenant".into(),
            priced: false,
        }]
    );
}

/// tenant-model-credentials "租戶沒有 Key": the platform Claude provider.
#[tokio::test]
async fn without_a_key_the_platform_provider_is_used() {
    let h = Harness::new().await;
    let api = FakeOpenAi::start().await;
    let r = resolver(&h, ProviderSet::single(Arc::new(h.provider.clone())), &api);
    // A key of the other family does not matter.
    register_key(&h, KeyProvider::OpenAi, TENANT_OPENAI_KEY).await;
    let resolved = r.resolve(h.agent.tenant_id, MODEL).await.unwrap().unwrap();
    assert_eq!(resolved.source, CredentialSource::Platform);
    assert_eq!(resolved.provider.kind(), ProviderKind::Anthropic);
    assert!(resolved.key.is_none());
    assert_eq!(
        r.planned_source(h.agent.tenant_id, MODEL).await.unwrap(),
        Some(CredentialSource::Platform)
    );

    h.provider.push_response(text_response("platform"));
    let out = agent_loop(&h, r, h.pricing.clone())
        .run(h.input("p", "hi", vec![]))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));
    assert!(api.requests().is_empty());
    let rows = rows(&h).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, "platform");
    assert!(rows[0].priced);
    assert!(rows[0].cost > 0);
}

/// tenant-model-credentials "兩邊都沒有 OpenAI 憑證": no model call, no
/// usage row, "model unavailable".
#[tokio::test]
async fn no_openai_credentials_anywhere_means_unavailable() {
    let mut h = Harness::new().await;
    h.agent.model = GPT.into();
    let api = FakeOpenAi::start().await;
    let r = resolver(&h, ProviderSet::single(Arc::new(h.provider.clone())), &api);
    assert!(r.resolve(h.agent.tenant_id, GPT).await.unwrap().is_none());
    assert_eq!(
        r.planned_source(h.agent.tenant_id, GPT).await.unwrap(),
        None
    );

    h.provider.push_response(text_response("never"));
    let out = agent_loop(&h, r, h.pricing.clone())
        .run(h.input("o", "hi", vec![]))
        .await;
    assert_eq!(
        out.result,
        RunResult::ModelUnavailable { model: GPT.into() }
    );
    assert_eq!(out.conversation_id, None);
    assert_eq!(out.model_calls, 0);
    assert_eq!(out.credential_source, None);
    assert_eq!(h.provider.request_count(), 0);
    assert!(api.requests().is_empty());
    assert!(rows(&h).await.is_empty());
    assert!(h.sandbox.started().is_empty());
}

#[tokio::test]
async fn unknown_models_resolve_to_nothing() {
    let h = Harness::new().await;
    let api = FakeOpenAi::start().await;
    let r = resolver(&h, ProviderSet::single(Arc::new(h.provider.clone())), &api);
    register_key(&h, KeyProvider::Anthropic, TENANT_ANTHROPIC_KEY).await;
    assert!(
        r.resolve(h.agent.tenant_id, "claude-opus-9")
            .await
            .unwrap()
            .is_none()
    );
    let p = PlatformResolver::new(ProviderSet::single(Arc::new(h.provider.clone())));
    assert!(
        p.resolve(h.agent.tenant_id, "claude-opus-9")
            .await
            .unwrap()
            .is_none()
    );
    assert!(p.resolve(h.agent.tenant_id, GPT).await.unwrap().is_none());
    assert_eq!(
        p.platform_kind(ModelFamily::Claude),
        Some(ProviderKind::Anthropic)
    );
    assert_eq!(p.platform_kind(ModelFamily::OpenAi), None);
}

/// The provider cache: reused while the key version stays, rebuilt after a
/// replacement, dropped when the key is removed (and then the platform
/// provider is used, tenant-model-credentials "移除 Anthropic Key 後回到平台憑證").
#[tokio::test]
async fn tenant_providers_are_cached_by_key_version() {
    let h = Harness::new().await;
    let api = FakeOpenAi::start().await;
    let r = resolver(&h, ProviderSet::single(Arc::new(h.provider.clone())), &api);
    let tenant = h.agent.tenant_id;
    let v1 = register_key(&h, KeyProvider::Anthropic, TENANT_ANTHROPIC_KEY).await;

    let a = r.resolve(tenant, MODEL).await.unwrap().unwrap();
    let b = r
        .resolve(tenant, "claude-haiku-5-5")
        .await
        .unwrap()
        .unwrap();
    assert!(
        Arc::ptr_eq(&a.provider, &b.provider),
        "same key version: cached"
    );
    assert_eq!(r.cached(), 1);

    let v2 = register_key(
        &h,
        KeyProvider::Anthropic,
        "sk-ant-test-FAKE-replaced-0123456789",
    )
    .await;
    assert_eq!(v2, v1 + 1);
    let c = r.resolve(tenant, MODEL).await.unwrap().unwrap();
    assert!(
        !Arc::ptr_eq(&a.provider, &c.provider),
        "new version: new provider"
    );
    assert_eq!(c.key.unwrap().version, v2);
    assert_eq!(r.cached(), 1);

    assert!(
        h.store
            .tenant(tenant)
            .remove_model_key(KeyProvider::Anthropic)
            .await
            .unwrap()
    );
    let d = r.resolve(tenant, MODEL).await.unwrap().unwrap();
    assert_eq!(d.source, CredentialSource::Platform);
    assert_eq!(r.cached(), 0, "the removed key's provider is dropped");

    // Explicit invalidation.
    register_key(&h, KeyProvider::Anthropic, TENANT_ANTHROPIC_KEY).await;
    register_key(&h, KeyProvider::OpenAi, TENANT_OPENAI_KEY).await;
    r.resolve(tenant, MODEL).await.unwrap();
    r.resolve(tenant, GPT).await.unwrap();
    assert_eq!(r.cached(), 2);
    r.forget(tenant, KeyProvider::OpenAi);
    assert_eq!(r.cached(), 1);
    r.forget_tenant(tenant);
    assert_eq!(r.cached(), 0);
}

/// Two tenants with their own OpenAI keys: each run uses its tenant's key.
#[tokio::test]
async fn each_tenant_uses_its_own_key() {
    let mut h = Harness::new().await;
    h.agent.model = GPT.into();
    let mut other = agents_core::testing::agent_spec("beta");
    other.tenant_id = agents_core::TenantId::random();
    other.key = agents_core::AgentKey::derive(other.tenant_id, &other.id);
    other.model = GPT.into();
    h.register(&other).await;
    let api = FakeOpenAi::start().await;
    let r = resolver(&h, ProviderSet::new(), &api);
    register_key(&h, KeyProvider::OpenAi, TENANT_OPENAI_KEY).await;
    h.store
        .tenant(other.tenant_id)
        .set_model_key(
            &master(),
            &NewModelKey {
                provider: KeyProvider::OpenAi,
                key: SecretString::new("sk-test-FAKE-other-0123456789abcdef"),
                created_by: "u2".into(),
            },
        )
        .await
        .unwrap();
    api.push_text("a");
    api.push_text("b");
    let lp = agent_loop(&h, r, Pricing::default());
    assert!(lp.run(h.input("x", "hi", vec![])).await.result.is_success());
    let mut input = h.input("x", "hi", vec![]);
    input.agent = &other;
    assert!(lp.run(input).await.result.is_success());
    let auth: Vec<_> = api
        .requests()
        .into_iter()
        .map(|r| r.authorization.unwrap())
        .collect();
    assert_eq!(
        auth,
        [
            format!("Bearer {TENANT_OPENAI_KEY}"),
            "Bearer sk-test-FAKE-other-0123456789abcdef".to_owned()
        ]
    );
}

// ---------------------------------------------------------------- 3.2

/// Platform credentials need a price; a tenant key does not.
#[tokio::test]
async fn availability_depends_on_the_source() {
    let mut h = Harness::new().await;
    h.agent.model = GPT.into();
    let api = FakeOpenAi::start().await;
    let platform_openai =
        agents_model::OpenAiProvider::new(common::openai::PLATFORM_OPENAI_KEY.into())
            .with_base_url(api.base.clone());
    let set = ProviderSet::single(Arc::new(h.provider.clone())).with(Arc::new(platform_openai));
    let r = resolver(&h, set, &api);

    // Platform OpenAI without a price: unavailable, nothing called.
    let lp = agent_loop(&h, r.clone(), h.pricing.clone());
    assert!(!lp.model_available(GPT));
    let out = lp.run(h.input("u", "hi", vec![])).await;
    assert_eq!(
        out.result,
        RunResult::ModelUnavailable { model: GPT.into() }
    );
    assert!(api.requests().is_empty());
    assert!(rows(&h).await.is_empty());

    // With a price: platform source.
    let priced = Pricing::new(vec![price(ConfigKind::OpenAi, GPT)]);
    let lp = agent_loop(&h, r.clone(), priced);
    assert!(lp.model_available(GPT));
    api.push_text("platform openai");
    let out = lp.run(h.input("u", "hi", vec![])).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));
    assert_eq!(
        api.requests()[0].authorization.as_deref(),
        Some(format!("Bearer {}", common::openai::PLATFORM_OPENAI_KEY).as_str())
    );

    // A tenant key: available without a price; the key replaces the
    // platform credentials (and is metered as unpriced).
    register_key(&h, KeyProvider::OpenAi, TENANT_OPENAI_KEY).await;
    let lp = agent_loop(&h, r, h.pricing.clone());
    api.push_text("tenant openai");
    let out = lp.run(h.input("u", "again", vec![])).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(
        api.requests()[1].authorization.as_deref(),
        Some(format!("Bearer {TENANT_OPENAI_KEY}").as_str())
    );
    let rows = rows(&h).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].source.as_str(), rows[0].priced),
        ("platform", true)
    );
    // 200 input (1000 - 800 cached), 800 cache read, 50 output.
    assert_eq!(rows[0].cost, (200 * 4 + 800 * 4 / 20 + 50 * 20) as i64);
    assert_eq!(
        rows[1],
        Row {
            provider: "openai".into(),
            model: GPT.into(),
            cost: 0,
            source: "tenant".into(),
            priced: false,
        }
    );
}

/// The source is fixed for the run: a key registered mid-run does not
/// switch the remaining calls.
#[tokio::test(flavor = "multi_thread")]
async fn one_source_per_run() {
    let h = Harness::new().await;
    let api = FakeOpenAi::start().await;
    let r = resolver(&h, ProviderSet::single(Arc::new(h.provider.clone())), &api);
    let store = h.store.clone();
    let tenant = h.agent.tenant_id;
    let log: CallLog = Arc::default();
    let tool = RecordingTool::new("register", &log, move |_| {
        let store = store.clone();
        // Register a tenant key while the run is in progress.
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                store
                    .tenant(tenant)
                    .set_model_key(
                        &master(),
                        &NewModelKey {
                            provider: KeyProvider::Anthropic,
                            key: SecretString::new(TENANT_ANTHROPIC_KEY),
                            created_by: "u1".into(),
                        },
                    )
                    .await
                    .unwrap();
            })
        });
        agents_core::tool::ToolOutput::ok("done")
    })
    .arc();
    h.provider
        .push_response(agents_agent_loop::testing::tool_use_response(&[(
            "t1",
            "register",
            serde_json::json!({}),
        )]));
    h.provider.push_response(text_response("finished"));
    let out = agent_loop(&h, r, h.pricing.clone())
        .run(h.input("s", "go", vec![tool]))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(h.provider.request_count(), 2, "both calls on the platform");
    assert!(api.requests().is_empty());
    assert!(rows(&h).await.iter().all(|r| r.source == "platform"));
}

// ---------------------------------------------------------------- 3.3

/// agent-runtime "額度用盡時使用租戶 Key 的 Agent": the guard is never asked
/// and never told about tenant-key costs.
#[tokio::test]
async fn quota_does_not_limit_tenant_key_runs() {
    let mut h = Harness::new().await;
    h.agent.model = GPT.into();
    let api = FakeOpenAi::start().await;
    let r = resolver(&h, ProviderSet::single(Arc::new(h.provider.clone())), &api);
    register_key(&h, KeyProvider::OpenAi, TENANT_OPENAI_KEY).await;
    let guard = Arc::new(Exhausted::default());
    // Tenant-key calls are never priced (platform-fixed-model D4): cost 0,
    // nothing reported to the budget.
    let lp = agent_loop(
        &h,
        r.clone(),
        Pricing::new(vec![price(ConfigKind::OpenAi, GPT)]),
    )
    .with_budget(guard.clone());
    api.push_text("works without quota");
    let out = lp.run(h.input("q", "hi", vec![])).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "works without quota".into(),
            incomplete: false
        }
    );
    assert_eq!(guard.checks.load(Ordering::SeqCst), 0);
    assert_eq!(guard.recorded.load(Ordering::SeqCst), 0);
    let rows = rows(&h).await;
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].priced);
    assert_eq!(rows[0].cost, 0);
    assert_eq!(rows[0].source, "tenant");

    // A platform-source run of the same tenant is stopped by the guard.
    let mut claude = h.agent.clone();
    claude.model = MODEL.into();
    h.provider.push_response(text_response("never"));
    let lp = agent_loop(&h, r, h.pricing.clone()).with_budget(guard.clone());
    let mut input = h.input("q2", "hi", vec![]);
    input.agent = &claude;
    let out = lp.run(input).await;
    assert_eq!(
        out.result,
        RunResult::QuotaExhausted {
            text: String::new()
        }
    );
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));
    assert_eq!(guard.checks.load(Ordering::SeqCst), 1);
    assert_eq!(h.provider.request_count(), 0);
}

// ---------------------------------------------------------------- 3.4

async fn key_status(h: &Harness, provider: KeyProvider) -> (KeyStatus, Option<String>) {
    let info = h
        .store
        .tenant(h.agent.tenant_id)
        .model_key(provider)
        .await
        .unwrap()
        .unwrap();
    (info.status, info.status_reason)
}

/// tenant-model-credentials "Key 被撤銷": 401 → no retry, no platform
/// fallback, key marked invalid; a later success marks it valid again.
#[tokio::test]
async fn revoked_tenant_key_is_marked_invalid_without_fallback() {
    let mut h = Harness::new().await;
    h.agent.model = GPT.into();
    let api = FakeOpenAi::start().await;
    let platform_openai = FakeProvider::with_kind(ProviderKind::OpenAi);
    let r = resolver(
        &h,
        ProviderSet::single(Arc::new(platform_openai.clone())),
        &api,
    );
    register_key(&h, KeyProvider::OpenAi, TENANT_OPENAI_KEY).await;
    let pricing = Pricing::new(vec![price(ConfigKind::OpenAi, GPT)]);
    let lp = agent_loop(&h, r, pricing);

    api.push_error(
        401,
        "invalid_request_error",
        "invalid_api_key",
        &format!("Incorrect API key provided: {TENANT_OPENAI_KEY}"),
    );
    let out = lp.run(h.input("k", "hi", vec![])).await;
    let RunResult::ProviderError(ProviderError::Auth(detail)) = &out.result else {
        panic!("{:?}", out.result);
    };
    assert!(!detail.contains(TENANT_OPENAI_KEY), "{detail}");
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(api.requests().len(), 1, "no retry");
    assert_eq!(platform_openai.request_count(), 0, "no platform fallback");
    let (status, reason) = key_status(&h, KeyProvider::OpenAi).await;
    assert_eq!(status, KeyStatus::Invalid);
    let reason = reason.unwrap();
    assert!(reason.contains("authentication"), "{reason}");
    assert!(!reason.contains(TENANT_OPENAI_KEY));

    // The next run still uses the key (until replaced) and a success marks
    // it valid again.
    api.push_text("fine again");
    let out = lp.run(h.input("k", "retry", vec![])).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(
        key_status(&h, KeyProvider::OpenAi).await,
        (KeyStatus::Valid, None)
    );
    assert_eq!(platform_openai.request_count(), 0);
}

/// tenant-model-credentials "租戶的 provider 帳戶額度用盡".
#[tokio::test]
async fn tenant_account_quota_exhausted_is_not_retried() {
    let mut h = Harness::new().await;
    h.agent.model = GPT.into();
    let api = FakeOpenAi::start().await;
    let r = resolver(&h, ProviderSet::new(), &api);
    register_key(&h, KeyProvider::OpenAi, TENANT_OPENAI_KEY).await;
    let lp = agent_loop(&h, r, Pricing::default());
    api.push_error(
        429,
        "insufficient_quota",
        "insufficient_quota",
        "You exceeded your current quota",
    );
    let out = lp.run(h.input("k", "hi", vec![])).await;
    assert!(
        matches!(
            out.result,
            RunResult::ProviderError(ProviderError::QuotaExhausted(_))
        ),
        "{:?}",
        out.result
    );
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(api.requests().len(), 1, "no retry");
    assert_eq!(api.remaining(), 0);
    let (status, reason) = key_status(&h, KeyProvider::OpenAi).await;
    assert_eq!(status, KeyStatus::Invalid);
    assert!(reason.unwrap().contains("quota"));
}

/// A replaced key is not touched by a run that used the old version.
#[tokio::test]
async fn status_updates_only_apply_to_the_resolved_key_version() {
    let mut h = Harness::new().await;
    h.agent.model = GPT.into();
    let api = FakeOpenAi::start().await;
    let r = resolver(&h, ProviderSet::new(), &api);
    register_key(&h, KeyProvider::OpenAi, TENANT_OPENAI_KEY).await;
    let resolved = r.resolve(h.agent.tenant_id, GPT).await.unwrap().unwrap();
    register_key(&h, KeyProvider::OpenAi, "sk-test-FAKE-new-0123456789abcdef").await;
    let key = resolved.key.unwrap();
    let changed = h
        .store
        .tenant(h.agent.tenant_id)
        .set_model_key_status(key.provider, key.version, KeyStatus::Invalid, Some("x"))
        .await
        .unwrap();
    assert!(!changed);
    assert_eq!(
        key_status(&h, KeyProvider::OpenAi).await.0,
        KeyStatus::Valid
    );
}

/// Platform credential failures leave tenant keys alone.
#[tokio::test]
async fn platform_auth_failure_does_not_touch_tenant_keys() {
    let h = Harness::new().await;
    let api = FakeOpenAi::start().await;
    let r = resolver(&h, ProviderSet::single(Arc::new(h.provider.clone())), &api);
    register_key(&h, KeyProvider::OpenAi, TENANT_OPENAI_KEY).await;
    h.provider
        .push_error(ProviderError::Auth("bad platform key".into()), vec![]);
    let out = agent_loop(&h, r, h.pricing.clone())
        .run(h.input("p", "hi", vec![]))
        .await;
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));
    assert!(matches!(
        out.result,
        RunResult::ProviderError(ProviderError::Auth(_))
    ));
    assert_eq!(
        key_status(&h, KeyProvider::OpenAi).await.0,
        KeyStatus::Valid
    );
}
