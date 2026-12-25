//! `ensure_upload_ready` / `upload_prepared` (image-generation design D5):
//! the public upload API used by the image tool.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;

use agents_connector_gdrive::{UploadTarget, UploadedFile};
use agents_core::connector::ToolError;
use agents_store::DriveFileSource;
use common::*;

const PNG: &str = "image/png";

fn target(folder_id: Option<&str>, folder_path: Option<&str>) -> UploadTarget {
    UploadTarget {
        name: "cat.png".into(),
        mime_type: PNG.into(),
        folder_id: folder_id.map(Into::into),
        folder_path: folder_path.map(Into::into),
    }
}

fn assert_console_hint(err: ToolError, agent_id: &str) {
    let ToolError::NotAuthorized(msg) = err else {
        panic!("expected NotAuthorized, got {err:?}");
    };
    let s = spec(agent_id);
    let name = if s.name.trim().is_empty() {
        s.id.to_string()
    } else {
        s.name.clone()
    };
    assert!(
        msg.contains(&format!("{name} Google")),
        "hint wording missing: {msg}"
    );
    assert!(!msg.contains("http"), "no URL in the hint: {msg}");
}

async fn upload(h: &Harness, folder_path: Option<&str>, bytes: &[u8]) -> UploadedFile {
    let c = h.gdrive.connector();
    let prepared = c
        .ensure_upload_ready(&spec("agent-a"), target(None, folder_path))
        .await
        .expect("ready");
    c.upload_prepared(prepared, bytes.to_vec())
        .await
        .expect("uploaded")
}

#[tokio::test]
async fn not_enabled_is_not_authorized_with_hint_and_no_google_request() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.clear_requests();
    // `agent-x` does not have the connector.
    let err = h
        .gdrive
        .connector()
        .ensure_upload_ready(&spec("agent-x"), target(None, None))
        .await
        .unwrap_err();
    assert_console_hint(err, "agent-x");
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn missing_credential_is_not_authorized_with_hint_and_no_google_request() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.clear_requests();
    // agent-b has the connector but never connected Drive.
    let err = h
        .gdrive
        .connector()
        .ensure_upload_ready(&spec("agent-b"), target(None, None))
        .await
        .unwrap_err();
    assert_console_hint(err, "agent-b");
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn folder_outside_allow_list_is_refused_without_google_request() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_folder("folder-x", "Other", None);
    h.mock.clear_requests();
    let err = h
        .gdrive
        .connector()
        .ensure_upload_ready(&spec("agent-a"), target(Some("folder-x"), None))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ToolError::ResourceNotAuthorized(_)),
        "{err:?}"
    );
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn default_images_folder_created_once_and_reused() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;

    let first = upload(&h, Some("images"), b"png-1").await;
    let second = upload(&h, Some("images"), b"png-2").await;

    let folders = h.mock.children_named(None, "images");
    assert_eq!(folders.len(), 1, "images folder created once");
    assert_eq!(h.mock.file(&folders[0]).unwrap().mime, FOLDER_MIME);
    for f in [&first, &second] {
        assert_eq!(
            h.mock.file(&f.id).unwrap().parent.as_deref(),
            Some(folders[0].as_str())
        );
        assert_eq!(f.folder, Some((folders[0].clone(), "images".into())));
        assert_eq!(f.mime_type, PNG);
        assert_eq!(f.name, "cat.png");
        assert_eq!(
            f.web_view_link,
            format!("https://drive.google.com/file/d/{}/view", f.id)
        );
    }
    assert_ne!(first.id, second.id);

    let list = h.store.list_drive_files(&agent("agent-a")).await.unwrap();
    for id in [&folders[0], &first.id, &second.id] {
        let e = list
            .iter()
            .find(|e| &e.file_id == id)
            .expect("allow-listed");
        assert_eq!(e.source, DriveFileSource::Created);
    }
}

#[tokio::test]
async fn google_failure_is_an_error() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    let c = h.gdrive.connector();
    let prepared = c
        .ensure_upload_ready(&spec("agent-a"), target(None, None))
        .await
        .unwrap();
    // The grant is revoked between the check and the upload.
    h.mock.revoke_grant(&refresh_for("code-a"));
    let err = c.upload_prepared(prepared, b"png".to_vec()).await;
    assert!(err.is_err(), "{err:?}");
    assert!(h.mock.state().files.is_empty());
}
