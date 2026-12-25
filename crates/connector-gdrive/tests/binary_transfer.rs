//! gdrive-binary-files: `gdrive_download_file` / `gdrive_upload_file`
//! through the core `Tool` interface with a fake sandbox, and the binary
//! guards of `gdrive_update_file` / `gdrive_read_file`. Spec scenarios of
//! "下載檔案到 workspace", "從 workspace 上傳檔案", "傳輸限於 workspace" and
//! "二進位檔不以文字覆寫".

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use agents_core::RunId;
use agents_core::testing_tool_sandbox::{FakeToolSandbox, output};
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_core::workspace_file::{EXIT_NOT_FOUND, EXIT_OUTSIDE, EXIT_TOO_LARGE};
use agents_store::DriveFileSource;
use common::*;
use serde_json::{Value, json};

const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
const SHEET: &str = "application/vnd.google-apps.spreadsheet";
const FORM: &str = "application/vnd.google-apps.form";
/// `max_file_bytes` of the test harness (`common::settings`).
const CAP: usize = 4096;
/// Valid UTF-8 (the mock stores text) with NUL, control and CJK characters.
const BODY: &str = "PK\u{3}\u{4}\0\r\n系統\u{1b}[0m";

struct Rig {
    h: Harness,
    tools: Vec<Arc<dyn Tool>>,
    fake: FakeToolSandbox,
}

/// One tool call's result and whether it started the sandbox.
struct Called {
    out: ToolOutput,
    started: bool,
}

impl Rig {
    async fn new() -> Self {
        let h = Harness::start().await;
        h.connect("agent-a", "code-a").await;
        let rig = Self {
            tools: h.gdrive.tools(),
            h,
            fake: FakeToolSandbox::new(),
        };
        rig.h.mock.add_file("x1", "系統範本.xlsx", XLSX, BODY);
        rig.allow("x1", "系統範本.xlsx", XLSX).await;
        rig.h.mock.add_file("s1", "預算", SHEET, "a,b");
        rig.allow("s1", "預算", SHEET).await;
        rig.h.mock.add_file("f1", "表單", FORM, "");
        rig.allow("f1", "表單", FORM).await;
        rig.h.mock.add_folder("dir-1", "訂單", None);
        rig.allow("dir-1", "訂單", FOLDER_MIME).await;
        rig.h.mock.add_file("t1", "notes.txt", "text/plain", "old");
        rig.allow("t1", "notes.txt", "text/plain").await;
        rig.h.mock.add_file("secret", "Not picked", XLSX, "private");
        rig.h.mock.clear_requests();
        rig
    }

    async fn allow(&self, id: &str, name: &str, mime: &str) {
        self.h
            .store
            .add_drive_file(&agent("agent-a"), id, name, mime, DriveFileSource::Picked)
            .await
            .unwrap();
    }

    async fn call(&self, tool: &str, input: Value) -> Called {
        let spec = common::spec("agent-a");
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
        Called {
            out,
            started: lazy.started(),
        }
    }

    /// Requests that would upload or create anything in Drive.
    fn drive_writes(&self) -> Vec<Recorded> {
        self.h
            .mock
            .drive_requests()
            .into_iter()
            .filter(|r| r.method != "GET")
            .collect()
    }

    fn drive_downloads(&self) -> Vec<Recorded> {
        self.h
            .mock
            .drive_requests()
            .into_iter()
            .filter(|r| r.query.contains("alt=media") || r.path.ends_with("/export"))
            .collect()
    }

    async fn entry(&self, id: &str) -> Option<agents_store::DriveFile> {
        self.h
            .store
            .drive_file(&agent("agent-a"), id)
            .await
            .unwrap()
    }
}

fn ok(c: &Called) -> Value {
    assert!(!c.out.is_error, "{}", c.out.content);
    serde_json::from_str(&c.out.content).unwrap()
}

fn err(c: &Called, needle: &str) {
    assert!(c.out.is_error, "expected an error: {}", c.out.content);
    assert!(
        c.out.content.contains(needle),
        "`{needle}` not in: {}",
        c.out.content
    );
}

// ------------------------------------------------------------- download

