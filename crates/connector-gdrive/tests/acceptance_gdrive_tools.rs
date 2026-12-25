//! Black-box acceptance tests (agent-tool-loop tasks 7.1-7.3) for the
//! `gdrive_*` platform tools, exercised only through the core `Tool`
//! interface, `Gdrive::tools()` and the mock Google of `tests/common`.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::collections::HashSet;
use std::sync::Arc;

use agents_core::RunId;
use agents_core::sandbox::SandboxError;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_model::{MessagesRequest, ProviderKind, wire_body};
use agents_store::DriveFileSource;
use common::*;
use serde_json::{Value, json};

const DOC: &str = "application/vnd.google-apps.document";
const SHEET: &str = "application/vnd.google-apps.spreadsheet";
const BIG_CAP: usize = 1 << 20;
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

const NAMES: [&str; 9] = [
    "gdrive_list_files",
    "gdrive_describe_file",
    "gdrive_read_file",
    "gdrive_create_file",
    "gdrive_update_file",
    "gdrive_edit_file",
    "gdrive_rename_file",
    "gdrive_download_file",
    "gdrive_upload_file",
];
/// Only the transfer tools touch the workspace (gdrive-binary-files D3).
const SANDBOX_TOOLS: [&str; 2] = ["gdrive_download_file", "gdrive_upload_file"];

/// Calls tools as the loop would: a fresh `LazySandbox` over a shared
/// `FakeToolSandbox` per call, asserting the sandbox was never touched.
struct Rig {
    h: Harness,
    fake: FakeToolSandbox,
}

impl Rig {
    async fn new() -> Self {
        Self {
            h: Harness::start().await,
            fake: FakeToolSandbox::new(),
        }
    }

    fn tool(&self, name: &str) -> Arc<dyn Tool> {
        self.h
            .gdrive
            .tools()
            .into_iter()
            .find(|t| t.name() == name)
            .unwrap_or_else(|| panic!("tool {name} missing"))
    }

    async fn call_cap(&self, agent_id: &str, cap: usize, tool: &str, input: Value) -> ToolOutput {
        let spec = common::spec(agent_id);
        let lazy = LazySandbox::new(
            Arc::new(self.fake.clone()),
            spec.clone(),
            RunId::new(),
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent: &spec,
            run_id: RunId::new(),
            conversation_id: None,
            sandbox: &lazy,
            max_result_bytes: cap,
        };
        let out = self
            .tool(tool)
            .call(&ctx, input)
            .await
            .unwrap_or_else(|e| panic!("{tool} returned a fatal error: {e}"));
        assert!(!lazy.started(), "{tool} must not start the sandbox");
        lazy.stop().await.unwrap();
        out
    }

    async fn call(&self, agent_id: &str, tool: &str, input: Value) -> ToolOutput {
        self.call_cap(agent_id, BIG_CAP, tool, input).await
    }

    fn assert_sandbox_untouched(&self) {
        assert!(self.fake.started().is_empty(), "a sandbox session started");
        assert!(self.fake.execs().is_empty(), "something ran in a sandbox");
        assert_eq!(self.fake.live_sessions(), 0);
    }

    async fn allow(&self, agent_id: &str, id: &str, name: &str, mime: &str) {
        self.h
            .store
            .add_drive_file(&agent(agent_id), id, name, mime, DriveFileSource::Picked)
            .await
            .unwrap();
    }

    /// Every Google credential the platform holds or has seen in the test.
    fn secrets(&self) -> Vec<String> {
        let mut s = self.h.mock.all_secrets();
        s.push(CLIENT_SECRET.to_owned());
        s.push(LINK_KEY.to_owned());
        s.push(master_key_b64());
        for code in ["code-a", "code-b"] {
            s.push(refresh_for(code));
        }
        s
    }

    fn assert_no_secret(&self, what: &str, text: &str) {
        for s in self.secrets() {
            assert!(
                !text.contains(&s),
                "{what} leaks a credential `{s}`: {text}"
            );
        }
        assert!(
            !text.contains("ya29."),
            "{what} leaks an access token: {text}"
        );
        assert!(
            !text.contains("1//"),
            "{what} leaks a refresh token: {text}"
        );
    }
}

/// agent-a connected with a picked Google Doc, a picked Sheet, a picked
/// plain file, and an unpicked file in the same Drive.
async fn connected() -> Rig {
    let rig = Rig::new().await;
    rig.h.connect("agent-a", "code-a").await;
    rig.h.mock.add_file("doc-1", "Plan", DOC, "plan text");
    rig.allow("agent-a", "doc-1", "Plan", DOC).await;
    rig.h.mock.add_file("sheet-1", "Budget", SHEET, "a,b\n1,2");
    rig.allow("agent-a", "sheet-1", "Budget", SHEET).await;
    rig.h
        .mock
        .add_file("txt-1", "notes.txt", "text/plain", "plain notes");
    rig.allow("agent-a", "txt-1", "notes.txt", "text/plain")
        .await;
    rig.h
        .mock
        .add_file("unpicked", "Private", "text/plain", "TOP SECRET BODY");
    rig.h.mock.clear_requests();
    rig
}

// ---------------------------------------------------------------- definitions

