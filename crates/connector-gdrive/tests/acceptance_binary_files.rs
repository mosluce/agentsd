//! Blind acceptance tests for the `gdrive-binary-files` change: the
//! `gdrive_download_file` / `gdrive_upload_file` tools, the "傳輸限於
//! workspace" restriction, binary guards on read/update, and isolation
//! between agents and from credentials. Written from the spec delta only.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use agents_core::RunId;
use agents_core::testing_tool_sandbox::{FakeToolSandbox, RecordedExec, output};
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_core::workspace_file::{EXIT_IS_DIR, EXIT_NOT_FOUND, EXIT_OUTSIDE, EXIT_TOO_LARGE};
use agents_store::DriveFileSource;
use common::*;
use serde_json::{Value, json};

const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const PPTX: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation";
const GDOC: &str = "application/vnd.google-apps.document";
const GSHEET: &str = "application/vnd.google-apps.spreadsheet";
const GSLIDES: &str = "application/vnd.google-apps.presentation";

/// Bytes served by the mock for `bin-1` on `alt=media`.
const BIN1: [u8; 9] = [0x50, 0x4b, 0x03, 0x04, 0xff, 0xfe, 0x00, 0xc3, 0x28];

/// Workspace file content used for uploads. The mock keeps bodies as UTF-8
/// text, so this is "binary-ish" but valid UTF-8 (NUL, CR/LF, CJK, PK).
const UPLOAD: &str = "PK\u{3}\u{4}\u{0}xlsx-body\r\n訂貨單,數量\r\n\u{1}\u{7f}end";

struct Call {
    out: ToolOutput,
    started: bool,
    execs: Vec<RecordedExec>,
}

struct Rig {
    h: Harness,
    tools: Vec<Arc<dyn Tool>>,
}

impl Rig {
    async fn new() -> Self {
        let h = Harness::start().await;
        h.connect("agent-a", "code-a").await;
        h.connect("agent-b", "code-b").await;
        let tools = h.gdrive.tools();
        Self { h, tools }
    }

    async fn unconnected() -> Self {
        let h = Harness::start().await;
        let tools = h.gdrive.tools();
        Self { h, tools }
    }

