//! Traits implemented by the platform (agentsd) on top of the store,
//! scheduler and connectors. This crate only depends on these traits.

use std::collections::HashMap;

use agents_core::{AgentId, AgentSpec};
use async_trait::async_trait;

/// A backend failure (e.g. a database error); shown to the user generically.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct BackendError(pub String);

/// Persistent channel → agent bindings.
#[async_trait]
pub trait Bindings: Send + Sync {
    async fn get(&self, channel_id: &str) -> Result<Option<AgentId>, BackendError>;
    /// Bind `channel_id` to `agent`; returns the previously bound agent.
    async fn bind(
        &self,
        channel_id: &str,
        agent: &AgentId,
        by_user: &str,
    ) -> Result<Option<AgentId>, BackendError>;
    /// Remove the binding; returns the agent that was bound, if any.
    async fn unbind(&self, channel_id: &str) -> Result<Option<AgentId>, BackendError>;
}

/// What the adapter needs to know about an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInfo {
    pub name: String,
    pub disabled: bool,
}

#[async_trait]
pub trait AgentDirectory: Send + Sync {
    async fn lookup(&self, agent: &AgentId) -> Option<AgentInfo>;

    /// The tenant's default agent (the agent that handles its owners'
    /// direct messages), or `None` when none is set or it no longer exists.
    /// Read on every direct message, so a change in the console applies to
    /// the next message. Directories without direct messages have none.
    async fn default_agent(&self) -> Result<Option<AgentId>, BackendError> {
        Ok(None)
    }
}

/// [`AgentDirectory`] over the configured agents.
#[derive(Debug, Clone, Default)]
pub struct StaticAgentDirectory {
    agents: HashMap<AgentId, AgentInfo>,
    direct: Option<AgentId>,
}

impl StaticAgentDirectory {
    pub fn from_specs<'a>(specs: impl IntoIterator<Item = &'a AgentSpec>) -> Self {
        Self {
            agents: specs
                .into_iter()
                .map(|s| {
                    let info = AgentInfo {
                        name: s.name.clone(),
                        disabled: s.disabled,
                    };
                    (s.id.clone(), info)
                })
                .collect(),
            direct: None,
        }
    }

    /// The same directory with `agent` as the default agent.
    pub fn with_default_agent(mut self, agent: AgentId) -> Self {
        self.direct = Some(agent);
        self
    }
}

#[async_trait]
impl AgentDirectory for StaticAgentDirectory {
    async fn lookup(&self, agent: &AgentId) -> Option<AgentInfo> {
        self.agents.get(agent).cloned()
    }

    async fn default_agent(&self) -> Result<Option<AgentId>, BackendError> {
        Ok(self.direct.clone())
    }
}

/// Who runs a management command, for which agent, from which channel.
///
/// `channel_id` is the bound text channel (the parent channel when the
/// command is run inside a thread).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandContext {
    pub agent: AgentId,
    pub channel_id: String,
    pub user_id: String,
}

/// A user-facing reply on success, or a user-facing error message.
pub type CommandResult = Result<String, String>;

/// Backend of `/schedule …`.
#[async_trait]
pub trait ScheduleCommands: Send + Sync {
    async fn add(
        &self,
        ctx: &CommandContext,
        cron: &str,
        timezone: Option<&str>,
        prompt: &str,
    ) -> CommandResult;
    async fn list(&self, ctx: &CommandContext) -> CommandResult;
    async fn pause(&self, ctx: &CommandContext, schedule_id: &str) -> CommandResult;
    async fn resume(&self, ctx: &CommandContext, schedule_id: &str) -> CommandResult;
    async fn delete(&self, ctx: &CommandContext, schedule_id: &str) -> CommandResult;
    async fn run(&self, ctx: &CommandContext, schedule_id: &str) -> CommandResult;
}