#[tokio::test]
async fn exposes_exactly_nine_prefixed_user_defined_tools() {
    let rig = Rig::new().await;
    let tools = rig.h.gdrive.tools();
    let names: Vec<String> = tools.iter().map(|t| t.name().to_owned()).collect();
    assert_eq!(names, NAMES, "stable order and names");
    assert_eq!(names.iter().collect::<HashSet<_>>().len(), 9, "unique");
    for t in &tools {
        assert_eq!(
            t.uses_sandbox(),
            SANDBOX_TOOLS.contains(&t.name()),
            "{}: only the transfer tools use the sandbox",
            t.name()
        );
        let d = t.definition();
        let obj = d.as_object().expect("definition is an object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["description", "input_schema", "name"],
            "user-defined tool shape for {}",
            t.name()
        );
        assert_eq!(d["name"], t.name());
        assert!(
            d["description"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        );
        assert_eq!(d["input_schema"]["type"], "object");
        // Byte-identical on every call (prompt caching).
        assert_eq!(d.to_string(), t.definition().to_string());
        // No agent / credential parameters the model could set.
        let props = d["input_schema"]["properties"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        for k in props.keys() {
            let k = k.to_ascii_lowercase();
            assert!(
                !k.contains("agent") && !k.contains("token") && !k.contains("secret"),
                "{} exposes parameter {k}",
                t.name()
            );
        }
    }
    // Definitions are identical across `tools()` calls and Gdrive clones.
    let again: Vec<Value> = rig
        .h
        .gdrive
        .clone()
        .tools()
        .iter()
        .map(|t| t.definition())
        .collect();
    let first: Vec<Value> = tools.iter().map(|t| t.definition()).collect();
    assert_eq!(first, again);
}

#[tokio::test]
async fn required_parameters_match_the_operations() {
    let rig = Rig::new().await;
    let req = |name: &str| -> HashSet<String> {
        rig.tool(name).definition()["input_schema"]["required"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    assert!(req("gdrive_list_files").is_empty());
    assert_eq!(req("gdrive_read_file"), HashSet::from(["file_id".into()]));
    assert_eq!(
        req("gdrive_create_file"),
        HashSet::from(["name".into(), "content".into()])
    );
    assert_eq!(
        req("gdrive_update_file"),
        HashSet::from(["file_id".into(), "content".into()])
    );
    assert_eq!(
        req("gdrive_edit_file"),
        HashSet::from(["file_id".into(), "edits".into()])
    );
    assert_eq!(
        req("gdrive_rename_file"),
        HashSet::from(["file_id".into(), "name".into()])
    );
}

// ------------------------------------------------- spec: 讀取已選取的 Google 文件

#[tokio::test]
async fn reads_picked_google_doc_as_exported_text() {
    let rig = connected().await;
    let out = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "doc-1"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("plan text"), "{}", out.content);
    // Exported (Docs cannot be downloaded raw), as text.
    assert!(out.content.contains("text/plain"), "{}", out.content);
    let exports: Vec<_> = rig
        .h
        .mock
        .drive_requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/export"))
        .collect();
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].query_map()["mimeType"], "text/plain");
    rig.assert_sandbox_untouched();
}

#[tokio::test]
async fn reads_picked_sheet_as_csv_and_plain_file_raw() {
    let rig = connected().await;
    let sheet = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "sheet-1"}))
        .await;
    assert!(!sheet.is_error, "{}", sheet.content);
    // Sheets go through the Sheets API (gdrive-scoped-reads D1), rows
    // numbered as in the sheet.
    assert_eq!(
        read_rows(&sheet.content),
        [(1, "a,b".to_owned()), (2, "1,2".to_owned())]
    );
    assert!(
        read_summary(&sheet.content).contains("2 rows in total"),
        "{}",
        sheet.content
    );
    assert!(!rig.h.mock.sheets_requests().is_empty());
    assert!(
        !rig.h
            .mock
            .drive_requests()
            .iter()
            .any(|r| r.path.ends_with("/export")),
        "no CSV export"
    );

    let txt = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "txt-1"}))
        .await;
    assert!(!txt.is_error, "{}", txt.content);
    assert_eq!(read_body(&txt.content), "plain notes");
    rig.assert_sandbox_untouched();
}

#[tokio::test]
async fn drive_requests_use_the_agents_own_access_token() {
    let rig = connected().await;
    rig.call("agent-a", "gdrive_read_file", json!({"file_id": "doc-1"}))
        .await;
    let reqs = rig.h.mock.drive_requests();
    assert!(!reqs.is_empty());
    let access = rig.h.mock.state().access.clone();
    for r in reqs {
        let bearer = r.auth.as_deref().and_then(|a| a.strip_prefix("Bearer "));
        let grant = bearer.and_then(|b| access.get(b));
        assert_eq!(grant, Some(&refresh_for("code-a")), "{r:?}");
    }
}

// ------------------------------------------------------ spec: 讀取未授權檔案

#[tokio::test]
async fn unpicked_file_is_unauthorized_without_any_drive_request() {
    let rig = connected().await;
    for (tool, input) in [
        ("gdrive_read_file", json!({"file_id": "unpicked"})),
        (
            "gdrive_update_file",
            json!({"file_id": "unpicked", "content": "overwrite"}),
        ),
        ("gdrive_read_file", json!({"file_id": "does-not-exist"})),
        ("gdrive_read_file", json!({"file_id": "../doc-1"})),
        ("gdrive_read_file", json!({"file_id": "doc-1/../unpicked"})),
        ("gdrive_read_file", json!({"file_id": ""})),
    ] {
        let out = rig.call("agent-a", tool, input.clone()).await;
        assert!(out.is_error, "{tool} {input}: {}", out.content);
        assert!(
            out.content.to_lowercase().contains("not authorized") || out.content.contains("未授權"),
            "{tool} {input}: {}",
            out.content
        );
        assert!(!out.content.contains("TOP SECRET BODY"));
    }
    assert!(
        rig.h.mock.drive_requests().is_empty(),
        "no Drive request for unauthorized files: {:?}",
        rig.h.mock.drive_requests()
    );
    assert_eq!(
        rig.h.mock.state().files["unpicked"].content,
        "TOP SECRET BODY",
        "unpicked file untouched"
    );
    rig.assert_sandbox_untouched();
}

#[tokio::test]
async fn list_shows_only_the_agents_access_list() {
    let rig = connected().await;
    let out = rig.call("agent-a", "gdrive_list_files", json!({})).await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).expect("list result is JSON");
    let ids: HashSet<String> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        ids,
        HashSet::from(["doc-1".into(), "sheet-1".into(), "txt-1".into()])
    );
    assert!(!out.content.contains("unpicked"));
    // Listing comes from the local allow-list; Google is not enumerated.
    assert!(
        !rig.h
            .mock
            .drive_requests()
            .iter()
            .any(|r| r.method == "GET" && r.path.ends_with("/drive/v3/files")),
        "must not enumerate the whole Drive"
    );
}

// ------------------------------------------------------------ spec: 建立檔案

