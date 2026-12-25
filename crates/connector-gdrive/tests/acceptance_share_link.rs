//! Blind acceptance tests for gdrive-share-link, written from the spec delta
//! (google-drive-connector: 「Agent 建立的檔案預設公開」, 「預設公開設定」,
//! 「公開與取消公開檔案」, 「共用失敗不影響建立檔案」, 「建檔結果附連結與共用狀態」,
//! 「可存取清單顯示共用狀態」) and design D1 (permissions endpoints) / D3
//! (result fields).

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use agents_connector_gdrive::{
    LinkSharing, SharingFailure, UploadTarget, UploadedFile, drive_link,
};
use agents_core::RunId;
use agents_core::connector::ToolError;
use agents_core::testing_tool_sandbox::{FakeToolSandbox, output};
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_store::DriveFileSource;
use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

const PNG: &str = "image/png";
const TXT: &str = "text/plain";
const ORG_POLICY_MSG: &str =
    "The user's Drive sharing policy does not allow sharing this file outside the domain.";

struct Rig {
    h: Harness,
    tools: Vec<Arc<dyn Tool>>,
}

impl Rig {
    /// agent-a connected, default link sharing untouched (on).
    async fn new() -> Self {
        let h = Harness::start().await;
        h.connect("agent-a", "code-a").await;
        h.mock.clear_requests();
        let tools = h.gdrive.tools();
        Self { h, tools }
    }

    async fn set_default(&self, enabled: bool) {
        assert!(
            self.h
                .store
                .test_tenant_store()
                .set_drive_link_sharing_default(key_of("agent-a"), enabled)
                .await
                .unwrap()
        );
    }

    /// Calls `tool` as agent-a; `reads` scripts the sandbox's exec results
    /// (workspace file contents read by upload_file).
    async fn call(&self, tool: &str, input: Value, reads: &[&str]) -> ToolOutput {
        let fake = FakeToolSandbox::new();
        for r in reads {
            fake.push_exec(Ok(output(0, r.as_bytes(), b"")));
        }
        let spec = common::spec("agent-a");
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
            .unwrap_or_else(|| panic!("tool {tool} exists"));
        t.call(&ctx, input).await.expect("not fatal")
    }

    async fn create(&self, name: &str, extra: Value) -> (String, Value) {
        let mut input = json!({"name": name, "content": "hello"});
        if let Value::Object(m) = extra {
            input.as_object_mut().unwrap().extend(m);
        }
        let out = self.call("gdrive_create_file", input, &[]).await;
        assert!(!out.is_error, "create failed: {}", out.content);
        let v: Value = serde_json::from_str(&out.content).expect("JSON result");
        let created = v["created"].clone();
        let id = created["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no created.id in {}", out.content))
            .to_owned();
        (id, created)
    }

    async fn entry(&self, id: &str) -> agents_store::DriveFile {
        self.h
            .store
            .drive_file(&agent("agent-a"), id)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{id} is in the allow-list"))
    }

    fn perm_requests(&self) -> Vec<Recorded> {
        self.h.mock.permission_requests()
    }

    fn share_requests_for(&self, id: &str) -> Vec<Recorded> {
        self.perm_requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path.contains(&format!("/files/{id}/permissions")))
            .collect()
    }

    async fn upload_prepared(&self, folder_path: Option<&str>) -> UploadedFile {
        let c = self.h.gdrive.connector();
        let prepared = c
            .ensure_upload_ready(
                &spec("agent-a"),
                UploadTarget {
                    name: "cat.png".into(),
                    mime_type: PNG.into(),
                    folder_id: None,
                    folder_path: folder_path.map(Into::into),
                },
            )
            .await
            .expect("ready");
        c.upload_prepared(prepared, b"png-bytes".to_vec())
            .await
            .expect("uploaded")
    }
}

/// The share request sent for a file: exactly D1's endpoint and body.
fn assert_share_request(r: &Recorded, id: &str) {
    assert_eq!(r.method, "POST");
    assert!(
        r.path
            .ends_with(&format!("/drive/v3/files/{id}/permissions")),
        "path {}",
        r.path
    );
    assert_eq!(
        r.query_map().get("supportsAllDrives").map(String::as_str),
        Some("true"),
        "query {}",
        r.query
    );
    let body: Value = serde_json::from_str(&r.body).expect("JSON permission body");
    assert_eq!(
        body,
        json!({"type": "anyone", "role": "reader", "allowFileDiscovery": false}),
        "permission body must be exactly anyone/reader/not discoverable"
    );
}

