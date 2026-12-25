//! Credential resolution per run (tenant-byok-providers design D3).
//!
//! Every run asks a [`ProviderResolver`] once, before anything else, which
//! provider serves its agent's model:
//!
//! 1. the model's family comes from the catalog (unknown model: none);
//! 2. when the agent's tenant registered a key for the family's first-party
//!    provider (Claude: Anthropic API, OpenAI: OpenAI API), a provider built
//!    from that key ([`CredentialSource::Tenant`]); a tenant Claude key always
//!    goes to the Anthropic API, also when the platform uses Bedrock;
//! 3. otherwise the platform's provider of that family
//!    ([`CredentialSource::Platform`]);
//! 4. otherwise none: the model is unavailable to this tenant.
//!
//! The run then uses the resolved provider for every model call, so one run
//! never mixes credential sources. A run without a tenant key does not use
//! the agent's model at all but the platform model, served by
//! [`ProviderResolver::platform`] (platform-fixed-model D2; decided by the
//! loop, which holds the platform model).
//!
//! [`TenantKeyResolver`] caches tenant providers by
//! `(tenant, provider, key version)`: replacing a key bumps its version, so
//! the next run builds a new provider; a removed key's entry is dropped the
//! next time the tenant's runs resolve that family, or right away through
//! [`ProviderResolver::forget`] / [`ProviderResolver::forget_tenant`]. All
//! tenant providers share one HTTP connection pool.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use agents_core::TenantId;
use agents_model::{
    AnthropicProvider, ModelFamily, ModelProvider, OpenAiProvider, ProviderKind, ProviderSet,
    RetryPolicy, model_family,
};
use agents_store::{
    CredentialSource, KeyProvider, KeyStatus, MasterKey, ModelKeySecret, Store, StoreError,
};
use async_trait::async_trait;

/// Maximum number of cached tenant providers (least recently used are
/// dropped first).
pub const TENANT_PROVIDER_CACHE_CAPACITY: usize = 256;

/// The tenant key a run uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantKeyRef {
    pub provider: KeyProvider,
    /// Version of the key at resolution; status updates only apply while
    /// the key is still at this version.
    pub version: i64,
    /// The key was marked invalid when the run resolved it (a successful
    /// call sets it back to valid).
    pub marked_invalid: bool,
}

/// What a run uses for its model calls.
#[derive(Clone)]
pub struct ResolvedProvider {
    pub provider: Arc<dyn ModelProvider>,
    pub source: CredentialSource,
    /// Set for [`CredentialSource::Tenant`].
    pub key: Option<TenantKeyRef>,
}

impl fmt::Debug for ResolvedProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedProvider")
            .field("provider", &self.provider.kind())
            .field("source", &self.source)
            .field("key", &self.key)
            .finish()
    }
}

/// The key provider a tenant key for `family` is registered under.
pub fn key_provider(family: ModelFamily) -> KeyProvider {
    match family {
        ModelFamily::Claude => KeyProvider::Anthropic,
        ModelFamily::OpenAi => KeyProvider::OpenAi,
    }
}

/// Picks the provider and credential source of a run.
#[async_trait]
pub trait ProviderResolver: Send + Sync {
    /// The provider for a run of `tenant`'s agent using `model`; `None` when
    /// the model is unknown or neither the tenant nor the platform has
    /// credentials for its family. Errors are store / decryption failures.
    async fn resolve(
        &self,
        tenant: TenantId,
        model: &str,
    ) -> Result<Option<ResolvedProvider>, StoreError>;

    /// The credential source [`ProviderResolver::resolve`] would pick,
    /// without building a provider or decrypting a key (quota gates).
    async fn planned_source(
        &self,
        tenant: TenantId,
        model: &str,
    ) -> Result<Option<CredentialSource>, StoreError>;

    /// The kind of the platform provider of `family`, if any.
    fn platform_kind(&self, family: ModelFamily) -> Option<ProviderKind>;

    /// The platform provider of `family` with platform credentials, whatever
    /// keys a tenant registered (runs on the platform model,
    /// platform-fixed-model D2).
    fn platform(&self, family: ModelFamily) -> Option<ResolvedProvider>;

    /// Drops what is cached for `tenant`'s key of `provider` (the key was
    /// removed or replaced).
    fn forget(&self, _tenant: TenantId, _provider: KeyProvider) {}

