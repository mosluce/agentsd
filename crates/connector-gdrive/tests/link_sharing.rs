//! gdrive-share-link tasks 2.3 and 3.1-3.5: the Drive permissions calls
//! (D1/D2), the default link sharing of files the agent creates (D2), the
//! `link`/`sharing` fields of tool results (D3) and
//! `GdriveConnector::set_link_sharing` (D5). Spec scenarios of "Agent 建立的
//! 檔案預設公開", "公開與取消公開檔案", "共用失敗不影響建立檔案", "建檔結果附連
//! 結與共用狀態" and "可存取清單顯示共用狀態".

mod common;

use std::sync::Arc;

use agents_connector_gdrive::{LinkSharing, SharingFailure, UploadTarget, drive_link};
use agents_core::RunId;
use agents_core::connector::ToolError;
use agents_core::testing_tool_sandbox::{FakeToolSandbox, output};
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_store::DriveFileSource;
use agents_store::testing::TestTenantExt as _;
use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

const PNG: &str = "image/png";

struct Rig {
    h: Harness,
    tools: Vec<Arc<dyn Tool>>,
    fake: FakeToolSandbox,
}

impl Rig {
    async fn new() -> Self {
        let h = Harness::start().await;
        h.connect("agent-a", "code-a").await;
        h.mock.clear_requests();
        Self {
            tools: h.gdrive.tools(),
            h,
            fake: FakeToolSandbox::new(),
        }
    }

    async fn set_default(&self, on: bool) {
        assert!(
            self.h
                .store
                .test_tenant_store()
                .set_drive_link_sharing_default(key_of("agent-a"), on)
                .await
                .unwrap()
        );
    }

    async fn call(&self, tool: &str, input: Value) -> ToolOutput {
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
        t.call(&ctx, input).await.unwrap()
    }

    async fn ok(&self, tool: &str, input: Value) -> Value {
        let out = self.call(tool, input).await;
        assert!(!out.is_error, "{}", out.content);
        serde_json::from_str(&out.content).unwrap()
    }

    async fn create(&self, name: &str) -> Value {
        self.ok(
            "gdrive_create_file",
            json!({ "name": name, "content": "hello" }),
        )
        .await
    }

    async fn entry(&self, id: &str) -> agents_store::DriveFile {
        self.h
            .store
            .drive_file(&agent("agent-a"), id)
            .await
            .unwrap()
            .expect("in the allow-list")
    }

    async fn allow(&self, id: &str, name: &str, mime: &str, source: DriveFileSource) {
        self.h
            .store
            .add_drive_file(&agent("agent-a"), id, name, mime, source)
            .await
            .unwrap();
    }

    async fn upload_prepared(
        &self,
        folder_path: Option<&str>,
    ) -> agents_connector_gdrive::UploadedFile {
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
        c.upload_prepared(prepared, b"png".to_vec())
            .await
            .expect("uploaded")
    }
}

/// The permissions request(s) sent for file `id`.
fn permission_requests_for(h: &Harness, id: &str) -> Vec<Recorded> {
    h.mock
        .permission_requests()
        .into_iter()
        .filter(|r| r.path.contains(&format!("/files/{id}/permissions")))
        .collect()
}

fn assert_share_request(r: &Recorded) {
    assert_eq!(r.method, "POST");
    assert!(r.path.ends_with("/permissions"), "{}", r.path);
    let q = r.query_map();
    assert_eq!(q.get("supportsAllDrives").map(String::as_str), Some("true"));
    let body: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(
        body,
        json!({ "type": "anyone", "role": "reader", "allowFileDiscovery": false })
    );
}

// ----- 2.3: the agent's default reaches the connector ---------------------

#[tokio::test]
async fn default_is_on_for_agents_and_off_stops_the_permission_request() {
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
    let on = rig.create("on.txt").await;
    let on_id = on["created"]["id"].as_str().unwrap();
    assert_eq!(permission_requests_for(&rig.h, on_id).len(), 1);

    rig.set_default(false).await;
    let off = rig.create("off.txt").await;
    let off_id = off["created"]["id"].as_str().unwrap();
    assert!(permission_requests_for(&rig.h, off_id).is_empty());
    assert_eq!(off["created"]["sharing"], "private");
    assert!(!rig.entry(off_id).await.link_shared);
    // Turning it off does not change files shared before.
    assert!(rig.entry(on_id).await.link_shared);
    assert!(rig.h.mock.link_shared(on_id));
}

