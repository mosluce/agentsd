//! Tenant-aware runtime services shared by the daemon, the console and the
//! scheduler (multi-tenancy design D5, D8, D9):
//!
//! - [`directory`]: [`AgentDirectory`], the cached, hot-reloaded view of all
//!   agent definitions, and the only write path for them (DB first, then
//!   cache, then a [`DirectoryEvent`]); it also owns the agents' workspace
//!   directories.
//! - [`quota`]: [`QuotaTracker`], each tenant's spend in the current UTC
//!   month against its monthly quota.
//! - [`limiter`]: [`RunLimiter`], the platform-wide and per-tenant limits on
//!   concurrent runs.
//! - [`events`]: [`TenantEvent`], what changed about a tenant, mapped from
//!   the store's event log so the daemon can dispatch it.
//!
//! Nothing here holds or logs secrets.

pub mod directory;
pub mod events;
pub mod limiter;
pub mod permissions;
pub mod quota;

pub use directory::{
    AgentDirectory, DirectoryConfig, DirectoryError, DirectoryEvent, RUN_TRACE_DIR, RunCanceller,
    agent_dir, agent_trace_dir, tenant_dir, tenant_trace_dir, workspace_dir,
};
pub use events::TenantEvent;
pub use limiter::{RunLimiter, RunPermit};
pub use permissions::{ConvergeReport, converge_tenant_permissions};
pub use quota::{Now, QuotaState, QuotaTracker};
