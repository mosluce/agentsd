//! Per-run tool registry (agent-tool-loop task 6.1).
//!
//! A registry is built for every run from exactly the tools that run may use
//! (sandbox tools plus the agent's enabled connector tools). Only tools in the
//! registry are offered to the model and only they can be called: a
//! `tool_use` naming anything else gets a "tool not found" error result and
//! nothing runs.

use std::collections::BTreeMap;
use std::sync::Arc;

use agents_core::tool::{Tool, ToolCategory, ToolOutput};
use serde_json::Value;

/// Building a registry failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    /// Two tools share a name; the model could not tell them apart.
    #[error("duplicate tool name: {0}")]
    DuplicateName(String),
    /// A tool's `definition()["name"]` differs from its `name()`.
    #[error("tool {name}: definition name {definition_name:?} does not match")]
    NameMismatch {
        name: String,
        definition_name: Option<String>,
    },
}

/// The tools of one run, keyed (and therefore ordered) by name.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRegistry")
            .field("tools", &self.tools.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl ToolRegistry {
    /// Builds the registry. Fails if two tools share a name or a tool's
    /// definition carries a different name than [`Tool::name`].
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Result<Self, RegistryError> {
        let mut map = BTreeMap::new();
        for tool in tools {
            let name = tool.name().to_owned();
            let definition_name = tool
                .definition()
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if definition_name.as_deref() != Some(name.as_str()) {
                return Err(RegistryError::NameMismatch {
                    name,
                    definition_name,
                });
            }
            if map.contains_key(&name) {
                return Err(RegistryError::DuplicateName(name));
            }
            map.insert(name, tool);
        }
        Ok(Self { tools: map })
    }

    /// Tool definitions for the request's `tools`, sorted by name so the
    /// prompt prefix is identical on every call of the same agent.
    pub fn definitions(&self) -> Vec<Value> {
        self.tools.values().map(|t| t.definition()).collect()
    }

    /// Tool names, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.keys().map(String::as_str)
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    /// The progress category of tool `name`; [`ToolCategory::Other`] for a
    /// name that is not in the registry.
    pub fn category(&self, name: &str) -> ToolCategory {
        self.get(name).map_or(ToolCategory::Other, |t| t.category())
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

/// A tool the platform used to offer and no longer does
/// (line-group-skill-edit-mode D5). Conversation histories may still hold
/// calls to it, which the model can copy; the "tool not found" result then
/// says it was retired and what to use instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetiredTool {
    /// The retired tool's name.
    pub name: &'static str,
    /// The tool doing its job now, when there is one.
    pub replacement: Option<&'static str>,
    /// Why it was retired, for the model.
    pub note: &'static str,
    /// What cannot be done when the run does not offer the replacement,
    /// completing "you cannot … in this conversation".
    pub unavailable: &'static str,
}

/// Every retired tool (line-group-skill-edit-mode D5). Add an entry when a
/// tool is retired; each replacement must be a tool the platform offers
/// (agentsd tests check this).
pub const RETIRED_TOOLS: &[RetiredTool] = &[RetiredTool {
    name: "skill_propose",
    replacement: Some("skill_write"),
    note: "skills are no longer proposed or approved",
    unavailable: "change skills",
}];

/// The [`RETIRED_TOOLS`] entry of `name`, if that tool was retired.
pub fn retired_tool(name: &str) -> Option<&'static RetiredTool> {
    RETIRED_TOOLS.iter().find(|t| t.name == name)
}

/// The error result for a `tool_use` naming a tool that is not offered.
pub fn tool_not_found(name: &str) -> ToolOutput {
    ToolOutput::error(format!("tool not found: {name}"))
}

/// The error result for a `tool_use` naming a tool `registry` does not
/// offer: [`tool_not_found`], plus, for a retired tool ([`RETIRED_TOOLS`]),
/// why it is gone and either the replacement to use (when the run offers
/// it) or that this cannot be done in this conversation
/// (line-group-skill-edit-mode D5).
pub fn unknown_tool(registry: &ToolRegistry, name: &str) -> ToolOutput {
    let Some(retired) = retired_tool(name) else {
        return tool_not_found(name);
    };
    let text = match retired.replacement {
        Some(replacement) if registry.get(replacement).is_some() => format!(
            "tool not found: {name}. This tool was retired: {note}; use {replacement}, which applies the change immediately.",
            note = retired.note,
        ),
        _ => format!(
            "tool not found: {name}. This tool was retired: {note}; you cannot {what} in this conversation.",
            note = retired.note,
            what = retired.unavailable,
        ),
    };
    ToolOutput::error(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_core::tool::{ToolContext, ToolFatal};
    use async_trait::async_trait;
    use serde_json::json;

    struct Named(&'static str, &'static str);

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn definition(&self) -> Value {
            json!({"name": self.1, "description": "d", "input_schema": {"type": "object"}})
        }
        async fn call(&self, _: &ToolContext<'_>, _: Value) -> Result<ToolOutput, ToolFatal> {
            Ok(ToolOutput::ok("x"))
        }
    }

    fn tool(name: &'static str) -> Arc<dyn Tool> {
        Arc::new(Named(name, name))
    }

    #[test]
    fn definitions_are_sorted_by_name() {
        let reg = ToolRegistry::new(vec![tool("zeta"), tool("alpha"), tool("mid")]).unwrap();
        let names: Vec<_> = reg
            .definitions()
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["alpha", "mid", "zeta"]);
        assert_eq!(reg.names().collect::<Vec<_>>(), ["alpha", "mid", "zeta"]);
        assert_eq!(reg.len(), 3);
    }

    #[test]
    fn duplicate_names_are_rejected_naming_the_tool() {
        let err = ToolRegistry::new(vec![tool("bash"), tool("x"), tool("bash")]).unwrap_err();
        assert_eq!(err, RegistryError::DuplicateName("bash".into()));
        assert!(err.to_string().contains("bash"));
    }

    #[test]
    fn definition_name_must_match() {
        let err = ToolRegistry::new(vec![Arc::new(Named("a", "b"))]).unwrap_err();
        assert!(matches!(err, RegistryError::NameMismatch { ref name, .. } if name == "a"));
    }

    #[test]
    fn unknown_tool_lookup() {
        let reg = ToolRegistry::new(vec![tool("bash")]).unwrap();
        assert!(reg.get("bash").is_some());
        assert!(reg.get("gdrive_read_file").is_none());
        let out = tool_not_found("gdrive_read_file");
        assert!(out.is_error);
        assert_eq!(out.content, "tool not found: gdrive_read_file");
    }

    #[test]
    fn retired_tool_points_to_its_offered_replacement() {
        // spec agent-runtime「呼叫已退役的技能提案工具」
        let reg = ToolRegistry::new(vec![tool("bash"), tool("skill_write")]).unwrap();
        let out = unknown_tool(&reg, "skill_propose");
        assert!(out.is_error);
        assert_eq!(
            out.content,
            "tool not found: skill_propose. This tool was retired: skills are no longer proposed or approved; use skill_write, which applies the change immediately."
        );
    }

    #[test]
    fn retired_tool_without_its_replacement_says_it_cannot_be_done() {
        // spec agent-runtime「已退役工具且沒有替代工具」
        let reg = ToolRegistry::new(vec![tool("bash"), tool("skill_read")]).unwrap();
        let out = unknown_tool(&reg, "skill_propose");
        assert!(out.is_error);
        assert_eq!(
            out.content,
            "tool not found: skill_propose. This tool was retired: skills are no longer proposed or approved; you cannot change skills in this conversation."
        );
    }

    #[test]
    fn other_unknown_tools_keep_the_plain_message() {
        let reg = ToolRegistry::new(vec![tool("skill_write")]).unwrap();
        for name in ["gdrive_read_file", "skill_proposal", "SKILL_PROPOSE"] {
            assert_eq!(unknown_tool(&reg, name), tool_not_found(name));
            assert_eq!(
                unknown_tool(&reg, name).content,
                format!("tool not found: {name}")
            );
        }
    }

    #[test]
    fn retired_table_is_well_formed() {
        for (i, t) in RETIRED_TOOLS.iter().enumerate() {
            assert!(!t.name.is_empty() && !t.note.is_empty() && !t.unavailable.is_empty());
            assert_ne!(t.replacement, Some(t.name));
            assert!(RETIRED_TOOLS[..i].iter().all(|o| o.name != t.name));
            assert_eq!(retired_tool(t.name), Some(t));
        }
    }

    #[test]
    fn empty_registry() {
        let reg = ToolRegistry::new(vec![]).unwrap();
        assert!(reg.is_empty());
        assert!(reg.definitions().is_empty());
    }
}
