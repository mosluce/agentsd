//! Tasks 10.4 and 10.5: Drive tools gated by the allow-list, token refresh,
//! re-authorization on `invalid_grant`, `/drive disconnect`, and isolation
//! between agents.

mod common;

use agents_connector_gdrive::CONNECTOR_ID;
use agents_core::AgentId;
use agents_core::connector::{ToolError, ToolResult};
use agents_store::DriveFileSource;
#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use common::*;
use serde_json::{Value, json};

const DOC: &str = "application/vnd.google-apps.document";
const SHEET: &str = "application/vnd.google-apps.spreadsheet";
const SLIDES: &str = "application/vnd.google-apps.presentation";

async fn call(h: &Harness, a: &str, tool: &str, args: Value) -> Result<ToolResult, ToolError> {
    h.gdrive.connector().call_tool(&spec(a), tool, args).await
}

async fn allow(h: &Harness, a: &AgentId, id: &str, name: &str, mime: &str) {
    h.store
        .add_drive_file(a, id, name, mime, DriveFileSource::Picked)
        .await
        .unwrap();
}

/// Agent A connected, with a Doc, a Sheet, Slides and a text file in both
/// Google and A's allow-list; plus a file in Google that A has not picked.
async fn connected() -> Harness {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    let a = agent("agent-a");
    for (id, name, mime, content) in [
        ("doc-1", "Plan", DOC, "plan text"),
        ("sheet-1", "Budget", SHEET, "a,b\n1,2"),
        ("slides-1", "Deck", SLIDES, "slide text"),
        ("txt-1", "notes.txt", "text/plain", "hello notes"),
    ] {
        h.mock.add_file(id, name, mime, content);
        allow(&h, &a, id, name, mime).await;
    }
    h.mock
        .add_file("secret-1", "Not picked", "text/plain", "private");
    h.mock.clear_requests();
    h
}

#[tokio::test]
async fn tools_are_listed_under_gdrive() {
    let h = Harness::start().await;
    let c = h.gdrive.connector();
    assert_eq!(c.id(), CONNECTOR_ID);
    let names: Vec<_> = c.tools().into_iter().map(|t| t.name).collect();
    assert_eq!(
        names,
        [
            "list_files",
            "describe_file",
            "read_file",
            "create_file",
            "update_file",
            "edit_file",
            "rename_file",
            "download_file",
            "upload_file"
        ]
    );
}

#[tokio::test]
async fn list_files_returns_only_the_agents_allow_list() {
    let h = connected().await;
    let out = call(&h, "agent-a", "list_files", json!({})).await.unwrap();
    let v: Value = serde_json::from_str(&out.text).unwrap();
    let ids: Vec<_> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), 4);
    assert!(!ids.contains(&"secret-1".to_owned()));
    assert_eq!(v["files"][0]["source"], "picked");
    // Null arguments are accepted for the parameterless tool.
    call(&h, "agent-a", "list_files", Value::Null)
        .await
        .unwrap();
    assert!(h.mock.drive_requests().is_empty(), "list_files is local");
}

#[tokio::test]
async fn read_exports_google_types_as_text_and_downloads_others() {
    let h = connected().await;
    let read = |id: &'static str| {
        let h = &h;
        async move {
            call(h, "agent-a", "read_file", json!({ "file_id": id }))
                .await
                .unwrap()
                .text
        }
    };
    let read = |id: &'static str| {
        let read = &read;
        async move { read_body(&read(id).await) }
    };
    assert_eq!(read("doc-1").await, "EXPORT[text/plain]:plan text");
    // Sheets are read through the Sheets API (gdrive-scoped-reads D1).
    assert_eq!(read("sheet-1").await, "a,b\n1,2");
    assert_eq!(read("slides-1").await, "EXPORT[text/plain]:slide text");
    assert_eq!(read("txt-1").await, "hello notes");

    let reqs = h.mock.drive_requests();
    let exports: Vec<_> = reqs
        .iter()
        .filter(|r| r.path.ends_with("/export"))
        .collect();
    assert_eq!(exports.len(), 2);
    assert!(reqs.iter().any(|r| r.is_sheets()));
    let media: Vec<_> = reqs
        .iter()
        .filter(|r| r.query_map().get("alt").map(String::as_str) == Some("media"))
        .collect();
    assert_eq!(media.len(), 1);
    assert!(media[0].path.ends_with("/files/txt-1"));
    // Every Drive request carried agent A's access token.
    assert!(
        reqs.iter()
            .all(|r| r.auth.as_deref() == Some("Bearer ya29.ACCESS-1"))
    );
}