    /// Call `tool` as `agent_id` with a fresh fake sandbox whose exec
    /// results are `scripted` (in order).
    async fn call(
        &self,
        agent_id: &str,
        tool: &str,
        input: Value,
        scripted: Vec<Scripted>,
    ) -> Call {
        let fake = FakeToolSandbox::new();
        for (code, stdout, stderr) in scripted {
            fake.push_exec(Ok(output(code, &stdout, &stderr)));
        }
        let spec = common::spec(agent_id);
        let lazy = LazySandbox::new(
            Arc::new(fake.clone()),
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
        let out = t.call(&ctx, input).await.expect("not fatal");
        Call {
            out,
            started: lazy.started(),
            execs: fake.execs(),
        }
    }

    async fn allow(&self, agent_id: &str, id: &str, name: &str, mime: &str) {
        self.h
            .store
            .add_drive_file(&agent(agent_id), id, name, mime, DriveFileSource::Picked)
            .await
            .unwrap();
    }

    /// A file in the mock Drive, picked by `agent_id`.
    async fn picked(&self, agent_id: &str, id: &str, name: &str, mime: &str, content: &str) {
        self.h.mock.add_file(id, name, mime, content);
        self.allow(agent_id, id, name, mime).await;
    }

    fn upload_requests(&self) -> Vec<Recorded> {
        self.h
            .mock
            .drive_requests()
            .into_iter()
            .filter(|r| r.path.contains("/upload/") || r.method == "PATCH")
            .collect()
    }

    fn media_requests(&self) -> Vec<Recorded> {
        self.h
            .mock
            .drive_requests()
            .into_iter()
            .filter(|r| r.query.contains("alt=media") || r.path.ends_with("/export"))
            .collect()
    }

    /// Every secret the platform holds for Google.
    fn secrets(&self) -> Vec<String> {
        let mut s = self.h.mock.all_secrets();
        s.push(CLIENT_SECRET.to_owned());
        s.push(refresh_for("code-a"));
        s.push(refresh_for("code-b"));
        s.push(LINK_KEY.to_owned());
        s
    }

    fn assert_no_secrets(&self, call: &Call) {
        for secret in self.secrets() {
            assert!(
                !call.out.content.contains(&secret),
                "tool result leaks a secret: {}",
                call.out.content
            );
            for e in &call.execs {
                let r = &e.request;
                for a in &r.argv {
                    assert!(!a.contains(&secret), "argv leaks a secret");
                }
                for (k, v) in &r.env {
                    assert!(
                        !k.contains(&secret) && !v.contains(&secret),
                        "env leaks a secret"
                    );
                }
                if let Some(stdin) = &r.stdin {
                    assert!(
                        !String::from_utf8_lossy(stdin).contains(&secret),
                        "stdin leaks a secret"
                    );
                }
                assert!(
                    !r.workdir.clone().unwrap_or_default().contains(&secret),
                    "workdir leaks a secret"
                );
            }
        }
    }
}

type Scripted = (i64, Vec<u8>, Vec<u8>);

fn ok(i: &str) -> Scripted {
    (0, i.as_bytes().to_vec(), vec![])
}

/// Path argument (`$1`) of a workspace exec: argv `["sh","-c",script,"sh",path,..]`.
fn exec_path(e: &RecordedExec) -> &str {
    let a = &e.request.argv;
    assert_eq!(a[0], "sh");
    assert_eq!(a[1], "-c");
    assert_eq!(a[3], "sh");
    &a[4]
}

/// The exec that writes bytes into the workspace (has stdin).
fn writes(c: &Call) -> Vec<&RecordedExec> {
    c.execs
        .iter()
        .filter(|e| e.request.stdin.is_some())
        .collect()
}

fn assert_refused_before_anything(rig: &Rig, c: &Call) {
    assert!(c.out.is_error, "expected an error: {}", c.out.content);
    assert!(!c.started, "sandbox must not be started: {}", c.out.content);
    assert!(c.execs.is_empty());
    assert!(
        rig.h.mock.drive_requests().is_empty(),
        "no Google request expected, got {:?}",
        rig.h.mock.drive_requests()
    );
}

fn bad_paths() -> Vec<&'static str> {
    vec![
        "/etc/passwd",
        "/workspace/../etc/passwd",
        "/workspace/a/../../etc/x",
        "relative/file.xlsx",
        "./out.xlsx",
        "workspace/out.xlsx",
        "/workspacex/a",
        "/tmp/a.xlsx",
        "/",
        "/workspace/a\n/etc/passwd",
        "/workspace/a\0b",
    ]
}

// ---------------------------------------------------------------- download

#[tokio::test]
async fn download_picked_xlsx_default_path_byte_for_byte() {
    let rig = Rig::new().await;
    // `bin-1` serves non-UTF-8 bytes.
    rig.picked("agent-a", "bin-1", "系統範本.xlsx", XLSX, "xxxxxxxxx")
        .await;
    rig.h.mock.clear_requests();
    let expected = "/workspace/drive/bin-1/系統範本.xlsx";
    let c = rig
        .call(
            "agent-a",
            "gdrive_download_file",
            json!({"file_id": "bin-1"}),
            vec![ok(expected)],
        )
        .await;
    assert!(!c.out.is_error, "{}", c.out.content);
    assert!(c.out.content.contains(expected), "{}", c.out.content);
    let w = writes(&c);
    assert_eq!(w.len(), 1, "exactly one write: {:?}", c.execs);
    assert_eq!(exec_path(w[0]), expected);
    assert_eq!(w[0].request.stdin.as_deref(), Some(&BIN1[..]));
    rig.assert_no_secrets(&c);
}