// ----- 3.1: permissions API ----------------------------------------------

#[tokio::test]
async fn share_sends_anyone_reader_not_discoverable_and_records_it() {
    let rig = Rig::new().await;
    rig.set_default(false).await;
    let id = rig.create("r.txt").await["created"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.h.mock.clear_requests();

    let file = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, true)
        .await
        .unwrap();
    assert_eq!(file.sharing, LinkSharing::AnyoneWithLink);
    assert_eq!(file.link, drive_link(&id));
    assert_eq!(file.name, "r.txt");
    let reqs = rig.h.mock.drive_requests();
    assert_eq!(reqs.len(), 1, "only the permission request: {reqs:?}");
    assert_share_request(&reqs[0]);
    assert!(rig.h.mock.link_shared(&id));
    assert!(rig.entry(&id).await.link_shared);
    let v = file.to_json();
    assert_eq!(v["sharing"], "anyone_with_link");
    assert_eq!(
        v["link"],
        format!("https://drive.google.com/file/d/{id}/view")
    );
    assert!(v.get("sharing_note").is_none());
}

#[tokio::test]
async fn unshare_deletes_only_the_anyone_permission() {
    let rig = Rig::new().await;
    let id = rig.create("r.txt").await["created"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // The owner also shared it with someone in Drive.
    rig.h.mock.add_permission(
        &id,
        json!({ "id": "perm-email", "type": "user", "role": "writer", "emailAddress": "a@example.com" }),
    );
    rig.h.mock.clear_requests();

    let file = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, false)
        .await
        .unwrap();
    assert_eq!(file.sharing, LinkSharing::Private { reason: None });
    let reqs = rig.h.mock.drive_requests();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(reqs[0].method, "DELETE");
    assert!(
        reqs[0]
            .path
            .ends_with(&format!("/files/{id}/permissions/anyoneWithLink")),
        "{}",
        reqs[0].path
    );
    assert_eq!(
        reqs[0]
            .query_map()
            .get("supportsAllDrives")
            .map(String::as_str),
        Some("true")
    );
    assert!(!rig.h.mock.link_shared(&id));
    let perms = rig.h.mock.permissions(&id);
    assert_eq!(perms.len(), 1);
    assert_eq!(perms[0]["emailAddress"], "a@example.com");
    assert!(!rig.entry(&id).await.link_shared);
    let v = file.to_json();
    assert_eq!(v["sharing"], "private");
    assert!(
        v["sharing_note"]
            .as_str()
            .unwrap()
            .contains("only the Google account")
    );
}

#[tokio::test]
async fn unshare_of_an_already_private_file_is_ok() {
    let rig = Rig::new().await;
    rig.set_default(false).await;
    let id = rig.create("r.txt").await["created"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // No anyone permission: Drive answers 404.
    let file = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, false)
        .await
        .unwrap();
    assert_eq!(file.sharing, LinkSharing::Private { reason: None });
    assert_eq!(permission_requests_for(&rig.h, &id).len(), 1);
}

#[tokio::test]
async fn share_failures_are_classified_and_not_recorded() {
    for (reason, message, expected) in [
        (
            "publishOutNotPermitted",
            "The user does not have sufficient permissions for this file.",
            SharingFailure::OrgPolicy,
        ),
        (
            "cannotShareTeamDriveWithNonGoogleAccounts",
            "Cannot share.",
            SharingFailure::OrgPolicy,
        ),
        (
            "someNewReason",
            "Sharing is blocked by your organization's sharing policy.",
            SharingFailure::OrgPolicy,
        ),
        (
            "sharingRateLimitExceeded",
            "Rate limit exceeded.",
            SharingFailure::Other,
        ),
        (
            "insufficientFilePermissions",
            "The user does not have sufficient permissions for this file.",
            SharingFailure::Other,
        ),
    ] {
        let rig = Rig::new().await;
        rig.set_default(false).await;
        let id = rig.create("r.txt").await["created"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        rig.h
            .mock
            .set_share_failure(StatusCode::FORBIDDEN, reason, message);
        let file = rig
            .h
            .gdrive
            .connector()
            .set_link_sharing(&spec("agent-a"), &id, true)
            .await
            .unwrap();
        assert_eq!(
            file.sharing,
            LinkSharing::Private {
                reason: Some(expected)
            },
            "{reason}"
        );
        assert!(!rig.entry(&id).await.link_shared, "{reason}");
        let note = file.to_json()["sharing_note"].as_str().unwrap().to_owned();
        match expected {
            SharingFailure::OrgPolicy => {
                assert!(note.contains("organization's sharing policy"), "{note}");
                assert!(note.contains("Workspace admin"), "{note}");
            }
            SharingFailure::Other => {
                assert!(!note.contains("policy"), "{note}");
                assert!(note.contains("only the Google account"), "{note}");
            }
        }
    }
}

#[tokio::test]
async fn non_403_share_failure_is_other() {
    let rig = Rig::new().await;
    rig.set_default(false).await;
    let id = rig.create("r.txt").await["created"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.h.mock.set_share_failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "backendError",
        "sharing policy backend down",
    );
    let file = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, true)
        .await
        .unwrap();
    assert_eq!(
        file.sharing,
        LinkSharing::Private {
            reason: Some(SharingFailure::Other)
        }
    );
}

