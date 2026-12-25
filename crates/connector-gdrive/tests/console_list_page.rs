//! console-drive-list-paging tasks 2.1–2.3: one page of an agent's
//! allow-list for the console, with the page clamped to the pages there
//! are, and the Drive tools' list unaffected.

mod common;

use agents_connector_gdrive::CONSOLE_PAGE_SIZE;
use agents_store::testing::TestTenantExt as _;
use agents_store::{DriveFileFilter, DriveFileSource, DriveKindFilter, DriveSort};
use common::*;
use serde_json::{Value, json};

/// Agent A connected, with `n` text files `f00`, `f01`, … added in the same
/// second (ties break on the id).
async fn with_files(n: usize) -> Harness {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    let a = agent("agent-a");
    for i in 0..n {
        let id = format!("f{i:02}");
        h.store
            .add_drive_file(
                &a,
                &id,
                &format!("file {i:02}"),
                "text/plain",
                DriveFileSource::Picked,
            )
            .await
            .unwrap();
    }
    h.mock.clear_requests();
    h
}

fn ids(page: &agents_connector_gdrive::DriveListPage) -> Vec<String> {
    page.files.iter().map(|f| f.file_id.clone()).collect()
}

async fn tool_list(h: &Harness) -> Value {
    let out = h
        .gdrive
        .connector()
        .call_tool(&spec("agent-a"), "list_files", json!({}))
        .await
        .unwrap();
    serde_json::from_str(&out.text).unwrap()
}

#[tokio::test]
async fn pages_newest_first_and_clamps_the_page() {
    let h = with_files(30).await;
    let svc = h.gdrive.service();
    let all = DriveFileFilter::default();
    let sort = DriveSort::AddedDesc;

    let first = svc
        .list_page(&spec("agent-a"), &all, sort, 1)
        .await
        .unwrap();
    assert!(first.connected);
    assert_eq!((first.total, first.matched), (30, 30));
    assert_eq!((first.page, first.pages), (1, 2));
    assert_eq!(first.files.len(), CONSOLE_PAGE_SIZE as usize);
    assert_eq!(first.files[0].file_id, "f29");

    let last = svc
        .list_page(&spec("agent-a"), &all, sort, 2)
        .await
        .unwrap();
    assert_eq!(ids(&last), ["f04", "f03", "f02", "f01", "f00"]);

    // Past the end shows the last page; 0 shows the first.
    let beyond = svc
        .list_page(&spec("agent-a"), &all, sort, 9)
        .await
        .unwrap();
    assert_eq!(beyond.page, 2);
    assert_eq!(ids(&beyond), ids(&last));
    let zero = svc
        .list_page(&spec("agent-a"), &all, sort, 0)
        .await
        .unwrap();
    assert_eq!(zero.page, 1);
    assert_eq!(ids(&zero), ids(&first));

    // Listing is local.
    assert!(h.mock.drive_requests().is_empty());
}

#[tokio::test]
async fn counts_matches_apart_from_the_total() {
    let h = with_files(30).await;
    let filter = DriveFileFilter {
        name_contains: Some("file 1".into()),
        kind: DriveKindFilter::File,
    };
    let page = h
        .gdrive
        .service()
        .list_page(&spec("agent-a"), &filter, DriveSort::NameAsc, 5)
        .await
        .unwrap();
    assert_eq!((page.total, page.matched), (30, 10));
    assert_eq!((page.page, page.pages), (1, 1));
    assert_eq!(page.files[0].file_id, "f10");

    let none = DriveFileFilter {
        name_contains: None,
        kind: DriveKindFilter::Folder,
    };
    let page = h
        .gdrive
        .service()
        .list_page(&spec("agent-a"), &none, DriveSort::AddedDesc, 1)
        .await
        .unwrap();
    assert_eq!((page.total, page.matched), (30, 0));
    assert_eq!((page.page, page.pages), (1, 1));
    assert!(page.files.is_empty());
}

#[tokio::test]
async fn an_empty_list_has_one_page() {
    let h = Harness::start().await;
    let page = h
        .gdrive
        .service()
        .list_page(
            &spec("agent-a"),
            &DriveFileFilter::default(),
            DriveSort::default(),
            3,
        )
        .await
        .unwrap();
    assert!(!page.connected);
    assert_eq!(
        (page.total, page.matched, page.page, page.pages),
        (0, 0, 1, 1)
    );
    assert!(page.files.is_empty());
}

#[tokio::test]
async fn the_drive_tools_list_is_unchanged() {
    let h = with_files(30).await;
    let before = tool_list(&h).await;
    h.gdrive
        .service()
        .list_page(
            &spec("agent-a"),
            &DriveFileFilter {
                name_contains: Some("2".into()),
                kind: DriveKindFilter::File,
            },
            DriveSort::NameDesc,
            2,
        )
        .await
        .unwrap();
    let after = tool_list(&h).await;
    assert_eq!(before, after);
    let files = after["files"].as_array().unwrap();
    assert_eq!(files.len(), 30);
    assert_eq!(files[0]["id"], "f00", "oldest first");
}