#[tokio::test]
async fn unauthorized_file_ids_never_reach_google() {
    let h = connected().await;
    for (tool, args) in [
        ("read_file", json!({ "file_id": "secret-1" })),
        (
            "update_file",
            json!({ "file_id": "secret-1", "content": "x" }),
        ),
        ("read_file", json!({ "file_id": "../files/doc-1" })),
        ("read_file", json!({ "file_id": "" })),
    ] {
        let err = call(&h, "agent-a", tool, args).await.unwrap_err();
        assert!(
            matches!(err, ToolError::ResourceNotAuthorized(_)),
            "{tool}: {err}"
        );
    }
    assert!(h.mock.requests().is_empty(), "{:?}", h.mock.requests());
    assert_eq!(h.mock.state().files["secret-1"].content, "private");
}

#[tokio::test]
async fn invalid_arguments_and_unknown_tools_never_reach_google() {
    let h = connected().await;
    let cases = [
        ("read_file", json!({})),
        ("read_file", json!({ "file_id": 5 })),
        ("create_file", json!({ "name": "x" })),
        ("create_file", json!({ "name": "  ", "content": "x" })),
        ("update_file", json!({ "file_id": "txt-1" })),
        ("delete_file", json!({ "file_id": "txt-1" })),
    ];
    for (tool, args) in cases {
        let err = call(&h, "agent-a", tool, args.clone()).await.unwrap_err();
        assert!(
            matches!(
                err,
                ToolError::InvalidArguments(_) | ToolError::UnknownTool(_)
            ),
            "{tool} {args}: {err}"
        );
    }
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn created_file_is_added_to_the_allow_list() {
    let h = connected().await;
    let out = call(
        &h,
        "agent-a",
        "create_file",
        json!({ "name": "report.md", "content": "# Report\nok", "mime_type": "text/markdown" }),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&out.text).unwrap();
    let id = v["created"]["id"].as_str().unwrap().to_owned();
    assert_eq!(v["created"]["name"], "report.md");

    let upload = h
        .mock
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path.ends_with("/upload/drive/v3/files"))
        .unwrap();
    assert_eq!(upload.query_map()["uploadType"], "multipart");
    assert!(
        upload
            .content_type
            .unwrap()
            .starts_with("multipart/related; boundary=")
    );
    let created = h.mock.state().files[&id].clone();
    assert_eq!(created.content, "# Report\nok");
    assert_eq!(created.mime, "text/markdown");

    let entry = h
        .store
        .drive_file(&agent("agent-a"), &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry.source, DriveFileSource::Created);
    assert_eq!(entry.name, "report.md");
    // The agent can read it back.
    let text = call(&h, "agent-a", "read_file", json!({ "file_id": id }))
        .await
        .unwrap()
        .text;
    assert_eq!(read_body(&text), "# Report\nok");
    // ... but another agent cannot.
    let err = call(&h, "agent-b", "read_file", json!({ "file_id": id }))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::NotAuthorized(_)), "{err}");
}

#[tokio::test]
async fn create_google_doc_uploads_text_for_conversion() {
    let h = connected().await;
    call(
        &h,
        "agent-a",
        "create_file",
        json!({ "name": "Minutes", "content": "text", "mime_type": DOC }),
    )
    .await
    .unwrap();
    let upload = last_create(&h);
    assert!(upload.body.contains(&format!("\"mimeType\":\"{DOC}\"")));
    assert!(upload.body.contains("Content-Type: text/plain\r\n\r\ntext"));
    // Defaults to text/plain.
    call(
        &h,
        "agent-a",
        "create_file",
        json!({ "name": "n", "content": "c" }),
    )
    .await
    .unwrap();
    let upload = last_create(&h);
    assert!(upload.body.contains("\"mimeType\":\"text/plain\""));
}

