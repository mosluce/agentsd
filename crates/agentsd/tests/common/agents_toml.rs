//! Test fixtures: agents written as `[[agent]]` TOML tables (the format of
//! the removed configuration-file agents), created in the well-known test
//! tenant through the store, the way the console would create them.

use std::path::Path;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::testing::TEST_TENANT_ID;
use agents_core::{AgentId, AgentKey, AgentSpec, ResourceLimits};
use agents_store::Store;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    agent: Vec<AgentToml>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Resources {
    cpus: Option<f64>,
    memory_mb: Option<u64>,
    pids: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentToml {
    id: String,
    name: String,
    instructions: String,
    #[serde(default)]
    connectors: Vec<String>,
    #[serde(default)]
    resources: Resources,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Effort,
    #[serde(default)]
    network: NetworkMode,
}

/// The specs of the `[[agent]]` tables in `text`, in the test tenant, with
/// slug-derived keys and the directory's workspace layout under `data_dir`.
pub fn specs(text: &str, data_dir: &Path, defaults: ResourceLimits) -> Vec<AgentSpec> {
    let file: File = toml::from_str(text).expect("valid [[agent]] fixture");
    file.agent
        .into_iter()
        .map(|a| {
            let id = AgentId::new(&a.id).expect("valid agent id");
            let key = AgentKey::derive(TEST_TENANT_ID, &id);
            AgentSpec {
                tenant_id: TEST_TENANT_ID,
                key,
                workspace_dir: agents_tenancy::workspace_dir(data_dir, TEST_TENANT_ID, key),
                id,
                name: a.name,
                instructions: a.instructions,
                connectors: a.connectors,
                resources: ResourceLimits {
                    cpus: a.resources.cpus.unwrap_or(defaults.cpus),
                    memory_mb: a.resources.memory_mb.unwrap_or(defaults.memory_mb),
                    pids: a.resources.pids.unwrap_or(defaults.pids),
                },
                disabled: a.disabled,
                model: a
                    .model
                    .unwrap_or_else(|| agents_core::agent::DEFAULT_MODEL.to_owned()),
                effort: a.effort,
                network: a.network,
            }
        })
        .collect()
}

/// Creates the agents of `text` in the test tenant (and their workspaces).
pub async fn create(
    store: &Store,
    text: &str,
    data_dir: &Path,
    defaults: ResourceLimits,
) -> Vec<AgentSpec> {
    let specs = specs(text, data_dir, defaults);
    agents_store::testing::register_test_agents(store, &specs)
        .await
        .expect("create test agents");
    for s in &specs {
        std::fs::create_dir_all(&s.workspace_dir).unwrap();
    }
    specs
}
