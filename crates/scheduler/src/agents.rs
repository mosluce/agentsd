//! Where the scheduler finds agents: across all tenants, always current.

use agents_core::{AgentId, AgentSpec, TenantId};

/// The agents whose schedules the scheduler executes. The platform plugs in
/// its shared agent directory, so agents created, edited, disabled or
/// deleted in the web console are seen on the next tick without a restart.
pub trait ScheduleAgents: Send + Sync {
    /// Every agent of every tenant, including disabled ones.
    fn all(&self) -> Vec<AgentSpec>;

    /// `tenant`'s agent with the tenant-local id `slug`. An agent of another
    /// tenant is never returned.
    fn by_slug(&self, tenant: TenantId, slug: &AgentId) -> Option<AgentSpec>;
}

/// A fixed set of agents (tests and tools).
#[derive(Debug, Clone, Default)]
pub struct StaticAgents(pub Vec<AgentSpec>);

impl StaticAgents {
    pub fn new(agents: Vec<AgentSpec>) -> Self {
        Self(agents)
    }
}

impl ScheduleAgents for StaticAgents {
    fn all(&self) -> Vec<AgentSpec> {
        self.0.clone()
    }

    fn by_slug(&self, tenant: TenantId, slug: &AgentId) -> Option<AgentSpec> {
        self.0
            .iter()
            .find(|a| a.tenant_id == tenant && &a.id == slug)
            .cloned()
    }
}