    /// Drops everything cached for `tenant` (the tenant was deleted).
    fn forget_tenant(&self, _tenant: TenantId) {}
}

/// Platform providers only: every run uses the platform provider of its
/// model's family (what [`crate::AgentLoop::new`] uses).
#[derive(Debug, Clone, Default)]
pub struct PlatformResolver {
    platform: ProviderSet,
}

impl PlatformResolver {
    pub fn new(platform: ProviderSet) -> Self {
        Self { platform }
    }

    fn resolved(&self, model: &str) -> Option<ResolvedProvider> {
        let family = model_family(model)?;
        self.platform.get(family).map(|provider| ResolvedProvider {
            provider: provider.clone(),
            source: CredentialSource::Platform,
            key: None,
        })
    }
}

#[async_trait]
impl ProviderResolver for PlatformResolver {
    async fn resolve(
        &self,
        _tenant: TenantId,
        model: &str,
    ) -> Result<Option<ResolvedProvider>, StoreError> {
        Ok(self.resolved(model))
    }

    async fn planned_source(
        &self,
        _tenant: TenantId,
        model: &str,
    ) -> Result<Option<CredentialSource>, StoreError> {
        Ok(self.resolved(model).map(|r| r.source))
    }

    fn platform_kind(&self, family: ModelFamily) -> Option<ProviderKind> {
        self.platform.get(family).map(|p| p.kind())
    }

    fn platform(&self, family: ModelFamily) -> Option<ResolvedProvider> {
        self.platform.get(family).map(|provider| ResolvedProvider {
            provider: provider.clone(),
            source: CredentialSource::Platform,
            key: None,
        })
    }
}

struct CacheEntry {
    version: i64,
    provider: Arc<dyn ModelProvider>,
    last_used: u64,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<(TenantId, KeyProvider), CacheEntry>,
    clock: u64,
}

/// Tenant keys first, then the platform providers (design D3).
pub struct TenantKeyResolver {
    store: Store,
    master: MasterKey,
    platform: ProviderSet,
    http: reqwest::Client,
    anthropic_base_url: Option<String>,
    openai_base_url: Option<String>,
    retry: Option<RetryPolicy>,
    cache: Mutex<Cache>,
}

impl fmt::Debug for TenantKeyResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TenantKeyResolver")
            .field("platform", &self.platform)
            .field("anthropic_base_url", &self.anthropic_base_url)
            .field("openai_base_url", &self.openai_base_url)
            .finish_non_exhaustive()
    }
}

impl TenantKeyResolver {
    /// Tenant keys are read from `store` and decrypted with `master`;
    /// tenant providers share `http` (see
    /// [`agents_model::shared_http_client`]).
    pub fn new(
        store: Store,
        master: MasterKey,
        platform: ProviderSet,
        http: reqwest::Client,
    ) -> Self {
        Self {
            store,
            master,
            platform,
            http,
            anthropic_base_url: None,
            openai_base_url: None,
            retry: None,
            cache: Mutex::new(Cache::default()),
        }
    }

    /// Base URL of the Anthropic API for tenant Claude keys (tests).
    pub fn with_anthropic_base_url(mut self, url: impl Into<String>) -> Self {
        self.anthropic_base_url = Some(url.into());
        self
    }

    /// Base URL of the OpenAI API for tenant OpenAI keys (tests, or the
    /// `[model_provider.openai] base_url` override).
    pub fn with_openai_base_url(mut self, url: impl Into<String>) -> Self {
        self.openai_base_url = Some(url.into());
        self
    }