fn assert_shared_result(v: &Value, id: &str) {
    assert_eq!(v["id"], id, "{v}");
    assert_eq!(v["link"], drive_link(id), "{v}");
    assert_eq!(
        v["link"],
        format!("https://drive.google.com/file/d/{id}/view")
    );
    assert_eq!(v["sharing"], "anyone_with_link", "{v}");
    assert!(v.get("sharing_note").is_none(), "no note when shared: {v}");
    assert!(v["name"].is_string() && v["mime_type"].is_string(), "{v}");
}

fn assert_private_result(v: &Value, id: &str) -> String {
    assert_eq!(v["id"], id, "{v}");
    assert_eq!(v["link"], drive_link(id), "{v}");
    assert_eq!(v["sharing"], "private", "{v}");
    v["sharing_note"]
        .as_str()
        .unwrap_or_else(|| panic!("private result has a sharing_note: {v}"))
        .to_owned()
}

fn mentions_org_policy(note: &str) -> bool {
    let n = note.to_lowercase();
    (n.contains("polic") || n.contains("organization") || n.contains("organisation"))
        && n.contains("admin")
}

// ---------------------------------------------------------------------------
// 預設公開設定
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_is_on_for_existing_agents() {
    let rig = Rig::new().await;
    assert_eq!(
        rig.h
            .store
            .test_tenant_store()
            .drive_link_sharing_default(key_of("agent-a"))
            .await
            .unwrap(),
        Some(true)
    );
}

#[tokio::test]
async fn turning_default_off_keeps_shared_files_shared() {
    let rig = Rig::new().await;
    let (id, _) = rig.create("a.txt", json!({})).await;
    assert!(rig.h.mock.link_shared(&id));
    rig.h.mock.clear_requests();
    rig.set_default(false).await;
    assert!(rig.perm_requests().is_empty(), "no Google change");
    assert!(rig.h.mock.link_shared(&id));
    assert!(rig.entry(&id).await.link_shared);
    // Later files stay private.
    let (id2, created) = rig.create("b.txt", json!({})).await;
    assert_private_result(&created, &id2);
    assert!(!rig.h.mock.link_shared(&id2));
}

// ---------------------------------------------------------------------------
// Agent 建立的檔案預設公開 + 建檔結果附連結與共用狀態
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_file_is_shared_by_link_with_exact_permission() {
    let rig = Rig::new().await;
    let (id, created) = rig.create("報告.txt", json!({})).await;
    assert_shared_result(&created, &id);
    let shares = rig.share_requests_for(&id);
    assert_eq!(shares.len(), 1, "{:?}", rig.perm_requests());
    assert_share_request(&shares[0], &id);
    assert!(rig.h.mock.link_shared(&id));
    let e = rig.entry(&id).await;
    assert_eq!(e.source, DriveFileSource::Created);
    assert!(e.link_shared, "recorded as link shared");
}

#[tokio::test]
async fn create_file_never_shares_created_folders() {
    let rig = Rig::new().await;
    let (id, created) = rig
        .create("r.txt", json!({"folder_path": "2026-11/報表"}))
        .await;
    assert_shared_result(&created, &id);
    let month = rig.h.mock.children_named(None, "2026-11");
    assert_eq!(month.len(), 1);
    let report = rig.h.mock.children_named(Some(&month[0]), "報表");
    assert_eq!(report.len(), 1);
    for f in [&month[0], &report[0]] {
        assert!(rig.h.mock.permissions(f).is_empty(), "folder {f} private");
        assert!(!rig.entry(f).await.link_shared);
    }
    let perms = rig.perm_requests();
    assert_eq!(perms.len(), 1, "only the file is shared: {perms:?}");
    assert_share_request(&perms[0], &id);
}

#[tokio::test]
async fn create_file_with_default_off_stays_private() {
    let rig = Rig::new().await;
    rig.set_default(false).await;
    let (id, created) = rig.create("a.txt", json!({})).await;
    let note = assert_private_result(&created, &id);
    assert!(!note.is_empty());
    assert!(rig.perm_requests().is_empty(), "no permission request");
    assert!(!rig.entry(&id).await.link_shared);
}