#[tokio::test]
async fn create_lands_in_drive_and_in_the_access_list() {
    let rig = connected().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_create_file",
            json!({"name": "report.txt", "content": "quarterly report"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let id = {
        let s = rig.h.mock.state();
        let (id, f) = s
            .files
            .iter()
            .find(|(_, f)| f.name == "report.txt")
            .expect("file created in the user's Drive");
        assert_eq!(f.content, "quarterly report");
        id.clone()
    };
    assert!(
        out.content.contains(&id),
        "result names the new id: {}",
        out.content
    );

    let entry = rig
        .h
        .store
        .drive_file(&agent("agent-a"), &id)
        .await
        .unwrap()
        .expect("created file added to the access list");
    assert_eq!(entry.source, DriveFileSource::Created);

    // The agent can now read and update it.
    let read = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": id}))
        .await;
    assert!(!read.is_error, "{}", read.content);
    assert_eq!(read_body(&read.content), "quarterly report");
    let upd = rig
        .call(
            "agent-a",
            "gdrive_update_file",
            json!({"file_id": id, "content": "v2"}),
        )
        .await;
    assert!(!upd.is_error, "{}", upd.content);
    assert!(rig.h.mock.state().files[&id].content.ends_with("v2"));
    rig.assert_sandbox_untouched();
}

#[tokio::test]
async fn created_file_is_not_shared_with_other_agents() {
    let rig = connected().await;
    rig.h.connect("agent-b", "code-b").await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_create_file",
            json!({"name": "a-only.txt", "content": "for a"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let id = rig
        .h
        .store
        .list_drive_files(&agent("agent-a"))
        .await
        .unwrap()
        .into_iter()
        .find(|f| f.name == "a-only.txt")
        .unwrap()
        .file_id;
    rig.h.mock.clear_requests();
    let b_read = rig
        .call("agent-b", "gdrive_read_file", json!({"file_id": id}))
        .await;
    assert!(b_read.is_error);
    let b_list = rig.call("agent-b", "gdrive_list_files", json!({})).await;
    assert!(!b_list.content.contains(&id), "{}", b_list.content);
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn update_writes_picked_file_and_keeps_picked_source() {
    let rig = connected().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_update_file",
            json!({"file_id": "txt-1", "content": "rewritten"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        rig.h.mock.state().files["txt-1"]
            .content
            .ends_with("rewritten")
    );
    let entry = rig
        .h
        .store
        .drive_file(&agent("agent-a"), "txt-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry.source, DriveFileSource::Picked);
}

#[tokio::test]
async fn oversized_or_invalid_writes_fail_before_reaching_google() {
    let rig = connected().await;
    let big = "x".repeat(10_000); // harness max_file_bytes = 4096
    for (tool, input) in [
        (
            "gdrive_create_file",
            json!({"name": "big.txt", "content": big}),
        ),
        (
            "gdrive_update_file",
            json!({"file_id": "txt-1", "content": big}),
        ),
        ("gdrive_create_file", json!({"name": "   ", "content": "x"})),
        ("gdrive_create_file", json!({"content": "no name"})),
        ("gdrive_update_file", json!({"file_id": "txt-1"})),
        ("gdrive_read_file", json!({})),
        ("gdrive_read_file", json!({"file_id": 42})),
        ("gdrive_read_file", json!("doc-1")),
        ("gdrive_read_file", Value::Null),
    ] {
        let out = rig.call("agent-a", tool, input.clone()).await;
        assert!(out.is_error, "{tool} {input} should fail: {}", out.content);
        assert!(!out.content.is_empty());
    }
    assert!(
        rig.h.mock.drive_requests().is_empty(),
        "{:?}",
        rig.h.mock.drive_requests()
    );
    assert_eq!(rig.h.mock.state().files["txt-1"].content, "plain notes");
}

// ------------------------------------------------------------- spec: 尚未授權

#[tokio::test]
async fn not_connected_agent_is_told_to_run_drive_connect() {
    let rig = Rig::new().await;
    rig.allow("agent-a", "doc-1", "Plan", DOC).await;
    for (tool, input) in [
        ("gdrive_list_files", json!({})),
        ("gdrive_read_file", json!({"file_id": "doc-1"})),
        (
            "gdrive_create_file",
            json!({"name": "n.txt", "content": "c"}),
        ),
        (
            "gdrive_update_file",
            json!({"file_id": "doc-1", "content": "c"}),
        ),
    ] {
        let out = rig.call("agent-a", tool, input).await;
        assert!(out.is_error, "{tool}: {}", out.content);
        assert!(
            out.content.contains("Google services") && !out.content.contains("/drive"),
            "{tool}: {}",
            out.content
        );
    }
    assert!(rig.h.mock.requests().is_empty(), "no Google request at all");
    rig.assert_sandbox_untouched();
}

#[tokio::test]
async fn agent_not_enabled_for_gdrive_gets_an_error_result() {
    let rig = connected().await;
    // agent-z is not in the harness's enabled_agents.
    let out = rig.call("agent-z", "gdrive_list_files", json!({})).await;
    assert!(out.is_error, "{}", out.content);
    // The error says how to enable the connector.
    assert!(
        out.content.contains("not enabled") && out.content.contains("Google services"),
        "{}",
        out.content
    );
    assert!(rig.h.mock.requests().is_empty());
}

#[tokio::test]
async fn revoked_grant_asks_for_reconnect_without_leaking_tokens() {
    let mut rig = connected().await;
    rig.h.mock.revoke_grant(&refresh_for("code-a"));
    rig.h.restart(); // empty access-token cache → must refresh
    let out = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "doc-1"}))
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("Google services") && !out.content.contains("/drive"),
        "{}",
        out.content
    );
    rig.assert_no_secret("revoked-grant error", &out.content);
}

#[tokio::test]
async fn after_disconnect_tools_report_not_connected() {
    let rig = connected().await;
    rig.h
        .gdrive
        .service()
        .disconnect(&spec("agent-a"))
        .await
        .unwrap();
    rig.h.mock.clear_requests();
    for (tool, input) in [
        ("gdrive_list_files", json!({})),
        ("gdrive_read_file", json!({"file_id": "doc-1"})),
    ] {
        let out = rig.call("agent-a", tool, input).await;
        assert!(out.is_error, "{tool}: {}", out.content);
        assert!(
            out.content.contains("Google services") && !out.content.contains("/drive"),
            "{tool}: {}",
            out.content
        );
    }
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn survives_platform_restart_using_stored_refresh_token() {
    let mut rig = connected().await;
    rig.h.restart();
    let out = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "txt-1"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(read_body(&out.content), "plain notes");
}

#[tokio::test]
async fn expired_access_token_is_refreshed_transparently() {
    let rig = connected().await;
    // Google forgets every live access token (but the grant is valid).
    rig.h.mock.state().access.clear();
    let out = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "txt-1"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(read_body(&out.content), "plain notes");
}

// --------------------------------------------------------------- isolation

#[tokio::test]
async fn identity_comes_from_context_not_from_input() {
    let rig = connected().await;
    // agent-b is not connected; trying to act as agent-a via input fails.
    for input in [
        json!({"file_id": "doc-1", "agent_id": "agent-a"}),
        json!({"file_id": "doc-1", "agent": "agent-a"}),
    ] {
        let out = rig.call("agent-b", "gdrive_read_file", input).await;
        assert!(out.is_error, "{}", out.content);
        assert!(!out.content.contains("plan text"));
    }
    let list = rig
        .call(
            "agent-b",
            "gdrive_list_files",
            json!({"agent_id": "agent-a"}),
        )
        .await;
    assert!(!list.content.contains("doc-1"), "{}", list.content);
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn connected_agents_are_isolated_from_each_other() {
    let rig = connected().await;
    rig.h.connect("agent-b", "code-b").await;
    rig.h.mock.add_file("b-doc", "B", "text/plain", "b content");
    rig.allow("agent-b", "b-doc", "B", "text/plain").await;
    rig.h.mock.clear_requests();

    let a_reads_b = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "b-doc"}))
        .await;
    assert!(a_reads_b.is_error);
    let b_reads_a = rig
        .call("agent-b", "gdrive_read_file", json!({"file_id": "doc-1"}))
        .await;
    assert!(b_reads_a.is_error);
    let b_updates_a = rig
        .call(
            "agent-b",
            "gdrive_update_file",
            json!({"file_id": "txt-1", "content": "pwned"}),
        )
        .await;
    assert!(b_updates_a.is_error);
    assert!(rig.h.mock.drive_requests().is_empty());
    assert_eq!(rig.h.mock.state().files["txt-1"].content, "plain notes");

    let b_list = rig.call("agent-b", "gdrive_list_files", json!({})).await;
    assert!(b_list.content.contains("b-doc"));
    for id in ["doc-1", "sheet-1", "txt-1"] {
        assert!(!b_list.content.contains(id), "{}", b_list.content);
    }

    // b reading its own file uses b's token, never a's.
    let ok = rig
        .call("agent-b", "gdrive_read_file", json!({"file_id": "b-doc"}))
        .await;
    assert_eq!(read_body(&ok.content), "b content");
    let access = rig.h.mock.state().access.clone();
    for r in rig.h.mock.drive_requests() {
        let bearer = r.auth.as_deref().and_then(|a| a.strip_prefix("Bearer "));
        assert_eq!(
            bearer.and_then(|b| access.get(b)),
            Some(&refresh_for("code-b"))
        );
    }
}

#[tokio::test]
async fn concurrent_calls_of_two_agents_do_not_mix() {
    let rig = connected().await;
    rig.h.connect("agent-b", "code-b").await;
    rig.h.mock.add_file("b-doc", "B", "text/plain", "b content");
    rig.allow("agent-b", "b-doc", "B", "text/plain").await;

    let calls = (0..8).map(|i| {
        let (who, id) = if i % 2 == 0 {
            ("agent-a", "txt-1")
        } else {
            ("agent-b", "b-doc")
        };
        let rig = &rig;
        async move {
            (
                who,
                rig.call(who, "gdrive_read_file", json!({"file_id": id}))
                    .await,
            )
        }
    });
    for (who, out) in futures_join_all(calls).await {
        assert!(!out.is_error, "{who}: {}", out.content);
        let want = if who == "agent-a" {
            "plain notes"
        } else {
            "b content"
        };
        assert_eq!(read_body(&out.content), want);
    }
    rig.assert_sandbox_untouched();
}

/// Minimal join_all without the futures crate: polls all futures
/// concurrently on the current task.
async fn futures_join_all<F: std::future::Future>(futs: impl Iterator<Item = F>) -> Vec<F::Output> {
    join_vec(futs.map(Box::pin).collect()).await
}

async fn join_vec<F: std::future::Future + Unpin>(mut futs: Vec<F>) -> Vec<F::Output> {
    use std::task::Poll;
    let mut done: Vec<Option<F::Output>> = futs.iter().map(|_| None).collect();
    std::future::poll_fn(move |cx| {
        let mut pending = false;
        for (i, f) in futs.iter_mut().enumerate() {
            if done[i].is_none() {
                match std::pin::Pin::new(f).poll(cx) {
                    Poll::Ready(v) => done[i] = Some(v),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(done.iter_mut().map(|d| d.take().unwrap()).collect())
        }
    })
    .await
}

// ------------------------------------------------------- Google API errors

#[tokio::test]
async fn google_api_errors_are_safe_error_results() {
    let rig = connected().await;
    // In the access list but gone from Drive → 404.
    rig.allow("agent-a", "deleted", "Gone", "text/plain").await;
    // Google error echoing the Authorization header back.
    rig.h.mock.add_file("echo-auth", "Echo", "text/plain", "");
    rig.allow("agent-a", "echo-auth", "Echo", "text/plain")
        .await;

    let gone = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "deleted"}))
        .await;
    assert!(gone.is_error, "{}", gone.content);
    rig.assert_no_secret("404 error", &gone.content);

    let gone_upd = rig
        .call(
            "agent-a",
            "gdrive_update_file",
            json!({"file_id": "deleted", "content": "x"}),
        )
        .await;
    assert!(gone_upd.is_error, "{}", gone_upd.content);
    rig.assert_no_secret("404 update error", &gone_upd.content);

    let echo = rig
        .call(
            "agent-a",
            "gdrive_read_file",
            json!({"file_id": "echo-auth"}),
        )
        .await;
    assert!(echo.is_error, "{}", echo.content);
    rig.assert_no_secret("403 echo error", &echo.content);
    rig.assert_sandbox_untouched();
}

#[tokio::test]
async fn file_larger_than_connector_limit_is_an_error_not_a_dump() {
    let rig = connected().await;
    rig.h
        .mock
        .add_file("huge", "Huge", "text/plain", &"y".repeat(50_000));
    rig.allow("agent-a", "huge", "Huge", "text/plain").await;
    let out = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "huge"}))
        .await;
    assert!(
        out.is_error,
        "{}",
        &out.content[..out.content.len().min(200)]
    );
    assert!(out.content.len() < 1000);
}