    /// Retry policy of tenant providers (tests); default: the providers'.
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Number of cached tenant providers.
    pub fn cached(&self) -> usize {
        self.cache().entries.len()
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cached_provider(
        &self,
        tenant: TenantId,
        provider: KeyProvider,
        version: i64,
    ) -> Option<Arc<dyn ModelProvider>> {
        let mut cache = self.cache();
        cache.clock += 1;
        let now = cache.clock;
        let entry = cache.entries.get_mut(&(tenant, provider))?;
        if entry.version != version {
            return None;
        }
        entry.last_used = now;
        Some(entry.provider.clone())
    }

    fn insert(
        &self,
        tenant: TenantId,
        provider: KeyProvider,
        version: i64,
        built: Arc<dyn ModelProvider>,
    ) {
        let mut cache = self.cache();
        cache.clock += 1;
        let now = cache.clock;
        cache.entries.remove(&(tenant, provider));
        while cache.entries.len() >= TENANT_PROVIDER_CACHE_CAPACITY {
            let Some(oldest) = cache
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            cache.entries.remove(&oldest);
        }
        cache.entries.insert(
            (tenant, provider),
            CacheEntry {
                version,
                provider: built,
                last_used: now,
            },
        );
    }

    fn build(&self, secret: &ModelKeySecret) -> Arc<dyn ModelProvider> {
        let key = secret.key.expose().to_owned();
        match secret.provider {
            KeyProvider::Anthropic => {
                let mut p = AnthropicProvider::with_http(key, self.http.clone());
                if let Some(url) = &self.anthropic_base_url {
                    p = p.with_base_url(url.clone());
                }
                if let Some(retry) = &self.retry {
                    p = p.with_retry_policy(retry.clone());
                }
                Arc::new(p)
            }
            KeyProvider::OpenAi => {
                let mut p = OpenAiProvider::with_http(key, self.http.clone());
                if let Some(url) = &self.openai_base_url {
                    p = p.with_base_url(url.clone());
                }
                if let Some(retry) = &self.retry {
                    p = p.with_retry_policy(retry.clone());
                }
                Arc::new(p)
            }
        }
    }

    fn platform_resolved(&self, family: ModelFamily) -> Option<ResolvedProvider> {
        self.platform.get(family).map(|provider| ResolvedProvider {
            provider: provider.clone(),
            source: CredentialSource::Platform,
            key: None,
        })
    }
}

#[async_trait]
impl ProviderResolver for TenantKeyResolver {
    async fn resolve(
        &self,
        tenant: TenantId,
        model: &str,
    ) -> Result<Option<ResolvedProvider>, StoreError> {
        let Some(family) = model_family(model) else {
            return Ok(None);
        };
        let kp = key_provider(family);
        let store = self.store.tenant(tenant);
        let Some(info) = store.model_key(kp).await? else {
            self.forget(tenant, kp);
            return Ok(self.platform_resolved(family));
        };
        let marked_invalid = info.status == KeyStatus::Invalid;
        if let Some(provider) = self.cached_provider(tenant, kp, info.version) {
            return Ok(Some(ResolvedProvider {
                provider,
                source: CredentialSource::Tenant,
                key: Some(TenantKeyRef {
                    provider: kp,
                    version: info.version,
                    marked_invalid,
                }),
            }));
        }
        let Some(secret) = store.model_key_secret(&self.master, kp).await? else {
            // Removed between the two reads.
            self.forget(tenant, kp);
            return Ok(self.platform_resolved(family));
        };
        let provider = self.build(&secret);
        self.insert(tenant, kp, secret.version, provider.clone());
        Ok(Some(ResolvedProvider {
            provider,
            source: CredentialSource::Tenant,
            key: Some(TenantKeyRef {
                provider: kp,
                version: secret.version,
                // A key replaced between the reads starts out valid.
                marked_invalid: marked_invalid && secret.version == info.version,
            }),
        }))
    }

    async fn planned_source(
        &self,
        tenant: TenantId,
        model: &str,
    ) -> Result<Option<CredentialSource>, StoreError> {
        let Some(family) = model_family(model) else {
            return Ok(None);
        };
        if self
            .store
            .tenant(tenant)
            .model_key(key_provider(family))
            .await?
            .is_some()
        {
            return Ok(Some(CredentialSource::Tenant));
        }
        Ok(self
            .platform
            .get(family)
            .map(|_| CredentialSource::Platform))
    }

    fn platform_kind(&self, family: ModelFamily) -> Option<ProviderKind> {
        self.platform.get(family).map(|p| p.kind())
    }

    fn platform(&self, family: ModelFamily) -> Option<ResolvedProvider> {
        self.platform_resolved(family)
    }

    fn forget(&self, tenant: TenantId, provider: KeyProvider) {
        self.cache().entries.remove(&(tenant, provider));
    }

    fn forget_tenant(&self, tenant: TenantId) {
        self.cache().entries.retain(|(t, _), _| *t != tenant);
    }
}
