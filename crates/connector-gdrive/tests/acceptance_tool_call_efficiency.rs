//! Blind acceptance: tool-call-efficiency (gdrive_read_file no-match
//! next-step suggestion and "locate first, then read" description).

mod common;

use agents_core::AgentId;
use agents_store::DriveFileSource;
#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use common::*;
use serde_json::{Value, json};

const DOC: &str = "application/vnd.google-apps.document";

async fn read(h: &Harness, args: Value) -> String {
    match h
        .gdrive
        .connector()
        .call_tool(&spec("agent-a"), "read_file", args.clone())
        .await
    {
        Ok(r) => r.text,
        Err(e) => panic!("read_file {args} failed: {e:?}"),
    }
}

async fn allow(h: &Harness, id: &str, name: &str, mime: &str) {
    let a: AgentId = agent("agent-a");
    h.store
        .add_drive_file(&a, id, name, mime, DriveFileSource::Picked)
        .await
        .unwrap();
}

async fn connected() -> Harness {
    let h = Harness::start_with(|s| s.max_file_bytes = 1 << 20).await;
    h.connect("agent-a", "code-a").await;
    let mut v = rows(&[&["日期", "客戶", "品項"]]);
    for n in 2..=400 {
        v.push(vec![
            format!("2026-11-{:02}", n % 28 + 1),
            format!("客戶{n:03}"),
            format!(
                "玫瑰花束 {n} 這是一段用來讓每一列變長的備註文字，請於下午送達並附上卡片與緞帶"
            ),
        ]);
    }
    h.mock
        .add_spreadsheet("orders", "訂單總表", vec![("訂單", v)]);
    allow(&h, "orders", "訂單總表", SHEET_MIME).await;
    h.mock
        .add_file("doc-1", "會議紀錄", DOC, "alpha\nbeta\ngamma\n");
    allow(&h, "doc-1", "會議紀錄", DOC).await;
    h
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

// Scenario: 沒有符合的列時建議下一步 (spreadsheet)
#[tokio::test]
async fn sheet_no_match_suggests_next_step() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "orders", "match": "幼貓" })).await;
    let l = lower(&out);
    assert!(out.contains("日期"), "header row kept: {out}");
    assert!(l.contains("case-insensitive"), "{out}");
    assert!(l.contains("substring"), "{out}");
    assert!(l.contains("shorter") || l.contains("different"), "{out}");
    assert!(out.contains("B:B"), "{out}");
    assert!(l.contains("whole"), "advise against whole read: {out}");
    assert!(
        out.contains("399") || out.contains("400"),
        "rows in scope: {out}"
    );
}

// Scenario: 沒有符合的列時建議下一步 (text file: no column range)
#[tokio::test]
async fn text_no_match_suggestion_has_no_column_range() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "doc-1", "match": "幼貓" })).await;
    let l = lower(&out);
    assert!(l.contains("case-insensitive"), "{out}");
    assert!(l.contains("shorter") || l.contains("different"), "{out}");
    assert!(!out.contains("B:B"), "{out}");
    assert!(!l.contains("column"), "{out}");
}

// Scenario: 有符合的列時不附建議 (incl. truncated at the read limit)
#[tokio::test]
async fn matches_have_no_suggestion() {
    let h = connected().await;
    for (id, m) in [("orders", "客戶007"), ("doc-1", "BETA")] {
        let out = read(&h, json!({ "file_id": id, "match": m })).await;
        let l = lower(&out);
        assert!(!l.contains("shorter") && !out.contains("B:B"), "{out}");
        assert!(!l.contains("whole sheet"), "{out}");
    }
    let out = read(&h, json!({ "file_id": "orders", "match": "客戶" })).await;
    assert!(
        lower(&out).contains("truncated"),
        "expected truncation: {out}"
    );
    assert!(!out.contains("B:B"), "{out}");
    assert!(!lower(&out).contains("shorter"), "{out}");
}

// Scenarios: 工具說明包含先定位再讀取的作法 / 工具說明固定不變
#[tokio::test]
async fn read_description_guides_locate_then_read_and_is_stable() {
    let desc = |h: &Harness| {
        let tools = h.gdrive.tools();
        let t = tools
            .iter()
            .find(|t| t.name() == "gdrive_read_file")
            .unwrap();
        t.definition()["description"].as_str().unwrap().to_owned()
    };
    let h1 = Harness::start().await;
    let h2 = Harness::start().await;
    let d = desc(&h1);
    for kw in ["match", "range", "offset", "limit", "download_file"] {
        assert!(d.contains(kw), "description lacks {kw}: {d}");
    }
    assert!(
        lower(&d).contains("locate") || lower(&d).contains("find"),
        "{d}"
    );
    assert_eq!(d, desc(&h1));
    assert_eq!(d, desc(&h2));
}