#[tokio::test]
async fn downloads_a_picked_xlsx_to_the_default_path() {
    let rig = Rig::new().await;
    rig.fake.push_exec(Ok(output(
        0,
        "/workspace/drive/x1/系統範本.xlsx".as_bytes(),
        b"",
    )));
    let c = rig
        .call("gdrive_download_file", json!({ "file_id": "x1" }))
        .await;
    let v = ok(&c);
    assert_eq!(v["saved_to"], "/workspace/drive/x1/系統範本.xlsx");
    assert_eq!(v["bytes"], BODY.len());
    assert_eq!(v["file"]["mime_type"], XLSX);
    assert!(v["exported_as"].is_null());
    let execs = rig.fake.execs();
    assert_eq!(execs.len(), 1);
    let req = &execs[0].request;
    assert_eq!(req.argv[4], "/workspace/drive/x1/系統範本.xlsx");
    assert_eq!(req.stdin.as_deref(), Some(BODY.as_bytes()), "byte for byte");
    let dl = rig.drive_downloads();
    assert_eq!(dl.len(), 1);
    assert_eq!(dl[0].query_map()["alt"], "media");
}

#[tokio::test]
async fn google_sheets_are_exported_as_xlsx() {
    let rig = Rig::new().await;
    let c = rig
        .call("gdrive_download_file", json!({ "file_id": "s1" }))
        .await;
    let v = ok(&c);
    assert_eq!(v["exported_as"], XLSX);
    let execs = rig.fake.execs();
    assert_eq!(execs[0].request.argv[4], "/workspace/drive/s1/預算.xlsx");
    let export = &rig.drive_downloads()[0];
    assert!(export.path.ends_with("/files/s1/export"));
    assert_eq!(export.query_map()["mimeType"], XLSX);
    assert_eq!(
        execs[0].request.stdin.as_deref(),
        Some(format!("EXPORT[{XLSX}]:a,b").as_bytes())
    );
}

#[tokio::test]
async fn downloads_to_a_requested_path() {
    let rig = Rig::new().await;
    let c = rig
        .call(
            "gdrive_download_file",
            json!({ "file_id": "x1", "path": "/workspace/templates/order.xlsx" }),
        )
        .await;
    ok(&c);
    assert_eq!(
        rig.fake.execs()[0].request.argv[4],
        "/workspace/templates/order.xlsx"
    );
}

#[tokio::test]
async fn download_outside_the_workspace_never_reaches_google_or_the_sandbox() {
    let rig = Rig::new().await;
    for path in ["/tmp/a.xlsx", "/workspace/../etc/x", "rel/a.xlsx"] {
        let c = rig
            .call(
                "gdrive_download_file",
                json!({ "file_id": "x1", "path": path }),
            )
            .await;
        assert!(c.out.is_error, "{path}: {}", c.out.content);
        assert!(!c.started, "{path}: sandbox started");
    }
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn download_refuses_folders_unauthorized_and_unsupported_files() {
    let rig = Rig::new().await;
    let c = rig
        .call("gdrive_download_file", json!({ "file_id": "dir-1" }))
        .await;
    err(&c, "is a folder");
    assert!(!c.started);
    let c = rig
        .call("gdrive_download_file", json!({ "file_id": "secret" }))
        .await;
    err(&c, "file not authorized");
    err(&c, "Google services");
    assert!(!c.started);
    assert!(
        rig.h.mock.drive_requests().is_empty(),
        "no request for refused ids"
    );
    let c = rig
        .call("gdrive_download_file", json!({ "file_id": "f1" }))
        .await;
    err(&c, "cannot be downloaded");
    assert!(!c.started);
    assert!(rig.drive_downloads().is_empty());
}

#[tokio::test]
async fn download_of_a_too_large_file_writes_nothing() {
    let rig = Rig::new().await;
    let big = "x".repeat(CAP + 1);
    rig.h.mock.add_file("big", "big.xlsx", XLSX, &big);
    rig.allow("big", "big.xlsx", XLSX).await;
    let c = rig
        .call("gdrive_download_file", json!({ "file_id": "big" }))
        .await;
    err(&c, "limit");
    assert!(!c.started, "nothing written to the workspace");
}

#[tokio::test]
async fn download_reports_a_path_that_resolves_outside() {
    let rig = Rig::new().await;
    rig.fake
        .push_exec(Ok(output(EXIT_OUTSIDE, b"", b"/etc/hostname")));
    let c = rig
        .call(
            "gdrive_download_file",
            json!({ "file_id": "x1", "path": "/workspace/link.xlsx" }),
        )
        .await;
    err(&c, "outside /workspace");
}

// --------------------------------------------------------------- upload

#[tokio::test]
async fn uploads_an_xlsx_into_a_picked_folder_unchanged() {
    let rig = Rig::new().await;
    rig.fake.push_exec(Ok(output(0, BODY.as_bytes(), b"")));
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/out/訂貨單匯入.xlsx", "folder_id": "dir-1" }),
        )
        .await;
    let v = ok(&c);
    let id = v["created"]["id"].as_str().unwrap().to_owned();
    assert_eq!(v["created"]["name"], "訂貨單匯入.xlsx");
    assert_eq!(v["created"]["mime_type"], XLSX);
    assert_eq!(v["folder"]["id"], "dir-1");
    let f = rig.h.mock.file(&id).unwrap();
    assert_eq!(f.content, BODY, "byte for byte");
    assert_eq!(f.mime, XLSX, "stays an xlsx");
    assert_eq!(f.parent.as_deref(), Some("dir-1"));
    let e = rig.entry(&id).await.expect("added to the allow-list");
    assert_eq!(e.source, DriveFileSource::Created);
    let execs = rig.fake.execs();
    assert_eq!(execs.len(), 1);
    assert_eq!(execs[0].request.argv[4], "/workspace/out/訂貨單匯入.xlsx");
    assert_eq!(
        execs[0].request.argv[5],
        CAP.to_string(),
        "size limit passed to the read script"
    );
    let upload = &rig.drive_writes()[0];
    assert!(upload.body.contains(&format!("Content-Type: {XLSX}")));
}