#[tokio::test]
async fn update_replaces_content_of_allowed_file() {
    let h = connected().await;
    let out = call(
        &h,
        "agent-a",
        "update_file",
        json!({ "file_id": "txt-1", "content": "new notes" }),
    )
    .await
    .unwrap();
    assert!(out.text.contains("\"updated\""));
    let req = h.mock.requests().pop().unwrap();
    assert_eq!(req.method, "PATCH");
    assert!(req.path.ends_with("/upload/drive/v3/files/txt-1"));
    assert_eq!(req.query_map()["uploadType"], "media");
    assert_eq!(
        h.mock.state().files["txt-1"].content,
        "[text/plain]new notes"
    );

    // A Google Doc is updated from plain text.
    call(
        &h,
        "agent-a",
        "update_file",
        json!({ "file_id": "doc-1", "content": "v2" }),
    )
    .await
    .unwrap();
    assert_eq!(h.mock.state().files["doc-1"].content, "[text/plain]v2");
    // Picked entries keep their source after an update.
    let entry = h
        .store
        .drive_file(&agent("agent-a"), "txt-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry.source, DriveFileSource::Picked);
}

#[tokio::test]
async fn size_cap_is_enforced() {
    let h = connected().await;
    let a = agent("agent-a");
    let big = "x".repeat(5000); // cap is 4096 in the harness
    h.mock.add_file("big-txt", "big.txt", "text/plain", &big);
    h.mock.add_file("big-doc", "Big", DOC, &big);
    allow(&h, &a, "big-txt", "big.txt", "text/plain").await;
    allow(&h, &a, "big-doc", "Big", DOC).await;
    h.mock.clear_requests();

    for id in ["big-txt", "big-doc"] {
        let err = call(&h, "agent-a", "read_file", json!({ "file_id": id }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("limit"), "{id}: {err}");
    }
    // The oversized download was refused from metadata, before fetching media.
    assert!(
        !h.mock
            .requests()
            .iter()
            .any(|r| r.query_map().get("alt").map(String::as_str) == Some("media"))
    );
    let err = call(
        &h,
        "agent-a",
        "create_file",
        json!({ "name": "n", "content": big }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ToolError::InvalidArguments(_)), "{err}");
}

#[tokio::test]
async fn agent_without_credential_is_told_to_run_drive_connect() {
    let h = connected().await;
    // agent-c has the connector enabled but never connected; even a file id
    // that is in its allow-list is not fetched.
    allow(&h, &agent("agent-c"), "txt-1", "notes.txt", "text/plain").await;
    for tool in ["list_files", "read_file", "create_file", "update_file"] {
        let args = match tool {
            "list_files" => json!({}),
            "read_file" => json!({ "file_id": "txt-1" }),
            "update_file" => json!({ "file_id": "txt-1", "content": "c" }),
            _ => json!({ "name": "n", "content": "c" }),
        };
        let err = call(&h, "agent-c", tool, args).await.unwrap_err();
        match err {
            ToolError::NotAuthorized(m) => assert!(m.contains("Google services"), "{m}"),
            other => panic!("{tool}: {other}"),
        }
    }
    // An agent without the connector enabled is refused too.
    let err = call(&h, "not-enabled", "list_files", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::NotAuthorized(_)));
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn agents_use_only_their_own_credential_and_files() {
    let h = connected().await;
    h.connect("agent-b", "code-b").await;
    let b = agent("agent-b");
    h.mock.add_file("b-file", "B's", "text/plain", "b content");
    allow(&h, &b, "b-file", "B's", "text/plain").await;
    h.mock.clear_requests();

    // B cannot read A's file, and A cannot read B's.
    for (who, id) in [("agent-b", "txt-1"), ("agent-a", "b-file")] {
        let err = call(&h, who, "read_file", json!({ "file_id": id }))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::ResourceNotAuthorized(_)),
            "{who}: {err}"
        );
    }
    assert!(h.mock.requests().is_empty());

    // Each agent's calls carry an access token minted from its own grant.
    call(&h, "agent-b", "read_file", json!({ "file_id": "b-file" }))
        .await
        .unwrap();
    call(&h, "agent-a", "read_file", json!({ "file_id": "txt-1" }))
        .await
        .unwrap();
    let access = h.mock.state().access.clone();
    for r in h.mock.drive_requests() {
        let token = r.auth.as_deref().unwrap().strip_prefix("Bearer ").unwrap();
        let grant = &access[token];
        if r.path.contains("b-file") {
            assert_eq!(grant, &refresh_for("code-b"));
        } else {
            assert_eq!(grant, &refresh_for("code-a"));
        }
    }

    // Disconnecting B leaves A untouched.
    h.gdrive
        .service()
        .disconnect(&spec("agent-b"))
        .await
        .unwrap();
    call(&h, "agent-a", "read_file", json!({ "file_id": "txt-1" }))
        .await
        .unwrap();
    assert_eq!(
        h.store
            .list_drive_files(&agent("agent-a"))
            .await
            .unwrap()
            .len(),
        4
    );
}

// ---- 10.5 -------------------------------------------------------------------