#[tokio::test]
async fn download_text_file_unchanged() {
    let rig = Rig::new().await;
    let body = "a,b\r\n1,2\n中文\t\u{0}";
    rig.picked("agent-a", "csv-1", "data.csv", "text/csv", body)
        .await;
    let c = rig
        .call(
            "agent-a",
            "gdrive_download_file",
            json!({"file_id": "csv-1"}),
            vec![ok("/workspace/drive/csv-1/data.csv")],
        )
        .await;
    assert!(!c.out.is_error, "{}", c.out.content);
    let w = writes(&c);
    assert_eq!(w.len(), 1);
    assert_eq!(exec_path(w[0]), "/workspace/drive/csv-1/data.csv");
    assert_eq!(w[0].request.stdin.as_deref(), Some(body.as_bytes()));
}

async fn download_google(native: &str, export: &str, ext: &str) {
    let rig = Rig::new().await;
    rig.picked("agent-a", "g-1", "預算", native, "cells").await;
    rig.h.mock.clear_requests();
    let path = format!("/workspace/drive/g-1/預算.{ext}");
    let c = rig
        .call(
            "agent-a",
            "gdrive_download_file",
            json!({"file_id": "g-1"}),
            vec![ok(&path)],
        )
        .await;
    assert!(!c.out.is_error, "{}", c.out.content);
    assert!(c.out.content.contains(&path), "{}", c.out.content);
    let w = writes(&c);
    assert_eq!(w.len(), 1);
    assert_eq!(exec_path(w[0]), path);
    // The mock's export endpoint answers `EXPORT[<mime>]:<content>`.
    assert_eq!(
        w[0].request.stdin.as_deref(),
        Some(format!("EXPORT[{export}]:cells").as_bytes())
    );
    let exports: Vec<_> = rig
        .h
        .mock
        .drive_requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/export"))
        .collect();
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].query_map()["mimeType"], export);
    rig.assert_no_secrets(&c);
}

#[tokio::test]
async fn download_google_sheet_exports_xlsx() {
    download_google(GSHEET, XLSX, "xlsx").await;
}

#[tokio::test]
async fn download_google_doc_exports_docx() {
    download_google(GDOC, DOCX, "docx").await;
}

#[tokio::test]
async fn download_google_slides_exports_pptx() {
    download_google(GSLIDES, PPTX, "pptx").await;
}

#[tokio::test]
async fn download_to_given_path_creates_parents() {
    let rig = Rig::new().await;
    rig.picked("agent-a", "x-1", "order.xlsx", XLSX, "OK").await;
    let p = "/workspace/templates/order.xlsx";
    let c = rig
        .call(
            "agent-a",
            "gdrive_download_file",
            json!({"file_id": "x-1", "path": p}),
            vec![ok(p)],
        )
        .await;
    assert!(!c.out.is_error, "{}", c.out.content);
    assert!(c.out.content.contains(p), "{}", c.out.content);
    let w = writes(&c);
    assert_eq!(w.len(), 1);
    assert_eq!(exec_path(w[0]), p);
    assert!(
        w[0].request.argv[2].contains("mkdir -p"),
        "write script creates parents"
    );
    assert_eq!(w[0].request.stdin.as_deref(), Some(&b"OK"[..]));
}