#[tokio::test]
async fn upload_new_file_shared_and_two_sub_folders_private() {
    let rig = Rig::new().await;
    let out = rig
        .call(
            "gdrive_upload_file",
            json!({"path": "/workspace/out/a.png", "folder_path": "x/y"}),
            &["png-bytes"],
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    let x = rig.h.mock.children_named(None, "x");
    assert_eq!(x.len(), 1);
    let y = rig.h.mock.children_named(Some(&x[0]), "y");
    assert_eq!(y.len(), 1);
    let ids = rig.h.mock.children_named(Some(&y[0]), "a.png");
    assert_eq!(ids.len(), 1);
    let id = &ids[0];
    assert_shared_result(&v["created"], id);
    let perms = rig.perm_requests();
    assert_eq!(perms.len(), 1, "{perms:?}");
    assert_share_request(&perms[0], id);
    for f in [&x[0], &y[0]] {
        assert!(rig.h.mock.permissions(f).is_empty(), "folder {f} private");
        assert!(!rig.entry(f).await.link_shared);
    }
    assert!(rig.entry(id).await.link_shared);
}

#[tokio::test]
async fn upload_replace_of_unshared_file_keeps_it_private() {
    let rig = Rig::new().await;
    let (id, _) = rig.create("a.txt", json!({})).await;
    // The agent unshared it earlier.
    let f = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, false)
        .await
        .expect("unshare");
    assert_eq!(f.sharing, LinkSharing::Private { reason: None });
    rig.h.mock.clear_requests();

    let out = rig
        .call(
            "gdrive_upload_file",
            json!({"path": "/workspace/a.txt", "file_id": id}),
            &["new content"],
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(rig.perm_requests().is_empty(), "replace never shares");
    assert!(!rig.h.mock.link_shared(&id));
    assert!(!rig.entry(&id).await.link_shared);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_private_result(&v["updated"], &id);
}

#[tokio::test]
async fn upload_replace_of_shared_file_keeps_it_shared_without_request() {
    let rig = Rig::new().await;
    let (id, _) = rig.create("a.txt", json!({})).await;
    rig.h.mock.clear_requests();
    let out = rig
        .call(
            "gdrive_upload_file",
            json!({"path": "/workspace/a.txt", "file_id": id}),
            &["v2"],
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(rig.perm_requests().is_empty());
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_shared_result(&v["updated"], &id);
}

#[tokio::test]
async fn update_file_does_not_touch_sharing() {
    let rig = Rig::new().await;
    rig.set_default(false).await;
    let (id, _) = rig.create("a.txt", json!({})).await;
    rig.set_default(true).await;
    rig.h.mock.clear_requests();
    let out = rig
        .call(
            "gdrive_update_file",
            json!({"file_id": id, "content": "v2"}),
            &[],
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(rig.perm_requests().is_empty(), "update never shares");
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_private_result(&v["updated"], &id);
    assert!(!rig.entry(&id).await.link_shared);
}

#[tokio::test]
async fn upload_prepared_is_shared_and_images_folder_is_not() {
    let rig = Rig::new().await;
    let f = rig.upload_prepared(Some("images")).await;
    assert_eq!(f.sharing, LinkSharing::AnyoneWithLink);
    assert!(f.sharing.is_shared());
    assert_eq!(f.web_view_link, drive_link(&f.id));
    let perms = rig.perm_requests();
    assert_eq!(perms.len(), 1, "{perms:?}");
    assert_share_request(&perms[0], &f.id);
    let (folder, _) = f.folder.clone().expect("in images folder");
    assert!(rig.h.mock.permissions(&folder).is_empty());
    assert!(rig.entry(&f.id).await.link_shared);
    assert!(!rig.entry(&folder).await.link_shared);
}

#[tokio::test]
async fn upload_prepared_with_default_off_is_private() {
    let rig = Rig::new().await;
    rig.set_default(false).await;
    let f = rig.upload_prepared(None).await;
    assert_eq!(f.sharing, LinkSharing::Private { reason: None });
    assert!(rig.perm_requests().is_empty());
    assert!(!rig.entry(&f.id).await.link_shared);
}

// ---------------------------------------------------------------------------
// 共用失敗不影響建立檔案
// ---------------------------------------------------------------------------

#[tokio::test]
async fn org_policy_403_keeps_created_file_and_says_why() {
    let rig = Rig::new().await;
    rig.h.mock.set_share_failure(
        StatusCode::FORBIDDEN,
        "publishOutNotPermitted",
        ORG_POLICY_MSG,
    );
    let out = rig
        .call(
            "gdrive_create_file",
            json!({"name": "a.txt", "content": "x"}),
            &[],
        )
        .await;
    assert!(!out.is_error, "creating still succeeds: {}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    let id = v["created"]["id"].as_str().unwrap().to_owned();
    assert!(rig.h.mock.file(&id).is_some(), "file kept in Drive");
    let e = rig.entry(&id).await;
    assert_eq!(e.source, DriveFileSource::Created);
    assert!(!e.link_shared);
    let note = assert_private_result(&v["created"], &id);
    assert!(
        mentions_org_policy(&note),
        "note explains the org sharing policy and the Workspace admin: {note}"
    );
    // Not worded as a missing tool / connection problem.
    let lower = out.content.to_lowercase();
    assert!(!lower.contains("not connected") && !lower.contains("no tool"));
}

#[tokio::test]
async fn org_policy_403_on_upload_prepared_is_private_org_policy() {
    let rig = Rig::new().await;
    rig.h.mock.set_share_failure(
        StatusCode::FORBIDDEN,
        "publishOutNotPermitted",
        ORG_POLICY_MSG,
    );
    let f = rig.upload_prepared(None).await;
    assert_eq!(
        f.sharing,
        LinkSharing::Private {
            reason: Some(SharingFailure::OrgPolicy)
        }
    );
    assert!(rig.entry(&f.id).await.source == DriveFileSource::Created);
    assert!(!rig.entry(&f.id).await.link_shared);
    let note = f.sharing.note().expect("note when private");
    assert!(mentions_org_policy(note), "{note}");
}

#[tokio::test]
async fn other_share_failure_keeps_file_with_other_reason() {
    let rig = Rig::new().await;
    rig.h.mock.set_share_failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "backendError",
        "Backend Error",
    );
    let f = rig.upload_prepared(None).await;
    assert_eq!(
        f.sharing,
        LinkSharing::Private {
            reason: Some(SharingFailure::Other)
        }
    );
    assert!(rig.h.mock.file(&f.id).is_some());
    assert!(!rig.entry(&f.id).await.link_shared);
    let note = f.sharing.note().expect("note");
    assert_ne!(
        Some(note),
        LinkSharing::Private {
            reason: Some(SharingFailure::OrgPolicy)
        }
        .note(),
        "other failures are not worded as org policy"
    );
}

// ---------------------------------------------------------------------------
// 公開與取消公開檔案
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unshare_deletes_only_anyone_with_link_and_keeps_email_permission() {
    let rig = Rig::new().await;
    let (id, _) = rig.create("a.png", json!({"mime_type": PNG})).await;
    let email = json!({"id": "perm-email-1", "type": "user", "role": "writer",
                       "emailAddress": "boss@example.com"});
    rig.h.mock.add_permission(&id, email.clone());
    rig.h.mock.clear_requests();

    let f = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, false)
        .await
        .expect("unshare ok");
    assert_eq!(f.sharing, LinkSharing::Private { reason: None });
    assert_eq!(f.id, id);
    assert_eq!(f.link, drive_link(&id));
    let perms = rig.perm_requests();
    assert_eq!(perms.len(), 1, "{perms:?}");
    assert_eq!(perms[0].method, "DELETE");
    assert!(
        perms[0]
            .path
            .ends_with(&format!("/drive/v3/files/{id}/permissions/anyoneWithLink")),
        "{}",
        perms[0].path
    );
    assert_eq!(
        perms[0]
            .query_map()
            .get("supportsAllDrives")
            .map(String::as_str),
        Some("true")
    );
    assert!(!rig.h.mock.link_shared(&id));
    assert_eq!(rig.h.mock.permissions(&id), vec![email], "email kept");
    assert!(!rig.entry(&id).await.link_shared);
    // Result JSON.
    let v = f.to_json();
    assert_private_result(&v, &id);
}

#[tokio::test]
async fn unshare_404_counts_as_private() {
    let rig = Rig::new().await;
    rig.set_default(false).await;
    let (id, _) = rig.create("a.txt", json!({})).await;
    assert!(rig.h.mock.permissions(&id).is_empty());
    let f = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, false)
        .await
        .expect("404 is ok");
    assert_eq!(f.sharing, LinkSharing::Private { reason: None });
    assert!(!rig.entry(&id).await.link_shared);
}

#[tokio::test]
async fn unshare_failure_is_an_error_that_says_it_may_still_be_shared() {
    let rig = Rig::new().await;
    let (id, _) = rig.create("a.txt", json!({})).await;
    rig.h.mock.set_unshare_failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "backendError",
        "Backend Error",
    );
    let err = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, false)
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("still be shared"),
        "{err:?}"
    );
    assert!(rig.entry(&id).await.link_shared, "record unchanged");
}