#[tokio::test]
async fn unshare_failure_is_an_error_and_keeps_the_record() {
    let rig = Rig::new().await;
    let id = rig.create("r.txt").await["created"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.h
        .mock
        .set_unshare_failure(StatusCode::FORBIDDEN, "insufficientFilePermissions", "nope");
    let err = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, false)
        .await
        .unwrap_err();
    let ToolError::Other(msg) = err else {
        panic!("{err:?}")
    };
    assert!(msg.contains("may still be shared"), "{msg}");
    assert!(!msg.contains("ya29."), "{msg}");
    assert!(rig.entry(&id).await.link_shared);
}

// ----- 3.2: default sharing on the create paths ----------------------------

#[tokio::test]
async fn create_file_shares_the_new_file_by_default() {
    let rig = Rig::new().await;
    let v = rig.create("report.txt").await;
    let id = v["created"]["id"].as_str().unwrap();
    let reqs = permission_requests_for(&rig.h, id);
    assert_eq!(reqs.len(), 1);
    assert_share_request(&reqs[0]);
    assert!(rig.entry(id).await.link_shared);
    // 3.4: link and sharing in the result.
    assert_eq!(v["created"]["sharing"], "anyone_with_link");
    assert_eq!(
        v["created"]["link"],
        format!("https://drive.google.com/file/d/{id}/view")
    );
    assert!(v["created"].get("sharing_note").is_none());
}

#[tokio::test]
async fn upload_file_new_shares_the_file_but_not_its_new_folders() {
    let rig = Rig::new().await;
    rig.fake.push_exec(Ok(output(0, b"xlsx-bytes", b"")));
    let v = rig
        .ok(
            "gdrive_upload_file",
            json!({ "path": "/workspace/out/r.xlsx", "folder_path": "2026-11/reports" }),
        )
        .await;
    let id = v["created"]["id"].as_str().unwrap();
    assert_eq!(v["created_folders"].as_array().unwrap().len(), 2);
    let perms = rig.h.mock.permission_requests();
    assert_eq!(perms.len(), 1, "only the file is shared: {perms:?}");
    assert!(perms[0].path.contains(&format!("/files/{id}/")));
    for f in v["created_folders"].as_array().unwrap() {
        let fid = f["id"].as_str().unwrap();
        assert!(!rig.h.mock.link_shared(fid));
        assert!(!rig.entry(fid).await.link_shared);
    }
    assert_eq!(v["created"]["sharing"], "anyone_with_link");
    assert!(v["created"]["link"].as_str().unwrap().contains(id));
    assert!(rig.entry(id).await.link_shared);
}

#[tokio::test]
async fn create_file_with_folder_path_never_shares_the_folders() {
    let rig = Rig::new().await;
    let v = rig
        .ok(
            "gdrive_create_file",
            json!({ "name": "n.txt", "content": "c", "folder_path": "a/b" }),
        )
        .await;
    let id = v["created"]["id"].as_str().unwrap();
    let perms = rig.h.mock.permission_requests();
    assert_eq!(perms.len(), 1, "{perms:?}");
    assert!(perms[0].path.contains(&format!("/files/{id}/")));
}

