//! Blind acceptance (independent tester) for drive-connector-onboarding:
//! 「引導使用者啟用 Drive」 and the directory's connector switch. (The
//! Discord `/drive` commands were removed by connectors-to-console.)

mod acc3;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use acc3::*;
use agents_agent_loop::PlatformFeatures;
use agents_agent_loop::prompt::{GDRIVE_CONNECTOR, system_blocks_with};
use agents_agent_loop::testing::text_response;
use agents_core::testing::{TEST_TENANT_ID, agent_spec};
use agents_core::tool::{Tool, ToolContext, ToolFatal, ToolOutput};
use agents_core::{AgentId, TenantId};
use agents_store::{AgentDefinition, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use serde_json::{Value, json};

fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

fn def(slug: &str, connectors: &[&str]) -> AgentDefinition {
    let b = agent_spec(slug);
    AgentDefinition {
        slug: id(slug),
        name: format!("Agent {slug}"),
        model: b.model,
        effort: b.effort,
        network: b.network,
        instructions: "be brief, 請簡短".into(),
        connectors: connectors.iter().map(|s| (*s).to_owned()).collect(),
        resources: None,
        disabled: false,
    }
}

async fn fixture(defs: Vec<AgentDefinition>) -> (Store, Arc<AgentDirectory>, tempfile::TempDir) {
    let store = Store::open_in_memory().await.unwrap();
    // registers the test tenant
    agents_store::testing::register_test_agents(&store, &[agent_spec("seed")])
        .await
        .unwrap();
    let data = tempfile::tempdir().unwrap();
    let dir = Arc::new(
        AgentDirectory::load(
            store.clone(),
            DirectoryConfig {
                data_dir: data.path().to_owned(),
                default_resources: Default::default(),
            },
        )
        .await
        .unwrap(),
    );
    for d in defs {
        dir.create(TEST_TENANT_ID, d).await.unwrap();
    }
    (store, dir, data)
}

#[tokio::test]
async fn directory_enable_connector_is_idempotent_and_tenant_scoped() {
    let (_store, dir, _d) = fixture(vec![def("a", &["x"])]).await;
    let key = dir.by_slug(TEST_TENANT_ID, &id("a")).unwrap().key;
    let (spec, added) = dir
        .enable_connector(TEST_TENANT_ID, key, "gdrive")
        .await
        .unwrap()
        .unwrap();
    assert!(added && spec.has_connector("gdrive") && spec.has_connector("x"));
    let (_, added) = dir
        .enable_connector(TEST_TENANT_ID, key, "gdrive")
        .await
        .unwrap()
        .unwrap();
    assert!(!added);
    let wrong = dir
        .enable_connector(TenantId::random(), key, "gdrive")
        .await
        .unwrap();
    assert!(wrong.is_none());
}

// ------------------------------------------------ system prompt

const HINT: &str = "connect Google Drive there";

fn sys(agent: &agents_core::AgentSpec, gdrive: bool) -> String {
    serde_json::to_string(&system_blocks_with(
        agent,
        &PlatformFeatures {
            gdrive,
            ..Default::default()
        },
    ))
    .unwrap()
}

#[test]
fn prompt_hint_only_when_platform_has_drive_and_agent_lacks_connector() {
    let off = agent_spec("a");
    let mut on = agent_spec("a");
    on.connectors = vec![GDRIVE_CONNECTOR.into()];
    let mut other = agent_spec("a");
    other.connectors = vec!["other".into()];

    assert!(sys(&off, true).contains(HINT));
    assert!(sys(&other, true).contains(HINT));
    assert!(!sys(&off, false).contains(HINT));
    assert!(!sys(&other, false).contains(HINT));
    assert!(!sys(&on, true).contains(HINT));
    assert!(!sys(&on, false).contains(HINT));
    assert_eq!(sys(&off, true), sys(&off, true));
    assert_eq!(sys(&off, false), sys(&off, false));
    assert_ne!(sys(&off, true), sys(&off, false));
}

#[test]
fn prompt_hint_coexists_with_agent_instructions() {
    let mut a = agent_spec("a");
    a.instructions = "Always answer in Chinese.".into();
    let s = sys(&a, true);
    assert!(s.contains(HINT) && s.contains("Always answer in Chinese."));
    assert_eq!(s, sys(&a, true));
}

struct DriveTool;
#[async_trait::async_trait]
impl Tool for DriveTool {
    fn name(&self) -> &str {
        "gdrive_x"
    }
    fn definition(&self) -> Value {
        json!({"name": "gdrive_x", "description": "x", "input_schema": {"type": "object"}})
    }
    async fn call(&self, _c: &ToolContext<'_>, _i: Value) -> Result<ToolOutput, ToolFatal> {
        unreachable!("never called")
    }
}

#[tokio::test]
async fn assembled_platform_prompt_stable_across_turns_and_gated_by_wiring() {
    let sys_of = |p: &Plat, i: usize| serde_json::to_string(&p.requests()[i].system).unwrap();

    let p = Plat::with(Opts {
        agents: agent("alpha", ""),
        gdrive_tools: Some(vec![Arc::new(DriveTool)]),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("ok"));
    p.fake.push_response(text_response("ok2"));
    p.say("c", "t", "我要使用 google drive").await;
    p.say("c", "t", "again").await;
    assert!(sys_of(&p, 0).contains(HINT));
    assert_eq!(sys_of(&p, 0), sys_of(&p, 1), "byte-identical across turns");

    let p = Plat::with(Opts {
        agents: agent("alpha", ""),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("ok"));
    p.say("c", "t", "我要使用 google drive").await;
    assert!(!sys_of(&p, 0).contains(HINT));

    let p = Plat::with(Opts {
        agents: agent("alpha", "connectors = [\"gdrive\"]"),
        gdrive_tools: Some(vec![Arc::new(DriveTool)]),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("ok"));
    p.say("c", "t", "hi").await;
    assert!(!sys_of(&p, 0).contains(HINT));
    assert!(tool_names(&p.requests()[0]).contains(&"gdrive_x".to_owned()));
}

/// connectors-to-console D6: disconnecting in the console turns the
/// connector off, keeping every other field.
#[tokio::test]
async fn directory_disable_connector_keeps_other_fields_and_is_tenant_scoped() {
    let mut d = def("a", &["x", "gdrive", "gcal"]);
    d.disabled = true;
    let (store, dir, _d) = fixture(vec![d]).await;
    let key = dir.by_slug(TEST_TENANT_ID, &id("a")).unwrap().key;
    let before = store
        .tenant(TEST_TENANT_ID)
        .agent_record(key)
        .await
        .unwrap()
        .unwrap()
        .definition;
    let wrong = dir
        .disable_connector(TenantId::random(), key, "gdrive")
        .await
        .unwrap();
    assert!(wrong.is_none());
    let (spec, removed) = dir
        .disable_connector(TEST_TENANT_ID, key, "gdrive")
        .await
        .unwrap()
        .unwrap();
    assert!(removed && !spec.has_connector("gdrive"));
    assert!(spec.has_connector("x") && spec.has_connector("gcal") && spec.disabled);
    let after = store
        .tenant(TEST_TENANT_ID)
        .agent_record(key)
        .await
        .unwrap()
        .unwrap()
        .definition;
    let mut expected = before;
    expected.connectors.retain(|c| c != "gdrive");
    assert_eq!(after, expected);
    let (_, removed) = dir
        .disable_connector(TEST_TENANT_ID, key, "gdrive")
        .await
        .unwrap()
        .unwrap();
    assert!(!removed);
}