#[tokio::test]
async fn access_token_is_cached_and_refreshed_when_expiring() {
    let mut h = connected().await;
    // The callback's access token is cached: no refresh needed.
    call(&h, "agent-a", "read_file", json!({ "file_id": "txt-1" }))
        .await
        .unwrap();
    call(&h, "agent-a", "read_file", json!({ "file_id": "txt-1" }))
        .await
        .unwrap();
    assert!(h.mock.token_requests("refresh_token").is_empty());

    // After a restart the stored refresh token mints a new one, once.
    h.restart();
    call(&h, "agent-a", "read_file", json!({ "file_id": "txt-1" }))
        .await
        .unwrap();
    call(&h, "agent-a", "read_file", json!({ "file_id": "doc-1" }))
        .await
        .unwrap();
    let refreshes = h.mock.token_requests("refresh_token");
    assert_eq!(refreshes.len(), 1);
    assert_eq!(refreshes[0].form()["refresh_token"], refresh_for("code-a"));
    assert_eq!(refreshes[0].form()["client_id"], CLIENT_ID);

    // Tokens about to expire (within the margin) are refreshed before use.
    h.mock.state().expires_in = 30;
    h.restart();
    h.mock.clear_requests();
    call(&h, "agent-a", "read_file", json!({ "file_id": "txt-1" }))
        .await
        .unwrap();
    call(&h, "agent-a", "read_file", json!({ "file_id": "txt-1" }))
        .await
        .unwrap();
    // Each read is two Drive requests (metadata + content); each one got a
    // freshly refreshed token.
    let drive = h.mock.drive_requests();
    assert_eq!(drive.len(), 4);
    assert_eq!(h.mock.token_requests("refresh_token").len(), drive.len());
    assert!(
        drive
            .iter()
            .all(|r| r.auth.as_deref() != Some("Bearer ya29.ACCESS-1"))
    );
}

#[tokio::test]
async fn rejected_access_token_is_refreshed_and_retried_once() {
    let h = connected().await;
    // Google drops the cached access token (e.g. it expired early).
    h.mock.state().access.remove("ya29.ACCESS-1");
    let text = call(&h, "agent-a", "read_file", json!({ "file_id": "txt-1" }))
        .await
        .unwrap()
        .text;
    assert_eq!(read_body(&text), "hello notes");
    assert_eq!(h.mock.token_requests("refresh_token").len(), 1);
    let drive = h.mock.drive_requests();
    assert_eq!(drive[0].auth.as_deref(), Some("Bearer ya29.ACCESS-1"));
    assert!(
        drive[1..]
            .iter()
            .all(|r| r.auth.as_deref() == Some("Bearer ya29.ACCESS-2"))
    );
}

#[tokio::test]
async fn invalid_grant_asks_admin_to_reconnect() {
    let h = connected().await;
    // The user revokes the app in their Google account.
    h.mock.revoke_grant(&refresh_for("code-a"));
    let err = call(&h, "agent-a", "read_file", json!({ "file_id": "txt-1" }))
        .await
        .unwrap_err();
    match err {
        ToolError::NotAuthorized(m) => {
            assert!(m.contains("Google services"), "{m}");
            assert!(m.contains("revoked or has expired"), "{m}");
        }
        other => panic!("{other}"),
    }
    // Picker page shows the same advice instead of a broken Picker.
    let link = h
        .gdrive
        .service()
        .pick_link(&spec("agent-a"), "u")
        .await
        .unwrap();
    let resp = h.get(link.as_str(), None).await;
    assert_eq!(resp.status(), axum::http::StatusCode::CONFLICT);
    assert!(body_string(resp).await.contains("Google services"));
}

#[tokio::test]
async fn disconnect_deletes_credential_and_list_and_revokes_at_google() {
    let h = connected().await;
    let a = agent("agent-a");
    let out = h
        .gdrive
        .service()
        .disconnect(&spec("agent-a"))
        .await
        .unwrap();
    assert!(out.had_credential);
    assert_eq!(out.revocation, Ok(()));

    assert!(!h.store.has_drive_credential(&a).await.unwrap());
    assert!(h.store.list_drive_files(&a).await.unwrap().is_empty());
    let revokes: Vec<_> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/revoke"))
        .collect();
    assert_eq!(revokes.len(), 1);
    assert_eq!(revokes[0].form()["token"], refresh_for("code-a"));

    // Tools are no longer usable, even though a token was cached before.
    h.mock.clear_requests();
    let err = call(&h, "agent-a", "list_files", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::NotAuthorized(_)), "{err}");
    let err = call(&h, "agent-a", "read_file", json!({ "file_id": "txt-1" }))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::NotAuthorized(_)), "{err}");
    assert!(h.mock.requests().is_empty());

    // Disconnecting again is harmless.
    let again = h
        .gdrive
        .service()
        .disconnect(&spec("agent-a"))
        .await
        .unwrap();
    assert!(!again.had_credential);
    assert_eq!(again.revocation, Ok(()));
}

#[tokio::test]
async fn disconnect_deletes_even_when_revocation_fails() {
    let h = connected().await;
    h.mock.state().revoke_fails = true;
    let a = agent("agent-a");
    let out = h
        .gdrive
        .service()
        .disconnect(&spec("agent-a"))
        .await
        .unwrap();
    assert!(out.had_credential);
    let err = out.revocation.unwrap_err();
    assert!(err.contains("500"), "{err}");
    assert!(!err.contains("REFRESH"), "{err}");
    assert!(!h.store.has_drive_credential(&a).await.unwrap());
    assert!(h.store.list_drive_files(&a).await.unwrap().is_empty());
}