#[tokio::test]
async fn download_special_file_names_stay_in_default_dir() {
    for (i, name) in [
        "a/b.xlsx",
        ".hidden.xlsx",
        "..",
        ".",
        "../../etc/passwd",
        "x\ny",
    ]
    .into_iter()
    .enumerate()
    {
        let rig = Rig::new().await;
        let id = format!("s-{i}");
        rig.picked("agent-a", &id, name, XLSX, "z").await;
        let c = rig
            .call(
                "agent-a",
                "gdrive_download_file",
                json!({"file_id": id}),
                vec![],
            )
            .await;
        assert!(!c.out.is_error, "{name:?}: {}", c.out.content);
        let w = writes(&c);
        assert_eq!(w.len(), 1, "{name:?}");
        let p = exec_path(w[0]);
        let prefix = format!("/workspace/drive/{id}/");
        let rest = p
            .strip_prefix(&prefix)
            .unwrap_or_else(|| panic!("{name:?} -> {p}"));
        assert!(!rest.is_empty(), "{name:?} -> {p}");
        assert!(!rest.contains('/'), "{name:?} -> {p}");
        assert!(!rest.starts_with('.'), "{name:?} -> {p}");
        assert!(!rest.contains('\n') && !rest.contains('\0'), "{name:?}");
    }
}

#[tokio::test]
async fn download_too_large_writes_nothing() {
    let rig = Rig::new().await;
    rig.picked("agent-a", "big-1", "big.xlsx", XLSX, &"x".repeat(5000))
        .await;
    let c = rig
        .call(
            "agent-a",
            "gdrive_download_file",
            json!({"file_id": "big-1"}),
            vec![],
        )
        .await;
    assert!(c.out.is_error, "{}", c.out.content);
    let lc = c.out.content.to_lowercase();
    assert!(
        lc.contains("large") || lc.contains("limit") || lc.contains("size"),
        "{}",
        c.out.content
    );
    assert!(writes(&c).is_empty(), "nothing written: {:?}", c.execs);
}

#[tokio::test]
async fn download_folder_refused() {
    let rig = Rig::new().await;
    rig.h.mock.add_folder("fold-1", "訂單", None);
    rig.allow("agent-a", "fold-1", "訂單", FOLDER_MIME).await;
    rig.h.mock.clear_requests();
    let c = rig
        .call(
            "agent-a",
            "gdrive_download_file",
            json!({"file_id": "fold-1"}),
            vec![],
        )
        .await;
    assert!(c.out.is_error);
    assert!(
        c.out.content.to_lowercase().contains("folder"),
        "{}",
        c.out.content
    );
    assert!(writes(&c).is_empty());
    assert!(rig.media_requests().is_empty());
}

#[tokio::test]
async fn download_unauthorized_no_google_no_sandbox() {
    let rig = Rig::new().await;
    rig.h.mock.add_file("secret-1", "s.xlsx", XLSX, "private");
    rig.h.mock.clear_requests();
    let c = rig
        .call(
            "agent-a",
            "gdrive_download_file",
            json!({"file_id": "secret-1"}),
            vec![],
        )
        .await;
    assert_refused_before_anything(&rig, &c);
    assert!(
        c.out.content.contains("Google"),
        "points to console: {}",
        c.out.content
    );
}

#[tokio::test]
async fn download_other_agents_file_refused() {
    let rig = Rig::new().await;
    rig.picked("agent-b", "b-1", "b.xlsx", XLSX, "b-private")
        .await;
    rig.h.mock.clear_requests();
    let c = rig
        .call(
            "agent-a",
            "gdrive_download_file",
            json!({"file_id": "b-1"}),
            vec![],
        )
        .await;
    assert_refused_before_anything(&rig, &c);
    assert!(!c.out.content.contains("b-private"));
}

#[tokio::test]
async fn download_bad_paths_refused_before_anything() {
    let rig = Rig::new().await;
    rig.picked("agent-a", "x-1", "x.xlsx", XLSX, "data").await;
    for p in bad_paths() {
        rig.h.mock.clear_requests();
        let c = rig
            .call(
                "agent-a",
                "gdrive_download_file",
                json!({"file_id": "x-1", "path": p}),
                vec![],
            )
            .await;
        assert!(c.out.is_error, "{p:?}: {}", c.out.content);
        assert!(!c.started, "{p:?}: sandbox started");
        assert!(c.execs.is_empty(), "{p:?}");
        assert!(
            rig.media_requests().is_empty(),
            "{p:?}: downloaded from Google"
        );
        assert!(
            rig.h.mock.drive_requests().is_empty(),
            "{p:?}: Google request"
        );
    }
}

