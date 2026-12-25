//! Built-in model catalog (agent-tool-loop design D3, tenant-byok-providers
//! design D3).
//!
//! Configuration always names models by their first-party id
//! (`claude-opus-5-5`, `gpt-6.1-sol`); the catalog knows each model's
//! family and maps the id to the identifier of the provider in use. Claude
//! in Amazon Bedrock prefixes model ids with `anthropic.` (source:
//! platform.claude.com, "Claude in Amazon Bedrock", Supported models, read
//! 2026-11-01). OpenAI model ids are used as is (source:
//! developers.openai.com/api/docs/models, flagship models, read 2026-11-04).

use crate::ProviderKind;

/// Which model vendor a model belongs to. A family is served by one or more
/// providers; a tenant's own API key always targets the family's
/// first-party provider ([`ModelFamily::first_party_provider`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelFamily {
    /// Claude models: Anthropic API or Claude in Amazon Bedrock.
    Claude,
    /// OpenAI models: OpenAI API.
    OpenAi,
}

impl ModelFamily {
    /// Stable lowercase name (`claude` / `openai`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::OpenAi => "openai",
        }
    }

    /// The provider a tenant's own API key for this family is used with.
    pub fn first_party_provider(self) -> ProviderKind {
        match self {
            Self::Claude => ProviderKind::Anthropic,
            Self::OpenAi => ProviderKind::OpenAi,
        }
    }
}

/// One catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelInfo {
    /// First-party model id.
    pub id: &'static str,
    pub family: ModelFamily,
    /// Whether the model accepts image content blocks (agent-image-input D6).
    pub image_input: bool,
    /// Whether the model accepts `thinking: {type: "adaptive"}` and
    /// `output_config.effort` (compaction-platform-summary D3). Models
    /// without it are sent neither.
    pub adaptive_thinking: bool,
}

/// Every model the platform knows about, in display order (Claude first).
pub const MODELS: &[ModelInfo] = &[
    ModelInfo {
        id: "claude-opus-5-5",
        family: ModelFamily::Claude,
        image_input: true,
        adaptive_thinking: true,
    },
    ModelInfo {
        id: "claude-sonnet-5-5",
        family: ModelFamily::Claude,
        image_input: true,
        adaptive_thinking: true,
    },
    ModelInfo {
        id: "claude-haiku-5-5",
        family: ModelFamily::Claude,
        image_input: true,
        adaptive_thinking: true,
    },
    // Open to all Amazon Bedrock customers without a model-access request
    // (platform.claude.com, "Claude in Amazon Bedrock", Access, read 2026-11-01).
    ModelInfo {
        id: "claude-sonnet-5",
        family: ModelFamily::Claude,
        image_input: true,
        adaptive_thinking: true,
    },
    // Available on Bedrock mantle as `anthropic.claude-haiku-4-5` (verified
    // 2026-11-18); only `budget_tokens` thinking and no effort, so requests
    // carry neither (compaction-platform-summary D3). Offered as an
    // operator-chosen summary model.
    ModelInfo {
        id: "claude-haiku-4-5",
        family: ModelFamily::Claude,
        image_input: true,
        adaptive_thinking: false,
    },
    ModelInfo {
        id: "gpt-6-astra",
        family: ModelFamily::OpenAi,
        image_input: true,
        adaptive_thinking: true,
    },
    ModelInfo {
        id: "gpt-6.1-sol",
        family: ModelFamily::OpenAi,
        image_input: true,
        adaptive_thinking: true,
    },
    ModelInfo {
        id: "gpt-6.1-terra",
        family: ModelFamily::OpenAi,
        image_input: true,
        adaptive_thinking: true,
    },
    ModelInfo {
        id: "gpt-6-luna",
        family: ModelFamily::OpenAi,
        image_input: true,
        adaptive_thinking: true,
    },
];

/// Whether `model` accepts image input; `false` for unknown models.
pub fn supports_image_input(model: &str) -> bool {
    model_info(model).is_some_and(|m| m.image_input)
}

/// Whether `model` accepts adaptive thinking and effort; `false` for
/// unknown models.
pub fn supports_adaptive_thinking(model: &str) -> bool {
    model_info(model).is_some_and(|m| m.adaptive_thinking)
}

/// First-party ids of [`MODELS`], in the same order.
pub const KNOWN_MODELS: &[&str] = &[
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-sonnet-5",
    "claude-haiku-4-5",
    "gpt-6-astra",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
    "gpt-6-luna",
];

/// Prefix Claude in Amazon Bedrock puts in front of first-party model ids.
const BEDROCK_PREFIX: &str = "anthropic.";

/// A model name that is not in [`KNOWN_MODELS`] (or that the provider in
/// use cannot serve).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown model `{0}` (known models: {known})", known = KNOWN_MODELS.join(", "))]
pub struct UnknownModel(pub String);

/// The catalog entry of `model`.
pub fn model_info(model: &str) -> Option<&'static ModelInfo> {
    MODELS.iter().find(|m| m.id == model)
}

/// The family of `model`, or `None` when it is not in the catalog.
pub fn model_family(model: &str) -> Option<ModelFamily> {
    model_info(model).map(|m| m.family)
}

/// The models of `family`, in catalog order.
pub fn family_models(family: ModelFamily) -> impl Iterator<Item = &'static str> {
    MODELS
        .iter()
        .filter(move |m| m.family == family)
        .map(|m| m.id)
}

