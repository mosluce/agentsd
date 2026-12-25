//! Usage metering for model calls (design D6, task 6.5).

use agents_core::config::PricingEntry;
use agents_core::{AgentSpec, RunId};
use agents_model::{ProviderKind, Usage, provider_model_id};
use agents_store::usage::{TokenCounts, UnitPrices, cost_micros};
use agents_store::{CallKind, ConversationId, CredentialSource, Store, UsageMeta, UsageRecord};

use crate::budget::BudgetGuard;

/// Price table keyed by `(provider, model)`.
#[derive(Debug, Clone, Default)]
pub struct Pricing {
    entries: Vec<PricingEntry>,
}

impl Pricing {
    pub fn new(entries: Vec<PricingEntry>) -> Self {
        Self { entries }
    }

    /// Unit prices for `provider` (`anthropic` / `bedrock`) and the
    /// first-party `model` id.
    pub fn unit_prices(&self, provider: &str, model: &str) -> Option<UnitPrices> {
        self.entries
            .iter()
            .find(|e| e.provider.as_str() == provider && e.model == model)
            .map(|e| UnitPrices {
                input_per_mtok_micros: e.input_per_mtok_micros,
                output_per_mtok_micros: e.output_per_mtok_micros,
                cache_write_per_mtok_micros: e.cache_write_per_mtok_micros,
                cache_read_per_mtok_micros: e.cache_read_per_mtok_micros,
            })
    }

    /// Whether the table has a price for `model` with `provider`.
    pub fn has_price(&self, provider: &str, model: &str) -> bool {
        self.unit_prices(provider, model).is_some()
    }

    /// Cost of `usage` in micro-USD. A missing price yields 0 and a warning
    /// (the loop never calls a model without a price, see
    /// [`model_available`], so this only happens if the table changes
    /// mid-run).
    pub fn cost(&self, provider: &str, model: &str, usage: &Usage) -> u64 {
        match self.unit_prices(provider, model) {
            Some(prices) => cost_micros(token_counts(usage), prices),
            None => {
                tracing::warn!(
                    provider,
                    model,
                    "no pricing entry for model; recording usage with cost 0"
                );
                0
            }
        }
    }
}

/// Whether `model` is usable with `provider`: it is in the platform's
/// model catalog and `pricing` has a price for it with that provider.
pub fn model_available(provider: ProviderKind, pricing: &Pricing, model: &str) -> bool {
    provider_model_id(provider, model).is_some() && pricing.has_price(provider.as_str(), model)
}

/// Who a metered model call is attributed to (one run of one agent).
pub(crate) struct Meter<'a> {
    pub store: &'a Store,
    pub pricing: &'a Pricing,
    pub budget: &'a dyn BudgetGuard,
    pub agent: &'a AgentSpec,
    pub run_id: RunId,
    pub conversation: ConversationId,
    pub provider: ProviderKind,
    pub source: CredentialSource,
}

impl Meter<'_> {
    /// Records one usage row of `kind` per provider attempt, with the run's
    /// credential source. Tenant-key calls of a model without a price cost
    /// 0 and are marked unpriced; only platform costs reach the budget
    /// (conversation-compaction D6: compaction calls count like turns).
    pub(crate) async fn record(&self, model: &str, attempts: &[Usage], kind: CallKind) {
        let provider = self.provider.as_str();
        // Tenant-key calls are billed by the provider (platform-fixed-model D4).
        let priced =
            self.source == CredentialSource::Platform && self.pricing.has_price(provider, model);
        let meta = UsageMeta {
            source: self.source,
            priced,
        };
        for usage in attempts {
            let tokens = token_counts(usage);
            let record = UsageRecord {
                agent_key: self.agent.key,
                conversation_id: Some(self.conversation),
                run_id: self.run_id,
                provider: provider.to_owned(),
                model: model.to_owned(),
                input_tokens: tokens.input_tokens,
                output_tokens: tokens.output_tokens,
                cache_creation_tokens: tokens.cache_creation_tokens,
                cache_read_tokens: tokens.cache_read_tokens,
                cost_micros: if priced {
                    self.pricing.cost(provider, model, usage)
                } else {
                    0
                },
            };
            if let Err(e) = self
                .store
                .tenant(self.agent.tenant_id)
                .record_usage_kind(&record, meta, kind)
                .await
            {
                tracing::error!(
                    agent = %self.agent.id,
                    run_id = %self.run_id,
                    call_kind = kind.as_str(),
                    error = %e,
                    "cannot record model usage"
                );
            }
            if self.source == CredentialSource::Platform {
                self.budget.recorded(self.agent, record.cost_micros).await;
            }
        }
    }
}

pub fn token_counts(usage: &Usage) -> TokenCounts {
    TokenCounts {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_creation_tokens: usage.cache_creation_input_tokens,
        cache_read_tokens: usage.cache_read_input_tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_core::config::ProviderKind;

    fn entry() -> PricingEntry {
        PricingEntry {
            provider: ProviderKind::Anthropic,
            model: "claude-opus-5-5".into(),
            input_per_mtok_micros: 4_000_000,
            output_per_mtok_micros: 20_000_000,
            cache_write_per_mtok_micros: 5_000_000,
            cache_read_per_mtok_micros: 200_000,
        }
    }

    #[test]
    fn spec_cost_example() {
        let p = Pricing::new(vec![entry()]);
        let usage = Usage {
            input_tokens: 1000,
            output_tokens: 500,
            ..Default::default()
        };
        assert_eq!(p.cost("anthropic", "claude-opus-5-5", &usage), 14_000);
    }

    #[test]
    fn availability_needs_catalog_and_price() {
        let p = Pricing::new(vec![entry()]);
        assert!(model_available(
            agents_model::ProviderKind::Anthropic,
            &p,
            "claude-opus-5-5"
        ));
        // In the catalog, no price.
        assert!(!model_available(
            agents_model::ProviderKind::Anthropic,
            &p,
            "claude-haiku-5-5"
        ));
        // Priced for another provider only.
        assert!(!model_available(
            agents_model::ProviderKind::Bedrock,
            &p,
            "claude-opus-5-5"
        ));
        // Priced but unknown to the catalog.
        let mut unknown = entry();
        unknown.model = "claude-opus-9".into();
        let p = Pricing::new(vec![unknown]);
        assert!(!model_available(
            agents_model::ProviderKind::Anthropic,
            &p,
            "claude-opus-9"
        ));
    }

    #[test]
    fn missing_price_is_zero_not_panic() {
        let p = Pricing::new(vec![entry()]);
        let usage = Usage {
            input_tokens: 1000,
            ..Default::default()
        };
        assert_eq!(p.cost("bedrock", "claude-opus-5-5", &usage), 0);
        assert_eq!(p.cost("anthropic", "claude-haiku-5-5", &usage), 0);
    }
}