// ------------------------------------------------------- result size cap

#[tokio::test]
async fn results_are_capped_with_a_truncation_note() {
    let rig = connected().await;
    rig.h
        .mock
        .add_file("long", "Long", "text/plain", &"z".repeat(4000));
    rig.allow("agent-a", "long", "Long", "text/plain").await;
    let full = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "long"}))
        .await
        .content;
    for cap in [100usize, 256, 1000, full.len() - 1] {
        let out = rig
            .call_cap(
                "agent-a",
                cap,
                "gdrive_read_file",
                json!({"file_id": "long"}),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.len() <= cap,
            "cap {cap}: got {}",
            out.content.len()
        );
        assert!(
            out.content.to_lowercase().contains("truncat"),
            "cap {cap}: {}",
            out.content
        );
        let head = out.content.split("\n[truncated").next().unwrap();
        assert!(full.starts_with(head), "keeps the head");
    }
    // Exactly fitting output is untouched.
    let exact = rig
        .call_cap(
            "agent-a",
            full.len(),
            "gdrive_read_file",
            json!({"file_id": "long"}),
        )
        .await;
    assert_eq!(exact.content, full);
    assert_eq!(read_body(&exact.content), "z".repeat(4000));
}

#[tokio::test]
async fn truncation_keeps_valid_utf8_for_multibyte_content() {
    let rig = connected().await;
    let text = "雲端硬碟🙂".repeat(150); // > 4096? keep under max_file_bytes
    let text: String = text.chars().take(1000).collect();
    assert!(text.len() <= 4096);
    rig.h.mock.add_file("cjk", "CJK", "text/plain", &text);
    rig.allow("agent-a", "cjk", "CJK", "text/plain").await;
    let full = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "cjk"}))
        .await
        .content;
    assert_eq!(read_body(&full), text);
    for cap in 90..110 {
        let out = rig
            .call_cap(
                "agent-a",
                cap,
                "gdrive_read_file",
                json!({"file_id": "cjk"}),
            )
            .await;
        assert!(out.content.len() <= cap);
        // String is valid UTF-8 by construction; make sure the kept head is a
        // real prefix of the file (no replacement chars / split code points).
        let head = out.content.split("\n[truncated").next().unwrap();
        assert!(full.starts_with(head), "cap {cap}: {head:?}");
    }
}