#[tokio::test]
async fn share_works_regardless_of_default() {
    let rig = Rig::new().await;
    rig.set_default(false).await;
    let (id, _) = rig.create("a.txt", json!({})).await;
    rig.h.mock.clear_requests();
    let f = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, true)
        .await
        .expect("share");
    assert_eq!(f.sharing, LinkSharing::AnyoneWithLink);
    let perms = rig.perm_requests();
    assert_eq!(perms.len(), 1, "{perms:?}");
    assert_share_request(&perms[0], &id);
    assert!(rig.entry(&id).await.link_shared);
    assert_shared_result(&f.to_json(), &id);
}

#[tokio::test]
async fn share_org_policy_failure_returns_private_and_keeps_record() {
    let rig = Rig::new().await;
    rig.set_default(false).await;
    let (id, _) = rig.create("a.txt", json!({})).await;
    rig.h.mock.set_share_failure(
        StatusCode::FORBIDDEN,
        "publishOutNotPermitted",
        ORG_POLICY_MSG,
    );
    let f = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, true)
        .await
        .expect("Ok with private sharing");
    assert_eq!(
        f.sharing,
        LinkSharing::Private {
            reason: Some(SharingFailure::OrgPolicy)
        }
    );
    assert!(!f.sharing.is_shared());
    assert!(!rig.entry(&id).await.link_shared);
    let note = assert_private_result(&f.to_json(), &id);
    assert!(mentions_org_policy(&note), "{note}");
}

