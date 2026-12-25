//! Blind acceptance tests for drive-folder-placement, written from the spec
//! delta (「將檔案建立在指定資料夾」, 「選取資料夾不開放讀取其原有內容」,
//! folder scenarios of 「Drive 工具」 and 「以 Picker 選取可存取的檔案」).

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use agents_connector_gdrive::PICKER_FILES_PATH;
use agents_core::RunId;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_store::DriveFileSource;
use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use url::Url;

const DOC: &str = "application/vnd.google-apps.document";
const FOLDER: &str = "application/vnd.google-apps.folder";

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

    async fn call(&self, agent_id: &str, tool: &str, input: Value) -> ToolOutput {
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
            max_result_bytes: 100_000,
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

    async fn create(&self, agent_id: &str, input: Value) -> ToolOutput {
        self.call(agent_id, "gdrive_create_file", input).await
    }

    async fn allowed(&self, agent_id: &str) -> Vec<(String, String, DriveFileSource)> {
        self.h
            .store
            .list_drive_files(&agent(agent_id))
            .await
            .unwrap()
            .into_iter()
            .map(|f| (f.file_id, f.mime_type, f.source))
            .collect()
    }

    fn source_of(list: &[(String, String, DriveFileSource)], id: &str) -> Option<DriveFileSource> {
        list.iter().find(|(i, _, _)| i == id).map(|(_, _, s)| *s)
    }

    /// Number of Drive requests that would create or change something.
    fn mutating_requests(&self) -> usize {
        self.h
            .mock
            .drive_requests()
            .iter()
            .filter(|r| r.method != "GET")
            .count()
    }

    fn mock_file_count(&self) -> usize {
        self.h.mock.state().files.len()
    }
}

async fn allow(h: &Harness, agent_id: &str, id: &str, name: &str, mime: &str) {
    h.store
        .add_drive_file(&agent(agent_id), id, name, mime, DriveFileSource::Picked)
        .await
        .unwrap();
}

/// agent-a connected; a picked folder 「訂單」 (folder-1) at the Drive root and
/// a picked Google Doc (doc-1).
async fn rig() -> Rig {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_folder("folder-1", "訂單", None);
    allow(&h, "agent-a", "folder-1", "訂單", FOLDER).await;
    h.mock.add_file("doc-1", "Plan", DOC, "plan text");
    allow(&h, "agent-a", "doc-1", "Plan", DOC).await;
    h.mock.clear_requests();
    Rig::new(h).await
}