#[tokio::test]
async fn list_and_error_results_are_capped_too() {
    let rig = connected().await;
    for i in 0..30 {
        rig.allow(
            "agent-a",
            &format!("many-{i}"),
            &format!("file number {i} with a long name"),
            "text/plain",
        )
        .await;
    }
    let out = rig
        .call_cap("agent-a", 300, "gdrive_list_files", json!({}))
        .await;
    assert!(out.content.len() <= 300, "{}", out.content.len());
    assert!(out.content.to_lowercase().contains("truncat"));

    let long_id = "q".repeat(2000);
    let err = rig
        .call_cap(
            "agent-a",
            200,
            "gdrive_read_file",
            json!({"file_id": long_id}),
        )
        .await;
    assert!(err.is_error);
    assert!(err.content.len() <= 200, "{}", err.content.len());
}

// ------------------------------------------- 7.2: credentials and sandbox

/// Spec「檢查模型輸入」: after reading a file through the tools, the full body
/// that would be sent to the model (tool definitions + tool_use/tool_result
/// turns, for both providers) carries file content and metadata only.
#[tokio::test]
async fn request_sent_to_model_after_drive_use_has_no_google_credentials() {
    let rig = connected().await;
    rig.h.mock.add_file("echo-auth", "Echo", "text/plain", "");
    rig.allow("agent-a", "echo-auth", "Echo", "text/plain")
        .await;

    let tools = rig.h.gdrive.tools();
    let defs: Vec<Value> = tools.iter().map(|t| t.definition()).collect();

    let calls: Vec<(&str, Value)> = vec![
        ("gdrive_list_files", json!({})),
        ("gdrive_read_file", json!({"file_id": "doc-1"})),
        ("gdrive_read_file", json!({"file_id": "sheet-1"})),
        ("gdrive_read_file", json!({"file_id": "echo-auth"})),
        ("gdrive_read_file", json!({"file_id": "unpicked"})),
        (
            "gdrive_create_file",
            json!({"name": "out.txt", "content": "made by agent"}),
        ),
        (
            "gdrive_update_file",
            json!({"file_id": "txt-1", "content": "updated"}),
        ),
    ];
    let mut messages = vec![json!({"role": "user", "content": "use drive"})];
    let mut contents = vec![];
    for (i, (tool, input)) in calls.into_iter().enumerate() {
        let out = rig.call("agent-a", tool, input.clone()).await;
        let id = format!("toolu_{i}");
        messages.push(json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": id, "name": tool, "input": input}
        ]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": out.content, "is_error": out.is_error}
        ]}));
        contents.push(out.content);
    }
    assert!(
        contents.iter().any(|c| c.contains("plan text")),
        "file content reaches the model"
    );

    let req = MessagesRequest::new(agents_core::agent::DEFAULT_MODEL)
        .tools(defs)
        .messages(messages);
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let body = wire_body(kind, &req).expect("valid request").to_string();
        rig.assert_no_secret("model request body", &body);
    }
    assert!(rig.secrets().len() >= 6, "the test saw real credentials");
    assert!(
        rig.h
            .mock
            .all_secrets()
            .iter()
            .any(|s| s.starts_with("ya29.")),
        "access tokens were actually issued"
    );
    rig.assert_sandbox_untouched();
}