async fn assert_refused_without_google(rig: &Rig, id: &str, shared: bool) {
    rig.h.mock.clear_requests();
    let err = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), id, shared)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ToolError::InvalidArguments(_)),
        "{id}: expected InvalidArguments, got {err:?}"
    );
    assert!(
        rig.h.mock.drive_requests().is_empty(),
        "{id}: no Google request: {:?}",
        rig.h.mock.drive_requests()
    );
    assert!(rig.perm_requests().is_empty());
}

#[tokio::test]
async fn picked_file_is_refused_without_any_google_request() {
    let rig = Rig::new().await;
    rig.h.mock.add_file("pick-1", "Plan.txt", TXT, "x");
    rig.h
        .store
        .add_drive_file(
            &agent("agent-a"),
            "pick-1",
            "Plan.txt",
            TXT,
            DriveFileSource::Picked,
        )
        .await
        .unwrap();
    for shared in [true, false] {
        assert_refused_without_google(&rig, "pick-1", shared).await;
    }
    // The error tells the agent only agent-created files can be shared.
    let err = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), "pick-1", true)
        .await
        .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(msg.contains("creat"), "mentions agent-created files: {msg}");
    assert!(rig.h.mock.permissions("pick-1").is_empty());
    assert!(!rig.entry("pick-1").await.link_shared);
}

#[tokio::test]
async fn folders_are_refused_without_any_google_request() {
    let rig = Rig::new().await;
    // An agent-created folder (via folder_path) and a picked folder.
    rig.create("a.txt", json!({"folder_path": "made"})).await;
    let made = rig.h.mock.children_named(None, "made");
    assert_eq!(made.len(), 1);
    assert_eq!(rig.entry(&made[0]).await.source, DriveFileSource::Created);
    rig.h.mock.add_folder("fold-p", "Picked", None);
    rig.h
        .store
        .add_drive_file(
            &agent("agent-a"),
            "fold-p",
            "Picked",
            FOLDER_MIME,
            DriveFileSource::Picked,
        )
        .await
        .unwrap();
    for id in [made[0].as_str(), "fold-p"] {
        for shared in [true, false] {
            assert_refused_without_google(&rig, id, shared).await;
        }
        assert!(rig.h.mock.permissions(id).is_empty());
    }
}