#[tokio::test]
async fn upload_can_convert_to_a_google_sheet() {
    let rig = Rig::new().await;
    rig.fake.push_exec(Ok(output(0, b"data", b"")));
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/r.xlsx", "name": "報表", "convert_to_google": true }),
        )
        .await;
    let v = ok(&c);
    assert_eq!(v["created"]["mime_type"], SHEET);
    assert_eq!(v["created"]["name"], "報表");
    let upload = &rig.drive_writes()[0];
    assert!(upload.body.contains(&format!("\"mimeType\":\"{SHEET}\"")));
    assert!(
        upload.body.contains(&format!("Content-Type: {XLSX}")),
        "media keeps its type"
    );
}

#[tokio::test]
async fn upload_conversion_of_unsupported_types_is_refused_before_reading() {
    let rig = Rig::new().await;
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/a.pdf", "convert_to_google": true }),
        )
        .await;
    err(&c, "cannot be converted");
    assert!(!c.started);
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn upload_with_file_id_replaces_the_content_in_place() {
    let rig = Rig::new().await;
    rig.fake.push_exec(Ok(output(0, b"new-bytes", b"")));
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/drive/x1/系統範本.xlsx", "file_id": "x1" }),
        )
        .await;
    let v = ok(&c);
    assert_eq!(v["updated"]["id"], "x1");
    let writes = rig.drive_writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, "PATCH");
    assert_eq!(writes[0].content_type.as_deref(), Some(XLSX));
    assert_eq!(
        rig.h.mock.file("x1").unwrap().content,
        format!("[{XLSX}]new-bytes")
    );
    assert_eq!(
        rig.entry("x1").await.unwrap().source,
        DriveFileSource::Picked,
        "source kept"
    );
}

#[tokio::test]
async fn upload_cannot_replace_google_files() {
    let rig = Rig::new().await;
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/a.xlsx", "file_id": "s1" }),
        )
        .await;
    err(&c, "Google file");
    assert!(!c.started, "workspace not read");
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn upload_replacing_an_unauthorized_file_never_reads_the_workspace() {
    let rig = Rig::new().await;
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/a.xlsx", "file_id": "secret" }),
        )
        .await;
    err(&c, "file not authorized");
    assert!(!c.started);
    assert!(rig.h.mock.drive_requests().is_empty());
    assert!(rig.h.mock.file("secret").unwrap().content == "private");
}

