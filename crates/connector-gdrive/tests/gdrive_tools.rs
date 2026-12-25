//! Tasks 7.1 / 7.2: the `gdrive_*` platform tools through the core `Tool`
//! interface: spec scenarios of "Drive 工具", and credentials / sandbox
//! isolation of "Google 憑證不暴露給 Agent".

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use agents_core::RunId;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_store::DriveFileSource;
use common::*;
use serde_json::{Value, json};

const DOC: &str = "application/vnd.google-apps.document";

struct Rig {
    h: Harness,
    tools: Vec<Arc<dyn Tool>>,
    fake: FakeToolSandbox,
}

impl Rig {
    async fn new(h: Harness) -> Self {
        let tools = h.gdrive.tools();
        Self {
            h,
            tools,
            fake: FakeToolSandbox::new(),
        }
    }

    async fn call_with(&self, agent_id: &str, cap: usize, tool: &str, input: Value) -> ToolOutput {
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
        let t = self
            .tools
            .iter()
            .find(|t| t.name() == tool)
            .expect("tool exists");
        let out = t.call(&ctx, input).await.unwrap();
        assert!(!lazy.started(), "Drive tools never start the sandbox");
        out
    }

    async fn call(&self, agent_id: &str, tool: &str, input: Value) -> ToolOutput {
        self.call_with(agent_id, 100_000, tool, input).await
    }
}

async fn allow(h: &Harness, id: &str, name: &str, mime: &str) {
    h.store
        .add_drive_file(&agent("agent-a"), id, name, mime, DriveFileSource::Picked)
        .await
        .unwrap();
}

async fn connected() -> Rig {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_file("doc-1", "Plan", DOC, "plan text");
    allow(&h, "doc-1", "Plan", DOC).await;
    h.mock
        .add_file("secret-1", "Not picked", "text/plain", "private");
    h.mock.add_file("echo-auth", "Echo", "text/plain", "");
    allow(&h, "echo-auth", "Echo", "text/plain").await;
    h.mock.clear_requests();
    Rig::new(h).await
}

#[tokio::test]
async fn drive_tools_report_the_google_drive_category() {
    let rig = Rig::new(Harness::start().await).await;
    assert_eq!(rig.tools.len(), 9);
    for tool in &rig.tools {
        assert_eq!(
            tool.category(),
            agents_core::tool::ToolCategory::GoogleDrive,
            "{}",
            tool.name()
        );
    }
}