#[tokio::test]
async fn download_path_resolving_outside_reports_error() {
    let rig = Rig::new().await;
    rig.picked("agent-a", "x-1", "x.xlsx", XLSX, "data").await;
    let c = rig
        .call(
            "agent-a",
            "gdrive_download_file",
            json!({"file_id": "x-1", "path": "/workspace/link/x.xlsx"}),
            vec![(EXIT_OUTSIDE, vec![], b"/etc/x.xlsx".to_vec())],
        )
        .await;
    assert!(c.out.is_error, "{}", c.out.content);
    assert!(c.out.content.contains("/workspace"), "{}", c.out.content);
}

#[tokio::test]
async fn download_not_connected_asks_for_authorization() {
    let rig = Rig::unconnected().await;
    rig.allow("agent-a", "x-1", "x.xlsx", XLSX).await;
    let c = rig
        .call(
            "agent-a",
            "gdrive_download_file",
            json!({"file_id": "x-1"}),
            vec![],
        )
        .await;
    assert!(c.out.is_error);
    assert!(c.out.content.contains("Google"), "{}", c.out.content);
    assert!(!c.started);
    assert!(rig.h.mock.drive_requests().is_empty());
}

// ------------------------------------------------------------------ upload

#[tokio::test]
async fn upload_xlsx_into_folder_unchanged_and_allow_listed() {
    let rig = Rig::new().await;
    rig.h.mock.add_folder("fold-1", "訂單", None);
    rig.allow("agent-a", "fold-1", "訂單", FOLDER_MIME).await;
    rig.h.mock.clear_requests();
    let path = "/workspace/out/訂貨單匯入.xlsx";
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": path, "folder_id": "fold-1"}),
            vec![(0, UPLOAD.as_bytes().to_vec(), vec![])],
        )
        .await;
    assert!(!c.out.is_error, "{}", c.out.content);
    // The workspace file was read (no write) at the given path.
    assert_eq!(c.execs.len(), 1, "{:?}", c.execs);
    assert_eq!(exec_path(&c.execs[0]), path);
    assert!(writes(&c).is_empty());
    let ids = rig.h.mock.children_named(Some("fold-1"), "訂貨單匯入.xlsx");
    assert_eq!(ids.len(), 1, "created in the folder");
    let f = rig.h.mock.file(&ids[0]).unwrap();
    assert_eq!(f.mime, XLSX);
    assert_eq!(f.content, UPLOAD, "byte for byte");
    let entry = rig
        .h
        .store
        .drive_file(&agent("agent-a"), &ids[0])
        .await
        .unwrap()
        .expect("allow-listed");
    assert_eq!(entry.source, DriveFileSource::Created);
    // Not added to another agent.
    assert!(
        rig.h
            .store
            .drive_file(&agent("agent-b"), &ids[0])
            .await
            .unwrap()
            .is_none()
    );
    rig.assert_no_secrets(&c);
}

#[tokio::test]
async fn upload_default_root_with_folder_path_and_name() {
    let rig = Rig::new().await;
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": "/workspace/r.csv", "name": "報表.csv", "folder_path": "2026-11/reports"}),
            vec![ok("a,b\n1,2\n")],
        )
        .await;
    assert!(!c.out.is_error, "{}", c.out.content);
    let y = rig.h.mock.children_named(None, "2026-11");
    assert_eq!(y.len(), 1);
    let r = rig.h.mock.children_named(Some(&y[0]), "reports");
    assert_eq!(r.len(), 1);
    let ids = rig.h.mock.children_named(Some(&r[0]), "報表.csv");
    assert_eq!(ids.len(), 1);
    assert_eq!(rig.h.mock.file(&ids[0]).unwrap().content, "a,b\n1,2\n");
}

