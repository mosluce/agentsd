//! Acceptance (wave 3, remove track): Drive API errors never leak the
//! refresh token, client secret or access token, and the crate no longer
//! carries the MCP connector.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use agents_core::RunId;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, ToolContext};
use agents_store::DriveFileSource;
use common::*;
use serde_json::json;

#[tokio::test]
async fn drive_error_text_scrubs_client_secret_and_refresh_and_access_tokens() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_file("echo-secrets", "E", "text/plain", "");
    h.store
        .add_drive_file(
            &agent("agent-a"),
            "echo-secrets",
            "E",
            "text/plain",
            DriveFileSource::Picked,
        )
        .await
        .unwrap();
    let spec = common::spec("agent-a");
    let lazy = LazySandbox::new(
        Arc::new(FakeToolSandbox::new()),
        spec.clone(),
        RunId::new(),
        DEFAULT_TOOL_EXEC_TIMEOUT,
    );
    let ctx = ToolContext {
        agent: &spec,
        run_id: RunId::new(),
        conversation_id: None,
        sandbox: &lazy,
        max_result_bytes: 1 << 20,
    };
    let tool = h
        .gdrive
        .tools()
        .into_iter()
        .find(|t| t.name() == "gdrive_read_file")
        .unwrap();
    let out = tool
        .call(&ctx, json!({"file_id": "echo-secrets"}))
        .await
        .map(|o| (o.is_error, o.content))
        .unwrap_or_else(|e| (true, e.to_string()));
    let text = out.1;
    assert!(out.0, "{text}");
    assert!(
        !text.contains(CLIENT_SECRET),
        "client secret leaked: {text}"
    );
    assert!(!text.contains("ya29."), "access token leaked: {text}");
    assert!(!text.contains("1//"), "refresh token leaked: {text}");
    for s in h.mock.all_secrets() {
        assert!(!text.contains(&s), "secret leaked: {text}");
    }
    assert!(text.contains("redacted"), "{text}");
}

#[test]
fn old_mcp_connector_code_is_gone() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(!manifest.contains("rmcp"));
    for e in std::fs::read_dir(root.join("src")).unwrap() {
        let p = e.unwrap().path();
        let src = std::fs::read_to_string(&p).unwrap().to_lowercase();
        for n in [
            "mcpprovisioner",
            "mcpserverspec",
            "rmcp",
            "runtokenregistry",
        ] {
            assert!(!src.contains(n), "{} mentions {n}", p.display());
        }
    }
}