#[tokio::test]
async fn upload_prepared_shares_the_image_by_default() {
    let rig = Rig::new().await;
    let up = rig.upload_prepared(Some("images")).await;
    assert_eq!(up.sharing, LinkSharing::AnyoneWithLink);
    let perms = rig.h.mock.permission_requests();
    assert_eq!(perms.len(), 1, "the images folder is not shared: {perms:?}");
    assert_share_request(&perms[0]);
    assert!(perms[0].path.contains(&format!("/files/{}/", up.id)));
    assert!(rig.entry(&up.id).await.link_shared);
}

#[tokio::test]
async fn default_off_sends_no_permission_request_on_any_create_path() {
    let rig = Rig::new().await;
    rig.set_default(false).await;
    let v = rig.create("a.txt").await;
    assert_eq!(v["created"]["sharing"], "private");
    let note = v["created"]["sharing_note"].as_str().unwrap();
    assert!(note.contains("only the Google account"), "{note}");
    assert!(!note.contains("policy"), "{note}");
    rig.fake.push_exec(Ok(output(0, b"bytes", b"")));
    let v = rig
        .ok("gdrive_upload_file", json!({ "path": "/workspace/b.pdf" }))
        .await;
    assert_eq!(v["created"]["sharing"], "private");
    let up = rig.upload_prepared(None).await;
    assert_eq!(up.sharing, LinkSharing::Private { reason: None });
    assert!(rig.h.mock.permission_requests().is_empty());
}

#[tokio::test]
async fn replacing_a_file_keeps_its_sharing() {
    // Spec "覆寫既有檔案": an unshared created file stays private.
    let rig = Rig::new().await;
    rig.fake.push_exec(Ok(output(0, b"v1", b"")));
    let v = rig
        .ok("gdrive_upload_file", json!({ "path": "/workspace/r.xlsx" }))
        .await;
    let id = v["created"]["id"].as_str().unwrap().to_owned();
    rig.h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-a"), &id, false)
        .await
        .unwrap();
    rig.h.mock.clear_requests();

    rig.fake.push_exec(Ok(output(0, b"v2", b"")));
    let v = rig
        .ok(
            "gdrive_upload_file",
            json!({ "path": "/workspace/r.xlsx", "file_id": id }),
        )
        .await;
    assert!(rig.h.mock.permission_requests().is_empty());
    assert_eq!(v["updated"]["sharing"], "private");
    assert!(!rig.h.mock.link_shared(&id));
    assert!(!rig.entry(&id).await.link_shared);

    // A shared text file stays shared through update_file, also unasked.
    let t = rig.create("t.txt").await;
    let tid = t["created"]["id"].as_str().unwrap().to_owned();
    rig.h.mock.clear_requests();
    let v = rig
        .ok(
            "gdrive_update_file",
            json!({ "file_id": tid, "content": "new" }),
        )
        .await;
    assert!(rig.h.mock.permission_requests().is_empty());
    assert_eq!(v["updated"]["sharing"], "anyone_with_link");
    assert!(v["updated"]["link"].as_str().unwrap().contains(&tid));
}

// ----- 3.3: a sharing failure never fails the creation --------------------

#[tokio::test]
async fn org_policy_failure_keeps_the_file_and_explains_why() {
    let rig = Rig::new().await;
    rig.h.mock.set_share_failure(
        StatusCode::FORBIDDEN,
        "publishOutNotPermitted",
        "The user does not have sufficient permissions for this file.",
    );
    let v = rig.create("report.txt").await;
    let id = v["created"]["id"].as_str().unwrap();
    assert!(rig.h.mock.file(id).is_some(), "created in Drive");
    let entry = rig.entry(id).await;
    assert_eq!(entry.source, DriveFileSource::Created);
    assert!(!entry.link_shared);
    assert_eq!(v["created"]["sharing"], "private");
    let note = v["created"]["sharing_note"].as_str().unwrap();
    assert!(note.contains("organization's sharing policy"), "{note}");
    assert!(note.contains("Workspace admin"), "{note}");

    // Image uploads too.
    let up = rig.upload_prepared(Some("images")).await;
    assert_eq!(
        up.sharing,
        LinkSharing::Private {
            reason: Some(SharingFailure::OrgPolicy)
        }
    );
    assert!(!rig.entry(&up.id).await.link_shared);
}