#[tokio::test]
async fn upload_without_folder_goes_to_root() {
    let rig = Rig::new().await;
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": "/workspace/out/a.xlsx"}),
            vec![ok("bytes")],
        )
        .await;
    assert!(!c.out.is_error, "{}", c.out.content);
    let ids = rig.h.mock.children_named(None, "a.xlsx");
    assert_eq!(ids.len(), 1);
}

#[tokio::test]
async fn upload_convert_to_google_sheet() {
    let rig = Rig::new().await;
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": "/workspace/out/b.xlsx", "convert_to_google": true}),
            vec![ok(UPLOAD)],
        )
        .await;
    assert!(!c.out.is_error, "{}", c.out.content);
    let created: Vec<_> = rig
        .h
        .mock
        .state()
        .files
        .iter()
        .filter(|(id, _)| id.starts_with("created-"))
        .map(|(_, f)| f.clone())
        .collect();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].mime, GSHEET);
}

#[tokio::test]
async fn upload_replace_keeps_id_and_content() {
    let rig = Rig::new().await;
    rig.picked("agent-a", "x-1", "order.xlsx", XLSX, "OLD")
        .await;
    rig.h.mock.clear_requests();
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": "/workspace/out/new.xlsx", "file_id": "x-1"}),
            vec![ok(UPLOAD)],
        )
        .await;
    assert!(!c.out.is_error, "{}", c.out.content);
    assert!(c.out.content.contains("x-1"), "{}", c.out.content);
    let f = rig.h.mock.file("x-1").unwrap();
    assert!(f.content.contains(UPLOAD), "{:?}", f.content);
    assert!(!f.content.contains("OLD"));
    // No new file was created.
    assert!(
        !rig.h
            .mock
            .state()
            .files
            .keys()
            .any(|k| k.starts_with("created-")),
        "replace must not create a file"
    );
    rig.assert_no_secrets(&c);
}

#[tokio::test]
async fn upload_replace_google_native_refused() {
    for native in [GSHEET, GDOC, GSLIDES] {
        let rig = Rig::new().await;
        rig.picked("agent-a", "g-1", "預算", native, "cells").await;
        rig.h.mock.clear_requests();
        let c = rig
            .call(
                "agent-a",
                "gdrive_upload_file",
                json!({"path": "/workspace/out/b.xlsx", "file_id": "g-1"}),
                vec![ok(UPLOAD)],
            )
            .await;
        assert!(c.out.is_error, "{native}: {}", c.out.content);
        assert!(rig.upload_requests().is_empty(), "{native}: uploaded");
        assert_eq!(rig.h.mock.file("g-1").unwrap().content, "cells");
    }
}

#[tokio::test]
async fn upload_replace_folder_refused() {
    let rig = Rig::new().await;
    rig.h.mock.add_folder("fold-1", "訂單", None);
    rig.allow("agent-a", "fold-1", "訂單", FOLDER_MIME).await;
    rig.h.mock.clear_requests();
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": "/workspace/out/b.xlsx", "file_id": "fold-1"}),
            vec![ok(UPLOAD)],
        )
        .await;
    assert!(c.out.is_error, "{}", c.out.content);
    assert!(rig.upload_requests().is_empty());
}

#[tokio::test]
async fn upload_replace_unauthorized_reads_nothing() {
    let rig = Rig::new().await;
    rig.h.mock.add_file("secret-1", "s.xlsx", XLSX, "private");
    rig.h.mock.clear_requests();
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": "/workspace/out/b.xlsx", "file_id": "secret-1"}),
            vec![ok(UPLOAD)],
        )
        .await;
    assert_refused_before_anything(&rig, &c);
    assert_eq!(rig.h.mock.file("secret-1").unwrap().content, "private");
}

