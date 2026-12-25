//! Resolved, runtime-facing description of an agent.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, AgentKey, TenantId};
use crate::sandbox::NetworkMode;

/// Reasoning effort sent to the model (agent-tool-loop design D10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

/// What a channel does with the progress message of a chat run
/// (discord-progress-feedback design D6). Stored per agent; default
/// [`ProgressDisplay::Delete`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressDisplay {
    /// No progress message (status reactions and typing only).
    Off,
    /// Show progress while running; delete the message when the run succeeds.
    #[default]
    Delete,
    /// Collapse the message into a one-line summary when the run succeeds.
    Collapse,
    /// Keep the full step list when the run succeeds.
    Keep,
}

impl ProgressDisplay {
    pub const ALL: [ProgressDisplay; 4] = [Self::Off, Self::Delete, Self::Collapse, Self::Keep];

    /// The stored / form value (`off`, `delete`, `collapse`, `keep`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Delete => "delete",
            Self::Collapse => "collapse",
            Self::Keep => "keep",
        }
    }
}

impl std::fmt::Display for ProgressDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An unknown [`ProgressDisplay`] value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid progress display {0:?}: expected off, delete, collapse or keep")]
pub struct InvalidProgressDisplay(pub String);

impl std::str::FromStr for ProgressDisplay {
    type Err = InvalidProgressDisplay;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|v| v.as_str() == s)
            .ok_or_else(|| InvalidProgressDisplay(s.to_owned()))
    }
}

/// Model of agent fixtures in tests. The console defaults new agents to the
/// platform model ([`PlatformModel`]), not to this.
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";

/// The one model and effort the platform serves with its own credentials
/// (platform-fixed-model D1); from `[model_provider] model` / `effort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformModel {
    pub model: String,
    pub effort: Effort,
}

/// The model and effort a run of an agent uses (platform-fixed-model D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveModel<'a> {
    pub model: &'a str,
    pub effort: Effort,
    /// `true`: the tenant's own key for the agent model's family is used;
    /// `false`: platform credentials with the platform model and effort.
    pub tenant_key: bool,
}

/// Which model and effort a run uses: the agent's own when the tenant
/// registered a key for its model's family (`tenant_has_key`; `false` for a
/// model the catalog no longer knows), the platform's otherwise. The only
/// place this rule lives: the loop, the quota gates and the console all
/// call it (platform-fixed-model D2).
pub fn effective_model<'a>(
    agent_model: &'a str,
    agent_effort: Effort,
    tenant_has_key: bool,
    platform: &'a PlatformModel,
) -> EffectiveModel<'a> {
    if tenant_has_key {
        EffectiveModel {
            model: agent_model,
            effort: agent_effort,
            tenant_key: true,
        }
    } else {
        EffectiveModel {
            model: &platform.model,
            effort: platform.effort,
            tenant_key: false,
        }
    }
}

/// Container resource limits for one agent execution.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ResourceLimits {
    /// CPU quota in cores (e.g. `1.5`).
    pub cpus: f64,
    /// Memory limit in MiB.
    pub memory_mb: u64,
    /// Maximum number of processes inside the container.
    pub pids: i64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            cpus: 1.0,
            memory_mb: 2048,
            pids: 512,
        }
    }
}

/// Everything the platform needs to run an agent, after merging the agent's
/// configuration with global defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSpec {
    /// Owning tenant.
    pub tenant_id: TenantId,
    /// Internal identity (storage key, directory name); see [`AgentKey`].
    pub key: AgentKey,
    /// Tenant-local slug shown to users; see [`AgentId`].
    pub id: AgentId,
    pub name: String,
    /// System instructions appended to the platform's base system prompt.
    pub instructions: String,
    /// Enabled connector ids, e.g. `gdrive`.
    pub connectors: Vec<String>,
    pub resources: ResourceLimits,
    /// Host path of the agent's workspace; mounted at `/workspace`.
    pub workspace_dir: PathBuf,
    pub disabled: bool,
    /// Model id, e.g. `claude-opus-5-5`.
    pub model: String,
    pub effort: Effort,
    /// Network access of the agent's tool sandbox.
    pub network: NetworkMode,
}

impl AgentSpec {
    pub fn has_connector(&self, connector_id: &str) -> bool {
        self.connectors.iter().any(|c| c == connector_id)
    }
}

#[cfg(test)]
mod effective_model_tests {
    use super::*;

    fn platform() -> PlatformModel {
        PlatformModel {
            model: "claude-sonnet-5".into(),
            effort: Effort::Medium,
        }
    }

    #[test]
    fn tenant_key_keeps_the_agent_choice() {
        let p = platform();
        let e = effective_model("claude-opus-5-5", Effort::High, true, &p);
        assert_eq!(
            e,
            EffectiveModel {
                model: "claude-opus-5-5",
                effort: Effort::High,
                tenant_key: true
            }
        );
    }

    #[test]
    fn without_a_key_the_platform_model_and_effort_win() {
        let p = platform();
        let e = effective_model("gpt-6.1-sol", Effort::Max, false, &p);
        assert_eq!(
            e,
            EffectiveModel {
                model: "claude-sonnet-5",
                effort: Effort::Medium,
                tenant_key: false
            }
        );
    }
}
