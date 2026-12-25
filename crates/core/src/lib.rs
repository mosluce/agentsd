//! Core domain types and adapter traits for the agents platform.
//!
//! The rest of the workspace depends on this crate; this crate depends on no
//! channel, connector or sandbox implementation. New adapters (LINE,
//! Slack, GitHub, …) implement the traits defined here.

pub mod agent;
pub mod channel;
pub mod config;
pub mod connector;
pub mod host_fs;
pub mod ids;
pub mod image;
pub mod inbound;
pub mod order;
pub mod rate_limit;
pub mod sandbox;
pub mod tool;
pub mod workspace_file;

pub use agent::{
    AgentSpec, EffectiveModel, PlatformModel, ProgressDisplay, ResourceLimits, effective_model,
};
pub use ids::{
    AgentId, AgentKey, BillingAccountId, InvalidUuidId, RunId, TenantId, TenantRole, TenantStatus,
    UnknownVariant,
};

#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(any(test, feature = "testing"))]
pub mod testing_tool_sandbox;