/// Maps a first-party model id to the provider's model id, or `None` when
/// the model is not in the catalog or `kind` does not serve its family.
pub fn provider_model_id(kind: ProviderKind, model: &str) -> Option<String> {
    let family = model_family(model)?;
    if kind.family() != family {
        return None;
    }
    Some(match kind {
        ProviderKind::Anthropic | ProviderKind::OpenAi => model.to_string(),
        ProviderKind::Bedrock => format!("{BEDROCK_PREFIX}{model}"),
    })
}

/// Like [`provider_model_id`] but with an error that names the model.
pub fn resolve_model(kind: ProviderKind, model: &str) -> Result<String, UnknownModel> {
    provider_model_id(kind, model).ok_or_else(|| UnknownModel(model.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_models_match_catalog() {
        let ids: Vec<&str> = MODELS.iter().map(|m| m.id).collect();
        assert_eq!(ids, KNOWN_MODELS);
    }

    #[test]
    fn every_known_model_accepts_images() {
        for m in KNOWN_MODELS {
            assert!(model_info(m).unwrap().image_input, "{m}");
            assert!(supports_image_input(m), "{m}");
        }
    }

    #[test]
    fn unknown_models_do_not_accept_images() {
        for m in ["nope", "", "gpt-x", "anthropic.claude-opus-5-5"] {
            assert!(!supports_image_input(m), "{m}");
        }
    }

    #[test]
    fn adaptive_thinking_flags() {
        for m in KNOWN_MODELS {
            let expected = *m != "claude-haiku-4-5";
            assert_eq!(model_info(m).unwrap().adaptive_thinking, expected, "{m}");
            assert_eq!(supports_adaptive_thinking(m), expected, "{m}");
        }
        assert!(!supports_adaptive_thinking("nope"));
    }

    #[test]
    fn haiku_4_5_is_a_claude_model_with_images() {
        let m = model_info("claude-haiku-4-5").unwrap();
        assert_eq!(m.family, ModelFamily::Claude);
        assert!(m.image_input);
        assert!(!m.adaptive_thinking);
        assert_eq!(
            provider_model_id(ProviderKind::Bedrock, "claude-haiku-4-5").as_deref(),
            Some("anthropic.claude-haiku-4-5")
        );
        assert_eq!(
            provider_model_id(ProviderKind::Anthropic, "claude-haiku-4-5").as_deref(),
            Some("claude-haiku-4-5")
        );
        assert_eq!(
            provider_model_id(ProviderKind::OpenAi, "claude-haiku-4-5"),
            None
        );
    }

    #[test]
    fn families() {
        assert_eq!(model_family("claude-opus-5-5"), Some(ModelFamily::Claude));
        assert_eq!(model_family("gpt-6.1-sol"), Some(ModelFamily::OpenAi));
        assert_eq!(model_family("gpt-x"), None);
        assert_eq!(
            family_models(ModelFamily::OpenAi).collect::<Vec<_>>(),
            ["gpt-6-astra", "gpt-6.1-sol", "gpt-6.1-terra", "gpt-6-luna"]
        );
        assert_eq!(
            ModelFamily::Claude.first_party_provider(),
            ProviderKind::Anthropic
        );
        assert_eq!(
            ModelFamily::OpenAi.first_party_provider(),
            ProviderKind::OpenAi
        );
    }

    #[test]
    fn anthropic_ids_are_first_party_ids() {
        for m in family_models(ModelFamily::Claude) {
            assert_eq!(
                provider_model_id(ProviderKind::Anthropic, m).as_deref(),
                Some(m)
            );
        }
    }

    #[test]
    fn openai_ids_are_first_party_ids() {
        for m in family_models(ModelFamily::OpenAi) {
            assert_eq!(
                provider_model_id(ProviderKind::OpenAi, m).as_deref(),
                Some(m)
            );
        }
    }

    #[test]
    fn bedrock_ids_have_anthropic_prefix() {
        assert_eq!(
            provider_model_id(ProviderKind::Bedrock, "claude-opus-5-5").as_deref(),
            Some("anthropic.claude-opus-5-5")
        );
        assert_eq!(
            provider_model_id(ProviderKind::Bedrock, "claude-sonnet-5-5").as_deref(),
            Some("anthropic.claude-sonnet-5-5")
        );
        assert_eq!(
            provider_model_id(ProviderKind::Bedrock, "claude-haiku-5-5").as_deref(),
            Some("anthropic.claude-haiku-5-5")
        );
    }

    #[test]
    fn providers_do_not_serve_other_families() {
        assert_eq!(
            provider_model_id(ProviderKind::Bedrock, "gpt-6.1-sol"),
            None
        );
        assert_eq!(
            provider_model_id(ProviderKind::Anthropic, "gpt-6.1-sol"),
            None
        );
        assert_eq!(
            provider_model_id(ProviderKind::OpenAi, "claude-opus-5-5"),
            None
        );
    }

    #[test]
    fn unknown_models_are_rejected_for_all_providers() {
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::Bedrock,
            ProviderKind::OpenAi,
        ] {
            assert_eq!(provider_model_id(kind, "claude-opus-9"), None);
            // Already-prefixed Bedrock ids are not first-party ids.
            assert_eq!(provider_model_id(kind, "anthropic.claude-opus-5-5"), None);
            assert_eq!(provider_model_id(kind, ""), None);
        }
        let err = resolve_model(ProviderKind::Bedrock, "gpt-x").unwrap_err();
        assert_eq!(err, UnknownModel("gpt-x".into()));
        let msg = err.to_string();
        assert!(msg.contains("gpt-x"), "{msg}");
        assert!(msg.contains("claude-opus-5-5"), "{msg}");
    }
}