/// Spec「檢查執行環境」: the tools never hand anything to the sandbox — not
/// even with a sandbox that would fail to start — so no credential can reach
/// a container's env or filesystem.
#[tokio::test]
async fn tools_never_start_or_use_the_sandbox() {
    let rig = connected().await;
    rig.fake
        .fail_next_start(SandboxError::Unavailable("must not be started".into()));
    for (tool, input) in [
        ("gdrive_list_files", json!({})),
        ("gdrive_read_file", json!({"file_id": "doc-1"})),
        ("gdrive_read_file", json!({"file_id": "unpicked"})),
        (
            "gdrive_create_file",
            json!({"name": "s.txt", "content": "s"}),
        ),
        (
            "gdrive_update_file",
            json!({"file_id": "txt-1", "content": "s"}),
        ),
        ("gdrive_read_file", json!({"bogus": true})),
    ] {
        // `call` asserts the LazySandbox stays unstarted and the call is
        // never a ToolFatal::Sandbox.
        rig.call("agent-a", tool, input).await;
    }
    rig.call("agent-z", "gdrive_list_files", json!({})).await;
    rig.assert_sandbox_untouched();
}

#[tokio::test]
async fn debug_and_definitions_never_contain_credentials() {
    let rig = connected().await;
    // Warm the token cache so a token is held in memory.
    rig.call("agent-a", "gdrive_read_file", json!({"file_id": "txt-1"}))
        .await;
    for t in rig.h.gdrive.tools() {
        rig.assert_no_secret("definition", &t.definition().to_string());
        rig.assert_no_secret("name", t.name());
    }
}

// ------------------------------------------------------------------ 7.3 docs

#[test]
fn setup_doc_describes_platform_tools_without_mcp() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/google-drive-setup.md"
    );
    let doc = std::fs::read_to_string(path).expect("docs/google-drive-setup.md exists");
    assert!(
        !doc.to_lowercase().contains("mcp"),
        "MCP explanations must be removed"
    );
    for name in NAMES {
        assert!(doc.contains(name), "doc lists {name}");
    }
    assert!(doc.contains("Google services") && !doc.contains("/drive connect"));
    assert!(
        doc.contains("sandbox"),
        "doc says credentials stay out of the sandbox"
    );
    assert!(doc.contains("drive.file"));
}

// ------------------------------------- gdrive-rename-and-partial-edit: rename

/// Drive requests that would change content (uploads).
fn uploads(rig: &Rig) -> Vec<common::Recorded> {
    rig.h
        .mock
        .drive_requests()
        .into_iter()
        .filter(|r| r.path.contains("/upload/"))
        .collect()
}