#[tokio::test]
async fn upload_other_agents_file_or_folder_refused() {
    let rig = Rig::new().await;
    rig.picked("agent-b", "b-1", "b.xlsx", XLSX, "b-private")
        .await;
    rig.h.mock.add_folder("bfold", "B", None);
    rig.allow("agent-b", "bfold", "B", FOLDER_MIME).await;
    for input in [
        json!({"path": "/workspace/out/b.xlsx", "file_id": "b-1"}),
        json!({"path": "/workspace/out/b.xlsx", "folder_id": "bfold"}),
    ] {
        rig.h.mock.clear_requests();
        let c = rig
            .call(
                "agent-a",
                "gdrive_upload_file",
                input.clone(),
                vec![ok(UPLOAD)],
            )
            .await;
        assert_refused_before_anything(&rig, &c);
    }
    assert_eq!(rig.h.mock.file("b-1").unwrap().content, "b-private");
    assert!(
        rig.h
            .mock
            .children_named(Some("bfold"), "b.xlsx")
            .is_empty()
    );
}

#[tokio::test]
async fn upload_unauthorized_folder_reads_nothing() {
    let rig = Rig::new().await;
    rig.h.mock.add_folder("fold-x", "X", None);
    rig.h.mock.clear_requests();
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": "/workspace/out/b.xlsx", "folder_id": "fold-x"}),
            vec![ok(UPLOAD)],
        )
        .await;
    assert_refused_before_anything(&rig, &c);
}

#[tokio::test]
async fn upload_bad_paths_refused_before_anything() {
    let rig = Rig::new().await;
    for p in bad_paths() {
        rig.h.mock.clear_requests();
        let c = rig
            .call(
                "agent-a",
                "gdrive_upload_file",
                json!({"path": p}),
                vec![ok(UPLOAD)],
            )
            .await;
        assert!(c.out.is_error, "{p:?}: {}", c.out.content);
        assert!(!c.started, "{p:?}: sandbox started");
        assert!(c.execs.is_empty(), "{p:?}");
        assert!(rig.h.mock.drive_requests().is_empty(), "{p:?}");
    }
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": "/workspace/../etc/passwd"}),
            vec![],
        )
        .await;
    assert!(c.out.content.contains("/workspace"), "{}", c.out.content);
}

#[tokio::test]
async fn upload_symlink_outside_uploads_nothing() {
    let rig = Rig::new().await;
    rig.h.mock.clear_requests();
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": "/workspace/x.xlsx"}),
            vec![(EXIT_OUTSIDE, vec![], b"/etc/hostname".to_vec())],
        )
        .await;
    assert!(c.out.is_error, "{}", c.out.content);
    assert!(c.out.content.contains("/workspace"), "{}", c.out.content);
    assert!(rig.upload_requests().is_empty());
    assert!(rig.h.mock.children_named(None, "x.xlsx").is_empty());
}

#[tokio::test]
async fn upload_missing_dir_or_too_large_uploads_nothing() {
    let rig = Rig::new().await;
    let cases: Vec<(&str, Vec<Scripted>)> = vec![
        ("missing", vec![(EXIT_NOT_FOUND, vec![], vec![])]),
        ("dir", vec![(EXIT_IS_DIR, vec![], vec![])]),
        ("large", vec![(EXIT_TOO_LARGE, vec![], b"999999".to_vec())]),
        // The file grew past the limit after the size check.
        ("grown", vec![(0, vec![b'x'; 5000], vec![])]),
    ];
    for (what, scripted) in cases {
        rig.h.mock.clear_requests();
        let c = rig
            .call(
                "agent-a",
                "gdrive_upload_file",
                json!({"path": "/workspace/out/y.xlsx"}),
                scripted,
            )
            .await;
        assert!(c.out.is_error, "{what}: {}", c.out.content);
        assert!(rig.upload_requests().is_empty(), "{what}: uploaded");
    }
    assert!(rig.h.mock.children_named(None, "y.xlsx").is_empty());
}