#[tokio::test]
async fn unknown_file_is_refused_without_any_google_request() {
    let rig = Rig::new().await;
    // Exists in Drive, but not in agent-a's allow-list.
    rig.h.mock.add_file("other-1", "x.txt", TXT, "x");
    for shared in [true, false] {
        assert_refused_without_google(&rig, "other-1", shared).await;
        assert_refused_without_google(&rig, "no-such-file", shared).await;
    }
    assert!(rig.h.mock.permissions("other-1").is_empty());
}

#[tokio::test]
async fn file_of_another_agent_is_refused() {
    let rig = Rig::new().await;
    rig.h.connect("agent-b", "code-b").await;
    let (id, _) = rig.create("a.txt", json!({})).await;
    rig.h.mock.clear_requests();
    let err = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-b"), &id, false)
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::InvalidArguments(_)), "{err:?}");
    assert!(rig.perm_requests().is_empty());
    assert!(rig.h.mock.link_shared(&id));
}

#[tokio::test]
async fn not_connected_is_not_authorized() {
    let h = Harness::start().await;
    h.mock.clear_requests();
    let err = h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-b"), "whatever", true)
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::NotAuthorized(_)), "{err:?}");
    assert!(h.mock.drive_requests().is_empty());
}

// ---------------------------------------------------------------------------
// 可存取清單顯示共用狀態
// ---------------------------------------------------------------------------

#[tokio::test]
async fn list_files_carries_sharing_of_each_item() {
    let rig = Rig::new().await;
    let (shared1, _) = rig.create("a.png", json!({"mime_type": PNG})).await;
    let (shared2, _) = rig.create("b.png", json!({"mime_type": PNG})).await;
    rig.set_default(false).await;
    let (private, _) = rig.create("c.txt", json!({"folder_path": "dir"})).await;
    rig.h.mock.add_file("pick-1", "Plan.txt", TXT, "x");
    rig.h
        .store
        .add_drive_file(
            &agent("agent-a"),
            "pick-1",
            "Plan.txt",
            TXT,
            DriveFileSource::Picked,
        )
        .await
        .unwrap();
    let dir = rig.h.mock.children_named(None, "dir")[0].clone();

    let out = rig.call("gdrive_list_files", json!({}), &[]).await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    let files = v["files"].as_array().expect("files array");
    let sharing_of = |id: &str| {
        files
            .iter()
            .find(|f| f["id"] == id)
            .unwrap_or_else(|| panic!("{id} listed: {v}"))["sharing"]
            .clone()
    };
    assert_eq!(sharing_of(&shared1), "anyone_with_link");
    assert_eq!(sharing_of(&shared2), "anyone_with_link");
    assert_eq!(sharing_of(&private), "private");
    assert_eq!(sharing_of(&dir), "private");
    assert_eq!(sharing_of("pick-1"), "private");
    for f in files {
        assert!(f["sharing"].is_string(), "every item has sharing: {f}");
    }

    // After unsharing, the listed state follows.
    rig.h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &shared1, false)
        .await
        .unwrap();
    let out = rig.call("gdrive_list_files", json!({}), &[]).await;
    let v: Value = serde_json::from_str(&out.content).unwrap();
    let s = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == shared1.as_str())
        .unwrap()["sharing"]
        .clone();
    assert_eq!(s, "private");
}

#[tokio::test]
async fn link_sharing_value_helpers_match_result_fields() {
    assert_eq!(LinkSharing::recorded(true), LinkSharing::AnyoneWithLink);
    assert_eq!(
        LinkSharing::recorded(false),
        LinkSharing::Private { reason: None }
    );
    assert_eq!(LinkSharing::AnyoneWithLink.as_str(), "anyone_with_link");
    assert_eq!(LinkSharing::Private { reason: None }.as_str(), "private");
    assert!(LinkSharing::AnyoneWithLink.note().is_none());
    // A private note tells who can open the link.
    let note = LinkSharing::Private { reason: None }.note().unwrap();
    assert!(!note.is_empty());
    let mut obj = json!({});
    LinkSharing::Private { reason: None }.add_to(&mut obj);
    assert_eq!(obj["sharing"], "private");
    assert_eq!(obj["sharing_note"], note);
    let mut obj = json!({});
    LinkSharing::AnyoneWithLink.add_to(&mut obj);
    assert_eq!(obj, json!({"sharing": "anyone_with_link"}));
}