fn created_id(out: &ToolOutput) -> String {
    assert!(!out.is_error, "create failed: {}", out.content);
    let v: Value = serde_json::from_str(&out.content).expect("create output is JSON");
    v["created"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no created.id in {}", out.content))
        .to_owned()
}

fn parent_of(rig: &Rig, id: &str) -> Option<String> {
    rig.h.mock.file(id).expect("exists in mock Drive").parent
}

// ---------------------------------------------------------------------------
// 將檔案建立在指定資料夾
// ---------------------------------------------------------------------------

#[tokio::test]
async fn file_lands_in_picked_folder_and_in_allow_list() {
    let rig = rig().await;
    let out = rig
        .create(
            "agent-a",
            json!({"name": "o.csv", "content": "a,b", "folder_id": "folder-1"}),
        )
        .await;
    let id = created_id(&out);
    assert_eq!(parent_of(&rig, &id).as_deref(), Some("folder-1"));
    let list = rig.allowed("agent-a").await;
    assert_eq!(Rig::source_of(&list, &id), Some(DriveFileSource::Created));
    // Readable back.
    let read = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": id}))
        .await;
    assert!(!read.is_error, "{}", read.content);
    assert_eq!(read_body(&read.content), "a,b");
}

#[tokio::test]
async fn sub_path_creates_missing_folders_as_agent_created() {
    let rig = rig().await;
    let out = rig
        .create(
            "agent-a",
            json!({"name": "r.txt", "content": "x", "folder_id": "folder-1",
                   "folder_path": "2026-11/報表"}),
        )
        .await;
    let id = created_id(&out);
    let month = rig.h.mock.children_named(Some("folder-1"), "2026-11");
    assert_eq!(month.len(), 1, "2026-11 created once under 訂單");
    assert_eq!(rig.h.mock.file(&month[0]).unwrap().mime, FOLDER);
    let report = rig.h.mock.children_named(Some(&month[0]), "報表");
    assert_eq!(report.len(), 1, "報表 created once under 2026-11");
    assert_eq!(rig.h.mock.file(&report[0]).unwrap().mime, FOLDER);
    assert_eq!(parent_of(&rig, &id).as_deref(), Some(report[0].as_str()));

    let list = rig.allowed("agent-a").await;
    for x in [&month[0], &report[0], &id] {
        assert_eq!(
            Rig::source_of(&list, x),
            Some(DriveFileSource::Created),
            "{x} should be agent-created in allow-list: {list:?}"
        );
    }
    // The user's folder stays a picked entry.
    assert_eq!(
        Rig::source_of(&list, "folder-1"),
        Some(DriveFileSource::Picked)
    );
}

#[tokio::test]
async fn second_call_reuses_agent_created_sub_folders() {
    let rig = rig().await;
    let input = |n: &str| json!({"name": n, "content": "x", "folder_id": "folder-1", "folder_path": "2026-11/報表"});
    let first = created_id(&rig.create("agent-a", input("a.txt")).await);
    let folders_before = rig
        .h
        .mock
        .state()
        .files
        .values()
        .filter(|f| f.mime == FOLDER)
        .count();
    let second = created_id(&rig.create("agent-a", input("b.txt")).await);
    let folders_after = rig
        .h
        .mock
        .state()
        .files
        .values()
        .filter(|f| f.mime == FOLDER)
        .count();
    assert_eq!(folders_before, folders_after, "no new folders on 2nd call");
    assert_eq!(parent_of(&rig, &first), parent_of(&rig, &second));
    let month = rig.h.mock.children_named(Some("folder-1"), "2026-11");
    assert_eq!(month.len(), 1);
    assert_eq!(rig.h.mock.children_named(Some(&month[0]), "報表").len(), 1);
}

/// The agent loop runs one turn's tool calls concurrently. Calls whose
/// `folder_path` share parent folders must reuse one folder each, not each
/// create their own (prod: 26 parallel creates left 19 duplicate parents).
#[tokio::test]
async fn concurrent_calls_sharing_parents_create_each_folder_once() {
    let rig = rig().await;
    // Every lookup overlaps the others, as with real Drive latency.
    rig.h
        .mock
        .set_child_query_delay(std::time::Duration::from_millis(100));
    let input = |name: &str, path: &str| json!({"name": name, "content": "x", "folder_id": "folder-1", "folder_path": path});
    let (a1, a2, a3, b1, b1_again) = tokio::join!(
        rig.create("agent-a", input("1.txt", "00_治理/00-1_合約")),
        rig.create("agent-a", input("2.txt", "00_治理/00-2_會議")),
        rig.create("agent-a", input("3.txt", "00_治理/00-3_進度")),
        rig.create("agent-a", input("4.txt", "01_個案/01-1_評估")),
        rig.create("agent-a", input("5.txt", "01_個案/01-1_評估")),
    );

    let gov = rig.h.mock.children_named(Some("folder-1"), "00_治理");
    assert_eq!(gov.len(), 1, "00_治理 created once: {gov:?}");
    let case = rig.h.mock.children_named(Some("folder-1"), "01_個案");
    assert_eq!(case.len(), 1, "01_個案 created once: {case:?}");
    for (out, sub) in [(&a1, "00-1_合約"), (&a2, "00-2_會議"), (&a3, "00-3_進度")] {
        let subs = rig.h.mock.children_named(Some(&gov[0]), sub);
        assert_eq!(subs.len(), 1, "{sub} created once");
        assert_eq!(
            parent_of(&rig, &created_id(out)).as_deref(),
            Some(subs[0].as_str())
        );
    }
    let eval = rig.h.mock.children_named(Some(&case[0]), "01-1_評估");
    assert_eq!(eval.len(), 1, "same full path twice → one folder");
    for out in [&b1, &b1_again] {
        assert_eq!(
            parent_of(&rig, &created_id(out)).as_deref(),
            Some(eval[0].as_str())
        );
    }
    // 2 parents + 4 sub-folders, nothing more.
    let created = rig
        .h
        .mock
        .state()
        .files
        .iter()
        .filter(|(id, f)| f.mime == FOLDER && id.starts_with("folder-new-"))
        .count();
    assert_eq!(created, 6, "only the 6 distinct folders are created");
}

#[tokio::test]
async fn path_only_starts_at_drive_root_and_is_reused() {
    let rig = rig().await;
    let a = created_id(
        &rig.create(
            "agent-a",
            json!({"name": "w1.txt", "content": "x", "folder_path": "週報"}),
        )
        .await,
    );
    let weekly = rig.h.mock.children_named(None, "週報");
    assert_eq!(weekly.len(), 1, "週報 created at root");
    assert_eq!(parent_of(&rig, &a).as_deref(), Some(weekly[0].as_str()));
    // Not created under the picked folder.
    assert!(
        rig.h
            .mock
            .children_named(Some("folder-1"), "週報")
            .is_empty()
    );
    let list = rig.allowed("agent-a").await;
    assert_eq!(
        Rig::source_of(&list, &weekly[0]),
        Some(DriveFileSource::Created)
    );
    let b = created_id(
        &rig.create(
            "agent-a",
            json!({"name": "w2.txt", "content": "y", "folder_path": "週報"}),
        )
        .await,
    );
    assert_eq!(rig.h.mock.children_named(None, "週報").len(), 1);
    assert_eq!(parent_of(&rig, &b).as_deref(), Some(weekly[0].as_str()));
}

#[tokio::test]
async fn folder_not_in_allow_list_is_unauthorized_with_console_hint_and_no_request() {
    let rig = rig().await;
    rig.h.mock.add_folder("folder-x", "Private", None);
    let before = rig.mock_file_count();
    let out = rig
        .create(
            "agent-a",
            json!({"name": "n.txt", "content": "x", "folder_id": "folder-x", "folder_path": "a/b"}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    let c = out.content.to_lowercase();
    assert!(
        c.contains("not authorized") || c.contains("unauthorized"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("agent-a") && out.content.contains("Google"),
        "console hint naming 「agent-a Google 服務」 expected: {}",
        out.content
    );
    assert!(
        rig.h.mock.drive_requests().is_empty(),
        "no Google request: {:?}",
        rig.h.mock.drive_requests()
    );
    assert_eq!(rig.mock_file_count(), before);
}

#[tokio::test]
async fn file_id_used_as_folder_is_argument_error_and_creates_nothing() {
    let rig = rig().await;
    let before_files = rig.mock_file_count();
    let before_list = rig.allowed("agent-a").await.len();
    for input in [
        json!({"name": "n.txt", "content": "x", "folder_id": "doc-1"}),
        json!({"name": "n.txt", "content": "x", "folder_id": "doc-1", "folder_path": "sub"}),
    ] {
        let out = rig.create("agent-a", input.clone()).await;
        assert!(out.is_error, "{input}: {}", out.content);
        assert!(
            out.content.to_lowercase().contains("folder"),
            "error should say it is not a folder: {}",
            out.content
        );
    }
    assert_eq!(
        rig.mutating_requests(),
        0,
        "{:?}",
        rig.h.mock.drive_requests()
    );
    assert_eq!(rig.mock_file_count(), before_files);
    assert_eq!(rig.allowed("agent-a").await.len(), before_list);
}

#[tokio::test]
async fn invalid_paths_are_argument_errors_with_zero_drive_requests() {
    let rig = rig().await;
    let bad = ["a//b", "a/./b", ".", "..", "a/..", "../x", "a/b/c/d/e/f"];
    for path in bad {
        for with_folder in [false, true] {
            let mut input = json!({"name": "n.txt", "content": "x", "folder_path": path});
            if with_folder {
                input["folder_id"] = json!("folder-1");
            }
            let out = rig.create("agent-a", input).await;
            assert!(
                out.is_error,
                "path {path:?} (folder_id={with_folder}) should be rejected: {}",
                out.content
            );
            assert!(
                rig.h.mock.drive_requests().is_empty(),
                "path {path:?} (folder_id={with_folder}) sent requests: {:?}",
                rig.h.mock.drive_requests()
            );
        }
    }
}

/// Spec 「路徑前後的斜線」: outer '/' and blanks are ignored, so `/週報`,
/// `週報/` and ` /週報/ ` all land in the same root folder `週報`.
#[tokio::test]
async fn outer_slashes_are_ignored() {
    let rig = rig().await;
    let mut folders = Vec::new();
    for path in ["/週報", "週報/", " /週報/ "] {
        let out = rig
            .create(
                "agent-a",
                json!({"name": "n.txt", "content": "x", "folder_path": path}),
            )
            .await;
        assert!(!out.is_error, "{path:?}: {}", out.content);
        let v: serde_json::Value = serde_json::from_str(&out.content).unwrap();
        folders.push(v["folder"]["name"].clone());
        folders.dedup();
    }
    assert_eq!(folders, [json!("週報")]);
    assert_eq!(rig.h.mock.children_named(None, "週報").len(), 1);
}

/// Spec 「路徑前後的斜線」: an empty path or only '/' means no path; the
/// file goes to the Drive root (or straight into `folder_id`).
#[tokio::test]
async fn empty_or_slash_only_path_means_no_path() {
    let rig = rig().await;
    for path in ["", "/", " / "] {
        let out = rig
            .create(
                "agent-a",
                json!({"name": "n.txt", "content": "x", "folder_path": path}),
            )
            .await;
        assert!(!out.is_error, "{path:?}: {}", out.content);
        let v: serde_json::Value = serde_json::from_str(&out.content).unwrap();
        assert!(v["folder"].is_null(), "{path:?}: {v}");
        assert!(v["created_folders"].as_array().unwrap().is_empty());
    }
}

#[tokio::test]
async fn five_levels_is_allowed() {
    let rig = rig().await;
    let id = created_id(
        &rig.create(
            "agent-a",
            json!({"name": "deep.txt", "content": "x", "folder_id": "folder-1",
                   "folder_path": "a/b/c/d/e"}),
        )
        .await,
    );
    let mut parent = "folder-1".to_owned();
    for seg in ["a", "b", "c", "d", "e"] {
        let c = rig.h.mock.children_named(Some(&parent), seg);
        assert_eq!(c.len(), 1, "segment {seg}");
        parent = c[0].clone();
    }
    assert_eq!(parent_of(&rig, &id), Some(parent));
}

#[tokio::test]
async fn whitespace_only_segment_is_rejected() {
    let rig = rig().await;
    let out = rig
        .create(
            "agent-a",
            json!({"name": "n.txt", "content": "x", "folder_path": "a/   /b"}),
        )
        .await;
    assert!(
        out.is_error,
        "whitespace-only segment accepted: {}",
        out.content
    );
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn quote_and_backslash_segments_create_exact_names() {
    let rig = rig().await;
    let path = r"O'Brien/a\b/x' or name contains '";
    let id = created_id(
        &rig.create(
            "agent-a",
            json!({"name": "q.txt", "content": "x", "folder_id": "folder-1", "folder_path": path}),
        )
        .await,
    );
    let one = rig.h.mock.children_named(Some("folder-1"), "O'Brien");
    assert_eq!(one.len(), 1, "exact name O'Brien");
    let two = rig.h.mock.children_named(Some(&one[0]), r"a\b");
    assert_eq!(two.len(), 1, r"exact name a\b");
    let three = rig
        .h
        .mock
        .children_named(Some(&two[0]), "x' or name contains '");
    assert_eq!(three.len(), 1, "exact injected-looking name");
    assert_eq!(parent_of(&rig, &id), Some(three[0].clone()));
    // Second call finds the same folders (lookup query escaped correctly).
    let id2 = created_id(
        &rig.create(
            "agent-a",
            json!({"name": "q2.txt", "content": "x", "folder_id": "folder-1", "folder_path": path}),
        )
        .await,
    );
    assert_eq!(parent_of(&rig, &id2), Some(three[0].clone()));
    assert_eq!(
        rig.h.mock.children_named(Some("folder-1"), "O'Brien").len(),
        1
    );
}

#[tokio::test]
async fn unicode_and_emoji_segment_names_are_kept() {
    let rig = rig().await;
    let id = created_id(
        &rig.create(
            "agent-a",
            json!({"name": "u.txt", "content": "x", "folder_path": "報表 📊/２０２６年"}),
        )
        .await,
    );
    let a = rig.h.mock.children_named(None, "報表 📊");
    assert_eq!(a.len(), 1);
    let b = rig.h.mock.children_named(Some(&a[0]), "２０２６年");
    assert_eq!(b.len(), 1);
    assert_eq!(parent_of(&rig, &id), Some(b[0].clone()));
}

#[tokio::test]
async fn other_agents_folder_is_unauthorized_for_agent_a() {
    let rig = rig().await;
    rig.h.connect("agent-b", "code-b").await;
    rig.h.mock.add_folder("folder-b", "B 的資料夾", None);
    allow(&rig.h, "agent-b", "folder-b", "B 的資料夾", FOLDER).await;
    rig.h.mock.clear_requests();
    let before = rig.mock_file_count();
    let out = rig
        .create(
            "agent-a",
            json!({"name": "n.txt", "content": "x", "folder_id": "folder-b"}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.to_lowercase().contains("not authorized"),
        "{}",
        out.content
    );
    assert!(rig.h.mock.drive_requests().is_empty());
    assert_eq!(rig.mock_file_count(), before);
    // agent-b itself can use it.
    let id = created_id(
        &rig.create(
            "agent-b",
            json!({"name": "n.txt", "content": "x", "folder_id": "folder-b"}),
        )
        .await,
    );
    assert_eq!(parent_of(&rig, &id).as_deref(), Some("folder-b"));
    assert!(Rig::source_of(&rig.allowed("agent-a").await, &id).is_none());
}

#[tokio::test]
async fn agent_created_sub_folder_can_be_used_as_folder_id() {
    let rig = rig().await;
    rig.create(
        "agent-a",
        json!({"name": "a.txt", "content": "x", "folder_id": "folder-1", "folder_path": "sub"}),
    )
    .await;
    let sub = rig.h.mock.children_named(Some("folder-1"), "sub");
    assert_eq!(sub.len(), 1);
    let id = created_id(
        &rig.create(
            "agent-a",
            json!({"name": "b.txt", "content": "x", "folder_id": sub[0]}),
        )
        .await,
    );
    assert_eq!(parent_of(&rig, &id), Some(sub[0].clone()));
}

#[tokio::test]
async fn removed_folder_becomes_unauthorized_but_files_in_it_stay_accessible() {
    let rig = rig().await;
    let id = created_id(
        &rig.create(
            "agent-a",
            json!({"name": "keep.txt", "content": "kept", "folder_id": "folder-1"}),
        )
        .await,
    );
    rig.h
        .store
        .test_agent_store(&agent("agent-a"))
        .await
        .remove_drive_files(&["folder-1".to_owned()])
        .await
        .unwrap();
    rig.h.mock.clear_requests();
    let out = rig
        .create(
            "agent-a",
            json!({"name": "n.txt", "content": "x", "folder_id": "folder-1"}),
        )
        .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.to_lowercase().contains("not authorized"),
        "{}",
        out.content
    );
    assert!(rig.h.mock.drive_requests().is_empty());
    assert!(
        rig.h.mock.file("folder-1").is_some(),
        "Drive folder untouched"
    );
    let read = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": id}))
        .await;
    assert!(!read.is_error, "{}", read.content);
    assert_eq!(read_body(&read.content), "kept");
}

// ---------------------------------------------------------------------------
// Drive 工具: list marks kinds, folders have no content
// ---------------------------------------------------------------------------

#[tokio::test]
async fn listing_marks_files_and_folders() {
    let rig = rig().await;
    let out = rig.call("agent-a", "gdrive_list_files", json!({})).await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).expect("list output JSON");
    let files = v["files"].as_array().expect("files array");
    assert_eq!(files.len(), 2, "{}", out.content);
    let kind = |id: &str| {
        files
            .iter()
            .find(|f| f["id"] == id)
            .unwrap_or_else(|| panic!("{id} missing in {}", out.content))["kind"]
            .clone()
    };
    assert_eq!(kind("folder-1"), "folder");
    assert_eq!(kind("doc-1"), "file");
}

#[tokio::test]
async fn read_or_update_on_folder_errors_without_download_or_upload() {
    let rig = rig().await;
    // Also an agent-created sub-folder.
    rig.create(
        "agent-a",
        json!({"name": "a.txt", "content": "x", "folder_id": "folder-1", "folder_path": "sub"}),
    )
    .await;
    let sub = rig.h.mock.children_named(Some("folder-1"), "sub")[0].clone();
    for folder in ["folder-1".to_owned(), sub] {
        rig.h.mock.clear_requests();
        for (tool, input) in [
            ("gdrive_read_file", json!({"file_id": folder})),
            (
                "gdrive_update_file",
                json!({"file_id": folder, "content": "overwrite"}),
            ),
        ] {
            let out = rig.call("agent-a", tool, input).await;
            assert!(out.is_error, "{tool} on {folder}: {}", out.content);
            assert!(
                out.content.to_lowercase().contains("folder"),
                "{tool} on {folder} should say it is a folder: {}",
                out.content
            );
        }
        let bad: Vec<_> = rig
            .h
            .mock
            .drive_requests()
            .into_iter()
            .filter(|r| {
                r.query.contains("alt=media")
                    || r.path.ends_with("/export")
                    || r.path.contains("/upload/")
                    || r.method != "GET"
            })
            .collect();
        assert!(bad.is_empty(), "download/upload sent for {folder}: {bad:?}");
    }
}

// ---------------------------------------------------------------------------
// Picker: picking a folder / 選取資料夾不開放讀取其原有內容
// ---------------------------------------------------------------------------

#[tokio::test]
async fn picking_a_folder_adds_only_the_folder_and_its_contents_stay_unauthorized() {
    let h = Harness::start().await;
    let picker = h.connect("agent-a", "code-a").await;
    let session = query(&Url::parse(&picker).unwrap(), "t").unwrap();
    h.mock.add_folder("orders", "訂單", None);
    h.mock.add_file("x-1", "X", "text/plain", "existing secret");
    h.mock.state().files.get_mut("x-1").unwrap().parent = Some("orders".into());

    let resp = h
        .post_json(
            PICKER_FILES_PATH,
            &json!({
                "t": session,
                "files": [ { "id": "orders", "name": "訂單", "mimeType": FOLDER } ],
            }),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let files = h.store.list_drive_files(&agent("agent-a")).await.unwrap();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0].file_id, "orders");
    assert_eq!(files[0].mime_type, FOLDER);
    assert_eq!(files[0].source, DriveFileSource::Picked);

    h.mock.clear_requests();
    let rig = Rig::new(h).await;
    let listed = rig.call("agent-a", "gdrive_list_files", json!({})).await;
    assert!(!listed.is_error, "{}", listed.content);
    assert!(!listed.content.contains("x-1"), "{}", listed.content);
    let v: Value = serde_json::from_str(&listed.content).unwrap();
    let entry = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "orders")
        .cloned()
        .expect("folder listed");
    assert_eq!(entry["kind"], "folder");

    let read = rig
        .call("agent-a", "gdrive_read_file", json!({"file_id": "x-1"}))
        .await;
    assert!(read.is_error, "{}", read.content);
    assert!(
        read.content.to_lowercase().contains("not authorized"),
        "{}",
        read.content
    );
    assert!(!read.content.contains("existing secret"));
    let upd = rig
        .call(
            "agent-a",
            "gdrive_update_file",
            json!({"file_id": "x-1", "content": "pwned"}),
        )
        .await;
    assert!(upd.is_error, "{}", upd.content);
    assert!(
        rig.h.mock.drive_requests().is_empty(),
        "{:?}",
        rig.h.mock.drive_requests()
    );
    assert_eq!(rig.h.mock.file("x-1").unwrap().content, "existing secret");

    // Saving into the picked folder works and does not expose X.
    let id = created_id(
        &rig.create(
            "agent-a",
            json!({"name": "new.txt", "content": "n", "folder_id": "orders"}),
        )
        .await,
    );
    assert_eq!(parent_of(&rig, &id).as_deref(), Some("orders"));
    assert!(Rig::source_of(&rig.allowed("agent-a").await, "x-1").is_none());
}
