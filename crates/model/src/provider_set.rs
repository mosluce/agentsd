//! The platform-level providers, at most one per model family
//! (tenant-byok-providers design D3, D4).

use std::fmt;
use std::sync::Arc;

use crate::{ModelFamily, ModelProvider};

/// The platform's own providers: the Claude provider (Anthropic API or
/// Bedrock) and, optionally, the OpenAI provider. Runs without a tenant key
/// for the model's family use the provider of that family here.
#[derive(Clone, Default)]
pub struct ProviderSet {
    claude: Option<Arc<dyn ModelProvider>>,
    openai: Option<Arc<dyn ModelProvider>>,
}

impl fmt::Debug for ProviderSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderSet")
            .field("claude", &self.claude.as_ref().map(|p| p.kind()))
            .field("openai", &self.openai.as_ref().map(|p| p.kind()))
            .finish()
    }
}

impl ProviderSet {
    /// An empty set (no platform provider for any family).
    pub fn new() -> Self {
        Self::default()
    }

    /// A set with `provider` as the provider of the family it serves.
    pub fn single(provider: Arc<dyn ModelProvider>) -> Self {
        Self::new().with(provider)
    }

    /// Adds (or replaces) the provider of the family `provider` serves.
    pub fn with(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        match provider.kind().family() {
            ModelFamily::Claude => self.claude = Some(provider),
            ModelFamily::OpenAi => self.openai = Some(provider),
        }
        self
    }

    /// The platform provider of `family`, if one is configured.
    pub fn get(&self, family: ModelFamily) -> Option<&Arc<dyn ModelProvider>> {
        match family {
            ModelFamily::Claude => self.claude.as_ref(),
            ModelFamily::OpenAi => self.openai.as_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnthropicProvider, OpenAiProvider, ProviderKind};

    #[test]
    fn one_provider_per_family() {
        let set = ProviderSet::single(Arc::new(AnthropicProvider::new("k".into())));
        assert_eq!(
            set.get(ModelFamily::Claude).map(|p| p.kind()),
            Some(ProviderKind::Anthropic)
        );
        assert!(set.get(ModelFamily::OpenAi).is_none());
        let set = set.with(Arc::new(OpenAiProvider::new("k".into())));
        assert_eq!(
            set.get(ModelFamily::OpenAi).map(|p| p.kind()),
            Some(ProviderKind::OpenAi)
        );
        assert!(!format!("{set:?}").contains("\"k\""));
    }
}
