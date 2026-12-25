//! Pre-fire checks that depend on platform state the scheduler does not own
//! (tenant status, quota, agent availability).

use std::fmt;

use agents_core::{AgentKey, TenantId};
use async_trait::async_trait;

use crate::ScheduleDelivery;

/// Why a scheduled run is not executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The tenant is suspended (or being deleted). Nothing is recorded and
    /// the schedule is left untouched, so the usual catch-up rules apply
    /// once the tenant is resumed.
    Suspended,
    /// The tenant's monthly quota is used up. The fire time is consumed and a
    /// `skipped` run with the detail `quota` is recorded.
    Quota,
    /// The agent no longer exists. The schedule is left untouched.
    AgentMissing,
    /// The agent is disabled. The schedule is left untouched.
    AgentDisabled,
}

impl SkipReason {
    /// Stable identifier, recorded as the detail of skipped runs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Suspended => "suspended",
            Self::Quota => "quota",
            Self::AgentMissing => "agent_missing",
            Self::AgentDisabled => "agent_disabled",
        }
    }
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome of [`RunGate::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    Run,
    Skip(SkipReason),
}

/// Decides whether a scheduled (or manually triggered) run may start now.
/// The platform plugs in the real tenant status and quota checks.
#[async_trait]
pub trait RunGate: Send + Sync {
    async fn check(&self, tenant: TenantId, agent: AgentKey) -> GateDecision;
}

/// Gate that allows every run. Used by tests and setups without tenant
/// checks.
#[derive(Debug, Default, Clone, Copy)]
pub struct AllowAll;

#[async_trait]
impl RunGate for AllowAll {
    async fn check(&self, _tenant: TenantId, _agent: AgentKey) -> GateDecision {
        GateDecision::Run
    }
}

/// Checked right before a scheduled (or manually triggered) run executes:
/// whether its result can still reach the destination (e.g. a LINE group
/// that is still claimed by the tenant, line-shared-oa 7.1). A refusal
/// means the prompt is NOT executed: the run is recorded as failed with a
/// delivery failure, and the schedule stays enabled and keeps its cadence.
/// Destinations a check does not know about must pass.
#[async_trait]
pub trait DeliveryCheck: Send + Sync {
    /// `Err(reason)` when results cannot be delivered to `destination` of
    /// `tenant`; `reason` is shown in the console and must hold no secret.
    async fn check(&self, tenant: TenantId, destination: &ScheduleDelivery) -> Result<(), String>;
}