#[tokio::test]
async fn upload_into_an_unauthorized_or_non_folder_is_refused_before_reading() {
    let rig = Rig::new().await;
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/a.xlsx", "folder_id": "secret" }),
        )
        .await;
    err(&c, "file not authorized");
    assert!(!c.started);
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/a.xlsx", "folder_id": "x1" }),
        )
        .await;
    err(&c, "is not a folder");
    assert!(!c.started);
    assert!(rig.h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn upload_from_outside_the_workspace_is_refused() {
    let rig = Rig::new().await;
    for path in ["/etc/passwd", "/workspace/../etc/passwd", "a.xlsx"] {
        let c = rig
            .call("gdrive_upload_file", json!({ "path": path }))
            .await;
        assert!(c.out.is_error, "{path}");
        assert!(!c.started, "{path}: sandbox started");
    }
    // A symlink that resolves outside is caught inside the container.
    rig.fake
        .push_exec(Ok(output(EXIT_OUTSIDE, b"", b"/etc/hostname")));
    let c = rig
        .call("gdrive_upload_file", json!({ "path": "/workspace/x.xlsx" }))
        .await;
    err(&c, "resolves to /etc/hostname, which is outside /workspace");
    assert!(rig.drive_writes().is_empty(), "nothing uploaded");
}

#[tokio::test]
async fn missing_or_too_large_workspace_files_upload_nothing() {
    let rig = Rig::new().await;
    rig.fake.push_exec(Ok(output(EXIT_NOT_FOUND, b"", b"")));
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/none.xlsx", "folder_path": "2026-11/報表" }),
        )
        .await;
    err(&c, "does not exist");
    rig.fake
        .push_exec(Ok(output(EXIT_TOO_LARGE, b"", b"9999999")));
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/big.xlsx" }),
        )
        .await;
    err(&c, "too large");
    assert!(
        rig.h.mock.drive_requests().is_empty(),
        "no folder created and nothing uploaded"
    );
}

#[tokio::test]
async fn upload_creates_the_folder_path_after_reading_the_file() {
    let rig = Rig::new().await;
    rig.fake.push_exec(Ok(output(0, b"x", b"")));
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/o.xlsx", "folder_id": "dir-1", "folder_path": "2026-11" }),
        )
        .await;
    let v = ok(&c);
    assert_eq!(v["created_folders"].as_array().unwrap().len(), 1);
    assert_eq!(v["folder"]["name"], "2026-11");
}

#[tokio::test]
async fn replace_mode_rejects_placement_arguments() {
    let rig = Rig::new().await;
    let c = rig
        .call(
            "gdrive_upload_file",
            json!({ "path": "/workspace/a.xlsx", "file_id": "x1", "folder_id": "dir-1" }),
        )
        .await;
    err(&c, "replaced in place");
    assert!(!c.started);
}

// ------------------------------------------------------- binary guards

#[tokio::test]
async fn update_file_refuses_binary_targets() {
    let rig = Rig::new().await;
    let c = rig
        .call(
            "gdrive_update_file",
            json!({ "file_id": "x1", "content": "a,b\n1,2" }),
        )
        .await;
    err(&c, "upload_file");
    assert!(rig.drive_writes().is_empty());
    assert_eq!(
        rig.h.mock.file("x1").unwrap().content,
        BODY,
        "xlsx unchanged"
    );
    // Text files keep working.
    let c = rig
        .call(
            "gdrive_update_file",
            json!({ "file_id": "t1", "content": "new" }),
        )
        .await;
    assert!(!c.out.is_error, "{}", c.out.content);
}

#[tokio::test]
async fn read_file_points_binary_files_to_download_file() {
    let rig = Rig::new().await;
    rig.h.mock.add_file("bin-1", "a.xlsx", XLSX, "");
    rig.allow("bin-1", "a.xlsx", XLSX).await;
    let c = rig
        .call("gdrive_read_file", json!({ "file_id": "bin-1" }))
        .await;
    err(&c, "is binary");
    err(&c, "download_file");
    assert!(!c.started);
}

#[tokio::test]
async fn non_utf8_bytes_are_downloaded_unchanged() {
    let rig = Rig::new().await;
    rig.h.mock.add_file("bin-1", "a.xlsx", XLSX, "");
    rig.allow("bin-1", "a.xlsx", XLSX).await;
    let c = rig
        .call("gdrive_download_file", json!({ "file_id": "bin-1" }))
        .await;
    ok(&c);
    assert_eq!(
        rig.fake.execs()[0].request.stdin.as_deref(),
        Some(&[0x50u8, 0x4b, 0x03, 0x04, 0xff, 0xfe, 0x00, 0xc3, 0x28][..])
    );
}
