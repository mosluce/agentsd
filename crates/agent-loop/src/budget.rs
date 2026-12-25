//! The spending hook of the loop (multi-tenancy design D9).
//!
//! The platform pays for model calls, so every tenant has a monthly quota.
//! [`AgentLoop`](crate::AgentLoop) asks its [`BudgetGuard`] before **every**
//! model call whether the agent's tenant may spend more, and tells it about
//! the cost of every usage row it records. When the guard refuses, the run
//! ends with [`RunResult::QuotaExhausted`](crate::RunResult::QuotaExhausted)
//! without calling the model again.
//!
//! The check happens before a call, so the call that crosses the quota is
//! still made; its cost (bounded by `max_tokens` times the unit price) is
//! the most a run can overshoot.

use agents_core::AgentSpec;
use async_trait::async_trait;

/// Decides whether a tenant may make another model call.
#[async_trait]
pub trait BudgetGuard: Send + Sync {
    /// Whether `agent`'s tenant may make another model call now.
    async fn allows(&self, agent: &AgentSpec) -> bool;

    /// A model call of `agent` was metered at `cost_micros` (micro-USD).
    /// Called once per usage row, also when storing the row failed (the cost
    /// was incurred either way).
    async fn recorded(&self, agent: &AgentSpec, cost_micros: u64);
}

/// A guard that never refuses (the default of a loop without a guard).
#[derive(Debug, Clone, Copy, Default)]
pub struct Unlimited;

#[async_trait]
impl BudgetGuard for Unlimited {
    async fn allows(&self, _agent: &AgentSpec) -> bool {
        true
    }

    async fn recorded(&self, _agent: &AgentSpec, _cost_micros: u64) {}
}