#[tokio::test]
async fn definitions_are_user_defined_platform_tools() {
    let rig = Rig::new(Harness::start().await).await;
    let names: Vec<_> = rig.tools.iter().map(|t| t.name().to_owned()).collect();
    assert_eq!(
        names,
        [
            "gdrive_list_files",
            "gdrive_describe_file",
            "gdrive_read_file",
            "gdrive_create_file",
            "gdrive_update_file",
            "gdrive_edit_file",
            "gdrive_rename_file",
            "gdrive_download_file",
            "gdrive_upload_file"
        ]
    );
    for t in &rig.tools {
        assert_eq!(
            t.uses_sandbox(),
            t.name().ends_with("_download_file") || t.name().ends_with("_upload_file")
        );
        let d = t.definition();
        assert_eq!(d["name"], t.name());
        assert!(d["description"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(d["input_schema"]["type"], "object");
        assert_eq!(d, t.definition(), "definition is stable");
    }
}

#[tokio::test]
async fn read_picked_google_doc() {
    let rig = connected().await;
    let out = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "doc-1"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(read_body(&out.content), "EXPORT[text/plain]:plan text");
}

#[tokio::test]
async fn read_unauthorized_file_errors_without_google_request() {
    let rig = connected().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_read_file",
            json!({"file_id": "secret-1"}),
        )
        .await;
    assert!(out.is_error);
    assert!(out.content.contains("not authorized"), "{}", out.content);
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn create_file_lands_in_drive_and_allow_list() {
    let rig = connected().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_create_file",
            json!({"name": "notes.txt", "content": "hello"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    let id = v["created"]["id"].as_str().unwrap().to_owned();
    let listed = rig.call("agent-a", "gdrive_list_files", json!({})).await;
    assert!(!listed.is_error);
    assert!(listed.content.contains(&id));
    assert!(listed.content.contains("created"));
    assert!(!listed.content.contains("secret-1"));
    let read = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": id}))
        .await;
    assert_eq!(read_body(&read.content), "hello");
    let upd = rig
        .call(
            "agent-a",
            "gdrive_update_file",
            json!({"file_id": id, "content": "v2"}),
        )
        .await;
    assert!(!upd.is_error, "{}", upd.content);
}

const FOLDER: &str = "application/vnd.google-apps.folder";

/// The JSON metadata part of a recorded multipart create request.
fn create_metadata(r: &common::Recorded) -> Value {
    let start = r.body.find('{').expect("metadata part");
    let end = r.body[start..]
        .find("\r\n")
        .map_or(r.body.len(), |i| start + i);
    serde_json::from_str(r.body[start..end].trim()).expect("metadata JSON")
}

#[tokio::test]
async fn create_file_in_an_allowed_folder_sends_it_as_parent() {
    let rig = connected().await;
    allow(&rig.h, "folder-1", "訂單", FOLDER).await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_create_file",
            json!({"name": "orders.csv", "content": "a,b", "folder_id": "folder-1"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["folder"], json!({"id": "folder-1", "name": "訂單"}));
    // The create, then the default link sharing (gdrive-share-link D2).
    let reqs = rig.h.mock.drive_requests();
    assert_eq!(reqs.len(), 2, "{reqs:?}");
    assert!(reqs[1].path.ends_with("/permissions"), "{reqs:?}");
    assert_eq!(create_metadata(&reqs[0])["parents"], json!(["folder-1"]));
}

#[tokio::test]
async fn create_file_without_folder_sends_no_parents() {
    let rig = connected().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_create_file",
            json!({"name": "notes.txt", "content": "x"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert!(v["folder"].is_null());
    let reqs = rig.h.mock.drive_requests();
    assert!(create_metadata(&reqs[0]).get("parents").is_none());
}

#[tokio::test]
async fn create_file_in_a_folder_outside_the_allow_list_is_refused_locally() {
    let rig = connected().await;
    rig.h.mock.add_file("folder-x", "Private", FOLDER, "");
    rig.h.mock.clear_requests();
    let out = rig
        .call(
            "agent-a",
            "gdrive_create_file",
            json!({"name": "n.txt", "content": "x", "folder_id": "folder-x"}),
        )
        .await;
    assert!(out.is_error);
    assert!(out.content.contains("not authorized"), "{}", out.content);
    assert!(
        out.content.contains("Google"),
        "console hint: {}",
        out.content
    );
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn create_file_with_a_non_folder_parent_is_an_argument_error() {
    let rig = connected().await;
    let out = rig
        .call(
            "agent-a",
            "gdrive_create_file",
            json!({"name": "n.txt", "content": "x", "folder_id": "doc-1"}),
        )
        .await;
    assert!(out.is_error);
    assert!(out.content.contains("not a folder"), "{}", out.content);
    assert!(rig.h.mock.drive_requests().is_empty());
}

async fn create(rig: &Rig, input: Value) -> Value {
    let out = rig.call("agent-a", "gdrive_create_file", input).await;
    assert!(!out.is_error, "{}", out.content);
    serde_json::from_str(&out.content).unwrap()
}

#[tokio::test]
async fn folder_path_creates_missing_folders_below_the_picked_folder() {
    let rig = connected().await;
    rig.h.mock.add_folder("folder-1", "訂單", None);
    allow(&rig.h, "folder-1", "訂單", FOLDER).await;
    let v = create(
        &rig,
        json!({"name": "o.csv", "content": "a", "folder_id": "folder-1",
               "folder_path": "2026-11/報表"}),
    )
    .await;
    let m = &rig.h.mock;
    let month = m.children_named(Some("folder-1"), "2026-11");
    assert_eq!(month.len(), 1);
    let report = m.children_named(Some(&month[0]), "報表");
    assert_eq!(report.len(), 1);
    let file_id = v["created"]["id"].as_str().unwrap();
    assert_eq!(
        m.file(file_id).unwrap().parent.as_deref(),
        Some(report[0].as_str())
    );
    assert_eq!(v["folder"]["id"], report[0].as_str());
    assert_eq!(v["created_folders"].as_array().unwrap().len(), 2);
    // Both new folders and the file are in the allow-list as agent-created.
    let listed = rig
        .h
        .store
        .list_drive_files(&agent("agent-a"))
        .await
        .unwrap();
    for id in [&month[0], &report[0], &file_id.to_owned()] {
        let e = listed.iter().find(|f| &f.file_id == id).expect("listed");
        assert_eq!(e.source, DriveFileSource::Created);
    }
}

#[tokio::test]
async fn folder_path_reuses_the_agents_folders_on_the_next_call() {
    let rig = connected().await;
    rig.h.mock.add_folder("folder-1", "訂單", None);
    allow(&rig.h, "folder-1", "訂單", FOLDER).await;
    let input = |n: &str| json!({"name": n, "content": "a", "folder_id": "folder-1", "folder_path": "2026-11/報表"});
    let first = create(&rig, input("a.csv")).await;
    let second = create(&rig, input("b.csv")).await;
    assert_eq!(first["folder"]["id"], second["folder"]["id"]);
    assert!(second["created_folders"].as_array().unwrap().is_empty());
    assert_eq!(
        rig.h.mock.children_named(Some("folder-1"), "2026-11").len(),
        1
    );
}

#[tokio::test]
async fn folder_path_alone_starts_at_the_drive_root() {
    let rig = connected().await;
    let v = create(
        &rig,
        json!({"name": "w.txt", "content": "a", "folder_path": "週報"}),
    )
    .await;
    let weekly = rig.h.mock.children_named(None, "週報");
    assert_eq!(weekly.len(), 1);
    assert_eq!(v["folder"]["id"], weekly[0].as_str());
}

#[tokio::test]
async fn folder_path_never_reuses_a_folder_outside_the_allow_list() {
    let rig = connected().await;
    rig.h.mock.add_folder("folder-1", "訂單", None);
    allow(&rig.h, "folder-1", "訂單", FOLDER).await;
    // Same name, visible to the app, but removed from (or never in) the list.
    rig.h
        .mock
        .add_folder("removed", "2026-11", Some("folder-1"));
    let v = create(
        &rig,
        json!({"name": "o.csv", "content": "a", "folder_id": "folder-1", "folder_path": "2026-11"}),
    )
    .await;
    assert_ne!(v["folder"]["id"], "removed");
    assert_eq!(
        rig.h.mock.children_named(Some("folder-1"), "2026-11").len(),
        2
    );
}

#[tokio::test]
async fn invalid_folder_paths_send_nothing_to_google() {
    let rig = connected().await;
    for path in ["a//b", "a/./b", "../x", "1/2/3/4/5/6", " / /"] {
        let out = rig
            .call(
                "agent-a",
                "gdrive_create_file",
                json!({"name": "n.txt", "content": "x", "folder_path": path}),
            )
            .await;
        assert!(out.is_error, "{path}: {}", out.content);
        assert!(
            out.content.contains("folder_path"),
            "{path}: {}",
            out.content
        );
    }
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn list_marks_folders_and_folders_have_no_content() {
    let rig = connected().await;
    allow(&rig.h, "folder-1", "訂單", FOLDER).await;
    let listed = rig.call("agent-a", "gdrive_list_files", json!({})).await;
    let v: Value = serde_json::from_str(&listed.content).unwrap();
    let kind = |id: &str| {
        v["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == id)
            .unwrap()["kind"]
            .clone()
    };
    assert_eq!(kind("folder-1"), "folder");
    assert_eq!(kind("doc-1"), "file");
    rig.h.mock.clear_requests();
    for (tool, input) in [
        ("gdrive_read_file", json!({"file_id": "folder-1"})),
        (
            "gdrive_update_file",
            json!({"file_id": "folder-1", "content": "x"}),
        ),
    ] {
        let out = rig.call("agent-a", tool, input).await;
        assert!(out.is_error);
        assert!(
            out.content.contains("is a folder"),
            "{tool}: {}",
            out.content
        );
    }
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn not_connected_points_at_drive_connect() {
    let rig = Rig::new(Harness::start().await).await;
    let out = rig.call("agent-a", "gdrive_list_files", json!({})).await;
    assert!(out.is_error);
    assert!(
        out.content.contains("Google services") && !out.content.contains("/drive"),
        "{}",
        out.content
    );
    assert!(rig.h.mock.requests().is_empty());
}

#[tokio::test]
async fn invalid_input_is_an_error_result() {
    let rig = connected().await;
    let out = rig
        .call("agent-a", "gdrive_read_file", json!({"nope": 1}))
        .await;
    assert!(out.is_error);
}

#[tokio::test]
async fn result_is_capped_with_truncation_note() {
    let rig = connected().await;
    rig.h
        .mock
        .add_file("big", "Big", "text/plain", &"x".repeat(3000));
    allow(&rig.h, "big", "Big", "text/plain").await;
    let out = rig
        .call_with(
            "agent-a",
            200,
            "gdrive_read_file",
            json!({"file_id": "big"}),
        )
        .await;
    assert!(!out.is_error);
    assert!(out.content.len() <= 200);
    assert!(out.content.contains("truncated"));
}

#[tokio::test]
async fn other_agent_cannot_use_this_agents_files() {
    let rig = connected().await;
    rig.h.connect("agent-b", "code-b").await;
    let out = rig
        .call("agent-b", "gdrive_read_file", json!({"file_id": "doc-1"}))
        .await;
    assert!(out.is_error);
}

/// Task 7.2: no Google credential in definitions, results (including a
/// Google error that echoes the Authorization header), or the sandbox.
#[tokio::test]
async fn credentials_never_reach_model_facing_data_or_sandbox() {
    let rig = connected().await;
    let mut seen = vec![];
    for t in &rig.tools {
        seen.push(t.definition().to_string());
    }
    seen.push(
        rig.call("agent-a", "gdrive_list_files", json!({}))
            .await
            .content,
    );
    seen.push(
        rig.call("agent-a", "gdrive_read_file", json!({"file_id": "doc-1"}))
            .await
            .content,
    );
    let err = rig
        .call(
            "agent-a",
            "gdrive_read_file",
            json!({"file_id": "echo-auth"}),
        )
        .await;
    assert!(err.is_error);
    seen.push(err.content);
    seen.push(
        rig.call(
            "agent-a",
            "gdrive_create_file",
            json!({"name": "a.txt", "content": "c"}),
        )
        .await
        .content,
    );

    let mut secrets = rig.h.mock.all_secrets();
    secrets.push(CLIENT_SECRET.to_owned());
    secrets.push(refresh_for("code-a"));
    assert!(secrets.len() >= 3);
    for s in &secrets {
        for text in &seen {
            assert!(!text.contains(s.as_str()), "secret leaked: {text}");
        }
    }
    assert!(rig.fake.started().is_empty(), "no sandbox was started");
}