#[tokio::test]
async fn rename_changes_only_the_name_and_keeps_sharing() {
    let rig = connected().await;
    rig.h
        .store
        .test_agent_store(&agent("agent-a"))
        .await
        .set_drive_file_link_shared("doc-1", true)
        .await
        .unwrap();
    let out = rig
        .call(
            "agent-a",
            "gdrive_rename_file",
            json!({"file_id": "doc-1", "name": "  追蹤事項 "}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["renamed"]["name"], "追蹤事項");
    assert_eq!(v["renamed"]["sharing"], "anyone_with_link");
    assert!(v["renamed"]["link"].as_str().unwrap().contains("doc-1"));
    // One metadata-only PATCH on the Drive API (not the upload endpoint).
    let reqs = rig.h.mock.drive_requests();
    let patches: Vec<_> = reqs.iter().filter(|r| r.method == "PATCH").collect();
    assert_eq!(patches.len(), 1, "{reqs:?}");
    let p = patches[0];
    assert!(p.path.ends_with("/drive/v3/files/doc-1"), "{}", p.path);
    assert!(!p.path.contains("/upload/"), "{}", p.path);
    let q = p.query_map();
    assert!(q["fields"].contains("modifiedTime"), "{q:?}");
    assert_eq!(q["supportsAllDrives"], "true");
    let body: Value = serde_json::from_str(&p.body).unwrap();
    assert_eq!(body, json!({"name": "追蹤事項"}));
    // Content untouched; the allow-list shows the new name and sharing.
    let f = rig.h.mock.file("doc-1").unwrap();
    assert_eq!(
        (f.name.as_str(), f.content.as_str()),
        ("追蹤事項", "plan text")
    );
    let entry = rig
        .h
        .store
        .drive_file(&agent("agent-a"), "doc-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry.name, "追蹤事項");
    assert!(entry.link_shared);
    assert_eq!(entry.source, DriveFileSource::Picked);
    let list = rig.call("agent-a", "gdrive_list_files", json!({})).await;
    assert!(list.content.contains("追蹤事項"), "{}", list.content);
}

#[tokio::test]
async fn rename_works_on_folders() {
    let rig = connected().await;
    rig.h.mock.add_folder("fold-1", "2026 報表", None);
    rig.allow("agent-a", "fold-1", "2026 報表", FOLDER_MIME)
        .await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_rename_file",
            json!({"file_id": "fold-1", "name": "2026 月報"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(rig.h.mock.file("fold-1").unwrap().name, "2026 月報");
}

#[tokio::test]
async fn rename_refuses_bad_names_without_requests() {
    let rig = connected().await;
    for name in ["   ", &"字".repeat(256)] {
        let out = rig
            .call(
                "agent-a",
                "gdrive_rename_file",
                json!({"file_id": "doc-1", "name": name}),
            )
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("`name`"), "{}", out.content);
    }
    // 255 characters (more than 255 bytes) is fine.
    let out = rig
        .call(
            "agent-a",
            "gdrive_rename_file",
            json!({"file_id": "doc-1", "name": "字".repeat(255)}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        rig.h
            .mock
            .drive_requests()
            .iter()
            .filter(|r| r.method == "PATCH")
            .count(),
        1,
        "only the valid name reached Google"
    );
}

#[tokio::test]
async fn rename_and_edit_of_unpicked_files_are_refused_locally() {
    let rig = connected().await;
    for (tool, input) in [
        (
            "gdrive_rename_file",
            json!({"file_id": "unpicked", "name": "x"}),
        ),
        (
            "gdrive_edit_file",
            json!({"file_id": "unpicked", "edits": [{"old_text": "TOP", "new_text": "x"}]}),
        ),
    ] {
        let out = rig.call("agent-a", tool, input).await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("not authorized"), "{}", out.content);
        assert!(out.content.contains("Google services"), "{}", out.content);
    }
    assert!(rig.h.mock.drive_requests().is_empty());
    assert_eq!(rig.h.mock.file("unpicked").unwrap().name, "Private");
}

#[tokio::test]
async fn rename_of_a_file_gone_from_drive_reports_not_found() {
    let rig = connected().await;
    rig.allow("agent-a", "gone-1", "Old", DOC).await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_rename_file",
            json!({"file_id": "gone-1", "name": "New"}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.to_lowercase().contains("not found"),
        "{}",
        out.content
    );
    rig.assert_no_secret("rename 404", &out.content);
}

#[tokio::test]
async fn rename_with_revoked_grant_asks_for_reconnect() {
    let mut rig = connected().await;
    rig.h.mock.revoke_grant(&refresh_for("code-a"));
    rig.h.restart();
    let out = rig
        .call(
            "agent-a",
            "gdrive_rename_file",
            json!({"file_id": "doc-1", "name": "New"}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.contains("Google services"), "{}", out.content);
    rig.assert_no_secret("rename revoked", &out.content);
    assert_eq!(rig.h.mock.file("doc-1").unwrap().name, "Plan");
}

// --------------------------------------- gdrive-rename-and-partial-edit: edit

const TRACKER: &str =
    "樣品 提示詞庫（分類彙整文件）\n建立時間：2026-11-18\n【追蹤事項】\nT1 測試咖啡\nT2 樣品用品\n";

/// agent-a with the Google Doc `trk-1` holding [`TRACKER`].
async fn with_tracker() -> Rig {
    let rig = connected().await;
    rig.h.mock.add_file("trk-1", "樣品 追蹤事項", DOC, TRACKER);
    rig.allow("agent-a", "trk-1", "樣品 追蹤事項", DOC).await;
    rig.h.mock.clear_requests();
    rig
}

#[tokio::test]
async fn edit_changes_one_line_of_a_doc_and_writes_once() {
    let rig = with_tracker().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_edit_file",
            json!({"file_id": "trk-1", "edits": [
                {"old_text": "樣品 提示詞庫", "new_text": "追蹤事項 提示詞庫"}
            ]}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["replacements"], json!([1]));
    assert_eq!(v["edited"]["id"], "trk-1");
    // The content is not echoed back.
    assert!(!out.content.contains("建立時間"), "{}", out.content);
    let ups = uploads(&rig);
    assert_eq!(ups.len(), 1, "written back once");
    assert_eq!(ups[0].method, "PATCH");
    assert_eq!(ups[0].content_type.as_deref(), Some("text/plain"));
    // The mock export prefixes `EXPORT[...]:`; the rest is the edited doc.
    assert_eq!(
        ups[0].body,
        format!(
            "EXPORT[text/plain]:{}",
            TRACKER.replace("樣品 提示詞庫", "追蹤事項 提示詞庫")
        )
    );
}

#[tokio::test]
async fn edit_applies_several_edits_in_one_write() {
    let rig = with_tracker().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_edit_file",
            json!({"file_id": "trk-1", "edits": [
                {"old_text": "2026-11-18", "new_text": "2026-11-18（更新 2026-12-01）"},
                {"old_text": "T1 測試咖啡\n", "new_text": "T1 測試咖啡\nT6 測試旅宿\n"}
            ]}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let ups = uploads(&rig);
    assert_eq!(ups.len(), 1);
    assert!(
        ups[0].body.contains("（更新 2026-12-01）"),
        "{}",
        ups[0].body
    );
    assert!(
        ups[0]
            .body
            .ends_with("T1 測試咖啡\nT6 測試旅宿\nT2 樣品用品\n"),
        "{}",
        ups[0].body
    );
}

#[tokio::test]
async fn edit_failing_on_a_later_edit_writes_nothing() {
    let rig = with_tracker().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_edit_file",
            json!({"file_id": "trk-1", "edits": [
                {"old_text": "樣品 提示詞庫", "new_text": "追蹤事項 提示詞庫"},
                {"old_text": "不存在的一行", "new_text": "x"}
            ]}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.contains("edit 2"), "{}", out.content);
    assert!(out.content.contains("match"), "{}", out.content);
    assert!(uploads(&rig).is_empty());
    assert_eq!(rig.h.mock.file("trk-1").unwrap().content, TRACKER);
}

#[tokio::test]
async fn edit_requires_unique_text_unless_replace_all() {
    let rig = with_tracker().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_edit_file",
            json!({"file_id": "trk-1", "edits": [{"old_text": "樣品", "new_text": "毛球"}]}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.contains("2 times"), "{}", out.content);
    assert!(out.content.contains("lines 1, 5"), "{}", out.content);
    assert!(uploads(&rig).is_empty());
    let out = rig
        .call(
            "agent-a",
            "gdrive_edit_file",
            json!({"file_id": "trk-1", "edits": [
                {"old_text": "樣品", "new_text": "毛球", "replace_all": true}
            ]}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["replacements"], json!([2]));
}

#[tokio::test]
async fn edit_does_not_overwrite_a_file_changed_after_the_read() {
    let rig = with_tracker().await;
    rig.h.mock.bump_modified_after_read("trk-1");
    let out = rig
        .call(
            "agent-a",
            "gdrive_edit_file",
            json!({"file_id": "trk-1", "edits": [{"old_text": "T1", "new_text": "T9"}]}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("modified after it was read"),
        "{}",
        out.content
    );
    assert!(uploads(&rig).is_empty());
    assert_eq!(rig.h.mock.file("trk-1").unwrap().content, TRACKER);
}

#[tokio::test]
async fn edit_of_plain_text_files_keeps_their_type() {
    let rig = connected().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_edit_file",
            json!({"file_id": "txt-1", "edits": [{"old_text": "plain", "new_text": "edited"}]}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let ups = uploads(&rig);
    assert_eq!(ups.len(), 1);
    assert_eq!(ups[0].body, "edited notes");
    assert_eq!(ups[0].content_type.as_deref(), Some("text/plain"));
}

#[tokio::test]
async fn edit_refuses_sheets_binaries_and_folders_without_uploads() {
    let rig = connected().await;
    rig.h.mock.add_file("xlsx-1", "b.xlsx", XLSX, "PK");
    rig.allow("agent-a", "xlsx-1", "b.xlsx", XLSX).await;
    rig.h.mock.add_folder("fold-1", "F", None);
    rig.allow("agent-a", "fold-1", "F", FOLDER_MIME).await;
    rig.h.mock.clear_requests();
    for (id, expect) in [
        ("sheet-1", "update_file"),
        ("xlsx-1", "download_file"),
        ("fold-1", "folder"),
    ] {
        let out = rig
            .call(
                "agent-a",
                "gdrive_edit_file",
                json!({"file_id": id, "edits": [{"old_text": "a", "new_text": "b"}]}),
            )
            .await;
        assert!(out.is_error, "{id}: {}", out.content);
        assert!(out.content.contains(expect), "{id}: {}", out.content);
    }
    // Refused from the allow-list entry alone: nothing read or written.
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn edit_arguments_are_checked_before_google() {
    let rig = connected().await;
    for edits in [json!([]), json!([{"old_text": "", "new_text": "x"}])] {
        let out = rig
            .call(
                "agent-a",
                "gdrive_edit_file",
                json!({"file_id": "txt-1", "edits": edits}),
            )
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("invalid arguments"), "{}", out.content);
    }
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn edit_result_over_the_size_cap_is_refused() {
    let rig = Rig {
        h: Harness::start_with(|s| s.max_file_bytes = 40).await,
        fake: FakeToolSandbox::new(),
    };
    rig.h.connect("agent-a", "code-a").await;
    rig.h.mock.add_file("txt-1", "n.txt", "text/plain", "short");
    rig.allow("agent-a", "txt-1", "n.txt", "text/plain").await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_edit_file",
            json!({"file_id": "txt-1", "edits": [
                {"old_text": "short", "new_text": "x".repeat(41)}
            ]}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.contains("40-byte limit"), "{}", out.content);
    assert!(uploads(&rig).is_empty());
}

// ------------------------------------------------ fix-gdoc-blank-line-growth

/// One and two empty paragraphs between the paragraphs. The mock changes the
/// first line on every export and write, so the tests edit and compare the
/// rest.
const SPACED: &str = "標題\n項目：0\n\n第二段\n\n\n第三段\n";

/// agent-a with `id` of type `mime` holding [`SPACED`].
async fn with_spaced(id: &str, mime: &str) -> Rig {
    let rig = connected().await;
    rig.h.mock.add_file(id, "Spaced", mime, SPACED);
    rig.allow("agent-a", id, "Spaced", mime).await;
    rig
}

/// The mock file's content after its first line.
fn after_first_line(rig: &Rig, id: &str) -> String {
    let content = rig.h.mock.file(id).unwrap().content;
    content.split_once('\n').unwrap().1.to_owned()
}

/// The lines of a `gdrive_read_file` result without their `N: ` prefixes.
fn read_lines(out: &str) -> Vec<String> {
    let (_, body) = out.split_once("---\n").unwrap();
    body.lines()
        .enumerate()
        .map(|(i, l)| {
            let rest = l.strip_prefix(&format!("{}:", i + 1)).expect(l);
            rest.strip_prefix(' ').unwrap_or(rest).to_owned()
        })
        .collect()
}

#[tokio::test]
async fn repeated_edits_of_a_doc_do_not_add_blank_lines() {
    let rig = with_spaced("sp-1", DOC).await;
    for i in 0..5 {
        let out = rig
            .call(
                "agent-a",
                "gdrive_edit_file",
                json!({"file_id": "sp-1", "edits": [
                    {"old_text": format!("項目：{i}"), "new_text": format!("項目：{}", i + 1)}
                ]}),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            after_first_line(&rig, "sp-1"),
            format!("項目：{}\n\n第二段\n\n\n第三段\n", i + 1),
            "after edit {}",
            i + 1
        );
    }
}

#[tokio::test]
async fn doc_lines_match_its_paragraphs_and_survive_a_full_rewrite() {
    let rig = with_spaced("sp-1", DOC).await;
    let out = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "sp-1"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("7 lines in total"), "{}", out.content);
    let lines = read_lines(&out.content);
    assert_eq!(
        lines[1..],
        ["項目：0", "", "第二段", "", "", "第三段"],
        "{}",
        out.content
    );

    let described = rig
        .call(
            "agent-a",
            "gdrive_describe_file",
            json!({"file_id": "sp-1"}),
        )
        .await;
    let v: Value = serde_json::from_str(&described.content).unwrap();
    assert_eq!(v["lines"], 7, "{}", described.content);

    let updated = rig
        .call(
            "agent-a",
            "gdrive_update_file",
            json!({"file_id": "sp-1", "content": format!("{}\n", lines.join("\n"))}),
        )
        .await;
    assert!(!updated.is_error, "{}", updated.content);
    assert_eq!(
        after_first_line(&rig, "sp-1"),
        SPACED.split_once('\n').unwrap().1
    );
}

#[tokio::test]
async fn edit_matches_text_read_across_blank_lines_of_a_doc() {
    let rig = with_spaced("sp-1", DOC).await;
    let read = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "sp-1"}))
        .await;
    let old_text = read_lines(&read.content)[3..7].join("\n");
    let out = rig
        .call(
            "agent-a",
            "gdrive_edit_file",
            json!({"file_id": "sp-1", "edits": [{"old_text": old_text, "new_text": "合併"}]}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(after_first_line(&rig, "sp-1"), "項目：0\n\n合併\n");
}

#[tokio::test]
async fn blank_lines_of_plain_text_files_are_kept_as_is() {
    let rig = with_spaced("md-1", "text/markdown").await;
    let read = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "md-1"}))
        .await;
    assert_eq!(
        read_lines(&read.content),
        SPACED.lines().collect::<Vec<_>>()
    );
    let out = rig
        .call(
            "agent-a",
            "gdrive_edit_file",
            json!({"file_id": "md-1", "edits": [{"old_text": "項目：0", "new_text": "項目：1"}]}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        after_first_line(&rig, "md-1"),
        "項目：1\n\n第二段\n\n\n第三段\n"
    );
}