#[tokio::test]
async fn other_failure_keeps_the_file_with_a_generic_note() {
    let rig = Rig::new().await;
    rig.h.mock.set_share_failure(
        StatusCode::TOO_MANY_REQUESTS,
        "sharingRateLimitExceeded",
        "Rate limit exceeded.",
    );
    let v = rig.create("report.txt").await;
    let id = v["created"]["id"].as_str().unwrap();
    assert!(!rig.entry(id).await.link_shared);
    assert_eq!(v["created"]["sharing"], "private");
    let note = v["created"]["sharing_note"].as_str().unwrap();
    assert!(note.contains("failed"), "{note}");
    assert!(!note.contains("policy"), "{note}");
}

// ----- 3.4: list_files and tool descriptions --------------------------------

#[tokio::test]
async fn list_files_reports_each_files_sharing() {
    let rig = Rig::new().await;
    let shared = rig.create("shared.txt").await["created"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.set_default(false).await;
    let private = rig.create("private.txt").await["created"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.allow("picked-1", "Picked", "text/plain", DriveFileSource::Picked)
        .await;
    let v = rig.ok("gdrive_list_files", json!({})).await;
    let sharing_of = |id: &str| {
        v["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == id)
            .unwrap()["sharing"]
            .clone()
    };
    assert_eq!(sharing_of(&shared), "anyone_with_link");
    assert_eq!(sharing_of(&private), "private");
    assert_eq!(sharing_of("picked-1"), "private");
}

#[tokio::test]
async fn tool_descriptions_mention_default_link_sharing() {
    let rig = Rig::new().await;
    let desc = |name: &str| {
        rig.tools
            .iter()
            .find(|t| t.name() == name)
            .unwrap()
            .definition()["description"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    for name in ["gdrive_create_file", "gdrive_upload_file"] {
        let d = desc(name);
        assert!(d.contains("anyone with the link can view"), "{name}: {d}");
        assert!(d.contains("`sharing`"), "{name}: {d}");
    }
    assert!(desc("gdrive_create_file").contains("folders never are"));
    assert!(desc("gdrive_list_files").contains("`sharing`"));
}

// ----- 3.5: set_link_sharing refusals ----------------------------------------

#[tokio::test]
async fn set_link_sharing_refuses_picked_folders_and_unknown_files_without_google() {
    let rig = Rig::new().await;
    rig.h.mock.add_file("picked-1", "Picked", "text/plain", "x");
    rig.allow("picked-1", "Picked", "text/plain", DriveFileSource::Picked)
        .await;
    rig.h.mock.add_folder("dir-1", "Out", None);
    rig.allow("dir-1", "Out", FOLDER_MIME, DriveFileSource::Created)
        .await;
    rig.h
        .mock
        .add_file("stranger", "Not listed", "text/plain", "x");
    let c = rig.h.gdrive.connector();
    for (id, needle) in [
        ("picked-1", "picked"),
        ("dir-1", "folder"),
        ("stranger", "not in this agent's accessible files"),
    ] {
        for shared in [true, false] {
            rig.h.mock.clear_requests();
            let err = c
                .set_link_sharing(&spec("agent-a"), id, shared)
                .await
                .unwrap_err();
            let ToolError::InvalidArguments(msg) = err else {
                panic!("{id}: {err:?}")
            };
            assert!(msg.contains(needle), "{id}: {msg}");
            assert!(msg.contains("only files this agent created"), "{id}: {msg}");
            assert!(
                rig.h.mock.requests().is_empty(),
                "{id}: no Google request at all"
            );
        }
    }
    assert!(!rig.entry("picked-1").await.link_shared);
}

#[tokio::test]
async fn set_link_sharing_needs_a_connected_drive() {
    let rig = Rig::new().await;
    let c = rig.h.gdrive.connector();
    // agent-b has the connector but never connected; agent-x lacks it.
    for id in ["agent-b", "agent-x"] {
        let err = c.set_link_sharing(&spec(id), "f", true).await.unwrap_err();
        assert!(matches!(err, ToolError::NotAuthorized(_)), "{err:?}");
    }
    assert!(rig.h.mock.requests().is_empty());
}

#[tokio::test]
async fn set_link_sharing_is_scoped_to_the_agent() {
    let rig = Rig::new().await;
    let id = rig.create("mine.txt").await["created"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.h.connect("agent-b", "code-b").await;
    rig.h.mock.clear_requests();
    let err = rig
        .h
        .gdrive
        .connector()
        .set_link_sharing(&spec("agent-b"), &id, false)
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::InvalidArguments(_)), "{err:?}");
    assert!(rig.h.mock.permission_requests().is_empty());
    assert!(rig.h.mock.link_shared(&id));
}