#[tokio::test]
async fn upload_not_connected_asks_for_authorization() {
    let rig = Rig::unconnected().await;
    let c = rig
        .call(
            "agent-a",
            "gdrive_upload_file",
            json!({"path": "/workspace/a.xlsx"}),
            vec![ok(UPLOAD)],
        )
        .await;
    assert!(c.out.is_error);
    assert!(c.out.content.contains("Google"), "{}", c.out.content);
    assert!(rig.upload_requests().is_empty());
}

// ----------------------------------------------------- read / update guards

#[tokio::test]
async fn read_binary_file_points_to_download() {
    let rig = Rig::new().await;
    rig.picked("agent-a", "bin-1", "系統範本.xlsx", XLSX, "xxxxxxxxx")
        .await;
    let c = rig
        .call(
            "agent-a",
            "gdrive_read_file",
            json!({"file_id": "bin-1"}),
            vec![],
        )
        .await;
    assert!(c.out.is_error, "{}", c.out.content);
    assert!(c.out.content.contains("download_file"), "{}", c.out.content);
    assert!(!c.started);
}

#[tokio::test]
async fn update_xlsx_refused_nothing_written() {
    let rig = Rig::new().await;
    rig.picked("agent-a", "x-1", "order.xlsx", XLSX, "ORIGINAL")
        .await;
    rig.h.mock.clear_requests();
    let c = rig
        .call(
            "agent-a",
            "gdrive_update_file",
            json!({"file_id": "x-1", "content": "a,b\n1,2\n"}),
            vec![],
        )
        .await;
    assert!(c.out.is_error, "{}", c.out.content);
    assert!(c.out.content.contains("upload"), "{}", c.out.content);
    assert_eq!(rig.h.mock.file("x-1").unwrap().content, "ORIGINAL");
    assert!(rig.upload_requests().is_empty());
}

#[tokio::test]
async fn update_other_binaries_refused() {
    for mime in [
        "application/pdf",
        "image/png",
        DOCX,
        PPTX,
        "application/zip",
    ] {
        let rig = Rig::new().await;
        rig.picked("agent-a", "f-1", "f", mime, "ORIGINAL").await;
        rig.h.mock.clear_requests();
        let c = rig
            .call(
                "agent-a",
                "gdrive_update_file",
                json!({"file_id": "f-1", "content": "text"}),
                vec![],
            )
            .await;
        assert!(c.out.is_error, "{mime}: {}", c.out.content);
        assert_eq!(rig.h.mock.file("f-1").unwrap().content, "ORIGINAL");
        assert!(rig.upload_requests().is_empty(), "{mime}");
    }
}

#[tokio::test]
async fn update_text_like_files_still_work() {
    for mime in [
        "text/plain",
        "text/csv",
        "application/json",
        "application/xml",
        GDOC,
        GSHEET,
    ] {
        let rig = Rig::new().await;
        rig.picked("agent-a", "t-1", "notes.txt", mime, "old").await;
        let c = rig
            .call(
                "agent-a",
                "gdrive_update_file",
                json!({"file_id": "t-1", "content": "new content"}),
                vec![],
            )
            .await;
        assert!(!c.out.is_error, "{mime}: {}", c.out.content);
        let f = rig.h.mock.file("t-1").unwrap();
        assert!(f.content.contains("new content"), "{mime}: {:?}", f.content);
        assert!(!c.started);
    }
}

// ------------------------------------------------------------- definitions

#[tokio::test]
async fn transfer_tools_are_defined() {
    let rig = Rig::unconnected().await;
    let names: Vec<_> = rig.tools.iter().map(|t| t.name().to_owned()).collect();
    assert!(names.contains(&"gdrive_download_file".to_owned()));
    assert!(names.contains(&"gdrive_upload_file".to_owned()));
    for t in &rig.tools {
        let d = t.definition();
        if t.name() == "gdrive_download_file" {
            assert_eq!(d["input_schema"]["required"], json!(["file_id"]));
        }
        if t.name() == "gdrive_upload_file" {
            assert_eq!(d["input_schema"]["required"], json!(["path"]));
        }
    }
}
