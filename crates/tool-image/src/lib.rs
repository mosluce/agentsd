//! The `generate_image` platform tool (image-generation design D2, D3, D5,
//! D6, D7).
//!
//! [`ImageGeneration`] is built once at startup (only when the platform has
//! the Google Drive connector) and asked for a tool instance at the start of
//! every run ([`ImageGeneration::tool_for`]); the instance holds the run's
//! image credential (tenant OpenAI key, else the platform image key) and is
//! dropped with the run.
//!
//! Call order (D3): validate arguments -> check input paths -> Drive ready
//! (connect hint when not) -> read input images in the sandbox -> quota
//! (platform key only) -> OpenAI -> record usage -> write PNG to the
//! workspace -> upload to Drive -> result. Nothing before "OpenAI" spends
//! money or records usage.
//!
//! Usage is recorded by the tool itself (D7): one `image_generation` row
//! per provider attempt that reported usage, through
//! `TenantStore::record_image_usage`; platform-key costs are added to the
//! tenant's monthly spend with `QuotaTracker::record`, so the next quota
//! check sees them.

use std::sync::Arc;
use std::time::Duration;

use agents_connector_gdrive::GdriveConnector;
use agents_core::AgentSpec;
use agents_core::config::ImagePrices;
use agents_core::tool::Tool;
use agents_model::OpenAiImages;
use agents_store::{KeyProvider, KeyStatus, MasterKey, Store};
use agents_tenancy::quota::QuotaTracker;

mod input;
mod tool;
mod usage;

#[cfg(test)]
mod tests;

pub use input::{
    SIZE_RULE, SUPPORTED_INPUT_FORMATS, SUPPORTED_QUALITIES, SUPPORTED_SIZES, is_supported_size,
};
pub use usage::{image_cost_micros, image_usage_record};

use tool::{Credential, GenerateImageTool};

/// Static settings of image generation (from `[image_generation]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSettings {
    pub model: String,
    pub timeout: Duration,
    pub max_input_images: usize,
    pub max_input_image_bytes: usize,
    /// `Some` iff the platform image key is enabled.
    pub platform_prices: Option<ImagePrices>,
    /// `[model_provider.openai] base_url` override (tests), applied to both
    /// tenant and platform keys.
    pub openai_base_url: Option<String>,
}

/// Everything [`ImageGeneration`] needs.
pub struct ImageGenerationDeps {
    pub settings: ImageSettings,
    /// The platform image key (`OPENAI_IMAGE_API_KEY`), when enabled.
    pub platform_key: Option<String>,
    pub gdrive: Arc<GdriveConnector>,
    pub store: Store,
    /// Decrypts tenant OpenAI keys.
    pub master_key: MasterKey,
    pub quota: Arc<QuotaTracker>,
    pub http: reqwest::Client,
}

/// Image generation, shared by all runs.
pub struct ImageGeneration {
    deps: ImageGenerationDeps,
    settings: Arc<ImageSettings>,
}

impl ImageGeneration {
    pub fn new(deps: ImageGenerationDeps) -> Self {
        let settings = Arc::new(deps.settings.clone());
        Self { deps, settings }
    }

    /// Whether the platform image key is enabled (for the console's
    /// availability rule, `agents_core::image::image_generation_availability`).
    pub fn platform_key_enabled(&self) -> bool {
        self.deps.platform_key.is_some()
    }

    /// The `generate_image` tool for one run of `agent`, holding the run's
    /// credential: the tenant's OpenAI key when one is registered (whatever
    /// its status), else the platform image key; `None` when neither (or
    /// the tenant key cannot be read/decrypted — logged, fails closed).
    /// The caller has already checked the agent's toggle.
    pub async fn tool_for(&self, agent: &AgentSpec) -> Option<Arc<dyn Tool>> {
        let (key, credential) = self.resolve_credential(agent).await?;
        let mut client =
            OpenAiImages::new(key, self.deps.http.clone()).with_timeout(self.settings.timeout);
        if let Some(url) = &self.settings.openai_base_url {
            client = client.with_base_url(url.clone());
        }
        Some(Arc::new(GenerateImageTool::new(
            self.settings.clone(),
            Box::new(client),
            self.deps.gdrive.clone(),
            credential,
            self.deps.store.clone(),
            self.deps.quota.clone(),
        )))
    }

    /// The run's image key and where it comes from (design D6). A tenant
    /// OpenAI key wins whatever its status, and is never replaced by the
    /// platform key (tenant-model-credentials).
    async fn resolve_credential(&self, agent: &AgentSpec) -> Option<(String, Credential)> {
        let tenant = self.deps.store.tenant(agent.tenant_id);
        let secret = match tenant
            .model_key_secret(&self.deps.master_key, KeyProvider::OpenAi)
            .await
        {
            Ok(secret) => secret,
            Err(e) => {
                tracing::error!(
                    agent = %agent.id,
                    error = %e,
                    "cannot read the tenant's OpenAI key; image generation is not offered"
                );
                return None;
            }
        };
        if let Some(secret) = secret {
            let marked_invalid = match tenant.model_key(KeyProvider::OpenAi).await {
                Ok(info) => info.is_some_and(|i| i.status == KeyStatus::Invalid),
                Err(e) => {
                    tracing::warn!(agent = %agent.id, error = %e, "cannot read the tenant's OpenAI key status");
                    false
                }
            };
            return Some((
                secret.key.expose().to_owned(),
                Credential::tenant(secret.version, marked_invalid),
            ));
        }
        let key = self.deps.platform_key.clone()?;
        // Platform calls are priced; config validation guarantees prices
        // whenever the platform key is enabled. Fail closed otherwise.
        if self.settings.platform_prices.is_none() {
            tracing::error!("platform image key without prices; image generation is not offered");
            return None;
        }
        Some((key, Credential::Platform))
    }
}
