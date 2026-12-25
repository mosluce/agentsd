//! Blind acceptance tests for the gdrive-scoped-reads change
//! (google-drive-connector spec: 查看檔案結構, 讀取試算表的指定工作表與範圍,
//! 分段讀取, 關鍵字篩選讀取, 讀取結果附摘要與編號, 讀取結果大小上限, and the
//! modified 對資料夾讀寫內容 / 查看未授權檔案的結構 scenarios).

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;

use agents_core::connector::{ToolError, ToolResult};
use agents_store::DriveFileSource;
use common::*;
use serde_json::{Value, json};

const DOC: &str = "application/vnd.google-apps.document";
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
const BIG_SHEET: &str = "orders-sheet";

async fn call(h: &Harness, tool: &str, args: Value) -> Result<ToolResult, ToolError> {
    h.gdrive
        .connector()
        .call_tool(&spec("agent-a"), tool, args)
        .await
}

async fn ok(h: &Harness, tool: &str, args: Value) -> String {
    call(h, tool, args)
        .await
        .unwrap_or_else(|e| panic!("{tool} failed: {e}"))
        .text
}

async fn allow(h: &Harness, id: &str, mime: &str) {
    h.store
        .add_drive_file(&agent("agent-a"), id, id, mime, DriveFileSource::Picked)
        .await
        .unwrap();
}

fn invalid(r: Result<ToolResult, ToolError>) -> String {
    match r {
        Err(ToolError::InvalidArguments(m)) => m,
        other => panic!("expected InvalidArguments, got {other:?}"),
    }
}

/// Header + `n - 1` order rows (row numbers 1..=n). "王小姐" appears exactly in
/// rows 57, 200 and 400; order ids are A1000 + row.
fn order_rows(n: usize) -> Vec<Vec<String>> {
    let customers = ["陳先生", "林小姐", "張先生", "李太太", "黃先生"];
    let mut out = vec![
        ["日期", "客戶", "品項", "數量", "備註"]
            .map(String::from)
            .to_vec(),
    ];
    for row in 2..=n {
        let customer = if [57, 200, 400].contains(&row) {
            "王小姐"
        } else {
            customers[row % customers.len()]
        };
        out.push(vec![
            "2026-11-02".into(),
            customer.into(),
            format!("A{} 玫瑰花束", 1000 + row),
            ((row % 9) + 1).to_string(),
            "請於下午三點前送達台北市中山區南京東路一段並先電話聯絡收件人確認，卡片內容照附件，若無人簽收請改放管理室並拍照回報".into(),
        ]);
    }
    out
}

fn customer_rows() -> Vec<Vec<String>> {
    rows(&[
        &["客戶編號", "姓名", "電話"],
        &["C001", "陳先生", "0912345678"],
        &["C002", "林小姐", "0922333444"],
    ])
}

fn csv_line(r: &[String]) -> String {
    r.join(",")
}

/// Rendered size of the full sheet as `<n>: <line>\n` chars.
fn rendered_chars(rows: &[Vec<String>]) -> usize {
    rows.iter()
        .enumerate()
        .map(|(i, r)| format!("{}: {}\n", i + 1, csv_line(r)).chars().count())
        .sum()
}

async fn big_orders() -> (Harness, Vec<Vec<String>>) {
    let h = Harness::start_with(|s| s.max_file_bytes = 1 << 20).await;
    h.connect("agent-a", "code-a").await;
    let data = order_rows(558);
    h.mock.add_spreadsheet(
        BIG_SHEET,
        "訂單總表",
        vec![("訂單", data.clone()), ("客戶", customer_rows())],
    );
    allow(&h, BIG_SHEET, SHEET_MIME).await;
    (h, data)
}

fn lines_doc(n: usize) -> String {
    (1..=n)
        .map(|i| format!("第{i}行 會議紀錄內容"))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn doc_harness(lines: usize) -> Harness {
    let h = Harness::start_with(|s| s.max_file_bytes = 1 << 20).await;
    h.connect("agent-a", "code-a").await;
    h.mock
        .add_file("meeting-doc", "會議紀錄", DOC, &lines_doc(lines));
    allow(&h, "meeting-doc", DOC).await;
    h
}

fn row_numbers(text: &str) -> Vec<usize> {
    read_rows(text).into_iter().map(|(n, _)| n).collect()
}

fn body_chars(text: &str) -> usize {
    text.split_once("\n---\n").unwrap().1.chars().count()
}

// ---------------------------------------------------------------- describe

#[tokio::test]
async fn describe_multi_sheet_spreadsheet() {
    let (h, data) = big_orders().await;
    let text = ok(&h, "describe_file", json!({"file_id": BIG_SHEET})).await;
    let v: Value = serde_json::from_str(&text).expect("describe output is JSON");
    assert_eq!(v["kind"], "google_sheet");
    assert_eq!(v["file"]["id"], BIG_SHEET);
    assert_eq!(v["file"]["name"], "訂單總表");
    assert_eq!(v["file"]["modified_time"], DEFAULT_MODIFIED);
    let sheets = v["sheets"].as_array().unwrap();
    assert_eq!(sheets.len(), 2);
    assert_eq!(sheets[0]["title"], "訂單");
    assert_eq!(sheets[0]["rows"], 558);
    assert_eq!(sheets[0]["columns"], 5);
    assert_eq!(sheets[0]["first_row"], json!(data[0]));
    assert_eq!(sheets[1]["title"], "客戶");
    assert_eq!(sheets[1]["rows"], 3);
    assert_eq!(sheets[1]["columns"], 3);
    assert_eq!(sheets[1]["first_row"], json!(["客戶編號", "姓名", "電話"]));
    // No other rows leak.
    assert!(!text.contains("A1057"), "{text}");
    assert!(!text.contains("C001"), "{text}");
}

#[tokio::test]
async fn describe_google_doc_300_lines() {
    let h = doc_harness(300).await;
    let text = ok(&h, "describe_file", json!({"file_id": "meeting-doc"})).await;
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["kind"], "text");
    assert_eq!(v["lines"], 300);
    assert!(v["chars"].as_u64().unwrap() >= lines_doc(300).chars().count() as u64);
    assert_eq!(v["file"]["modified_time"], DEFAULT_MODIFIED);
    assert_eq!(v["file"]["name"], "會議紀錄");
    assert!(!text.contains("會議紀錄內容"), "content leaked: {text}");
}

#[tokio::test]
async fn describe_modified_time_follows_drive() {
    let h = doc_harness(3).await;
    h.mock
        .set_modified("meeting-doc", "2026-12-24T01:02:03.000Z");
    let text = ok(&h, "describe_file", json!({"file_id": "meeting-doc"})).await;
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["file"]["modified_time"], "2026-12-24T01:02:03.000Z");
}

#[tokio::test]
async fn describe_binary_xlsx() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    let body = "PK\u{3}\u{4}binary-xlsx-content";
    h.mock.add_file("report-xlsx", "月報.xlsx", XLSX, body);
    allow(&h, "report-xlsx", XLSX).await;
    let text = ok(&h, "describe_file", json!({"file_id": "report-xlsx"})).await;
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["kind"], "binary");
    assert_eq!(v["size_bytes"], body.len());
    assert!(
        v["note"].as_str().unwrap().contains("download_file"),
        "{text}"
    );
}

#[tokio::test]
async fn describe_large_sheet_over_cap_notes_limit() {
    // Default harness cap is 4096 bytes; the order sheet is far larger.
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock
        .add_spreadsheet(BIG_SHEET, "訂單總表", vec![("訂單", order_rows(558))]);
    allow(&h, BIG_SHEET, SHEET_MIME).await;
    let text = ok(&h, "describe_file", json!({"file_id": BIG_SHEET})).await;
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["sheets"][0]["title"], "訂單");
    assert!(
        v["note"].as_str().unwrap().contains("4096-byte limit"),
        "{text}"
    );
}

#[tokio::test]
async fn describe_folder_is_rejected_without_content_request() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_folder("folder-1", "客戶資料", None);
    allow(&h, "folder-1", FOLDER_MIME).await;
    h.mock.clear_requests();
    for (tool, args) in [
        ("describe_file", json!({"file_id": "folder-1"})),
        ("read_file", json!({"file_id": "folder-1"})),
        (
            "update_file",
            json!({"file_id": "folder-1", "content": "x"}),
        ),
    ] {
        let msg = invalid(call(&h, tool, args).await);
        assert!(
            msg.contains("folder-1") && msg.contains("folder"),
            "{tool}: {msg}"
        );
    }
    assert!(
        h.mock.drive_requests().is_empty(),
        "{:?}",
        h.mock.drive_requests()
    );
}

#[tokio::test]
async fn describe_and_read_unauthorized_make_no_google_request() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_file("secret-doc", "機密", DOC, "內容");
    h.mock.clear_requests();
    for tool in ["describe_file", "read_file"] {
        match call(&h, tool, json!({"file_id": "secret-doc"})).await {
            Err(ToolError::ResourceNotAuthorized(m)) => {
                assert!(m.contains("secret-doc") && m.contains("Google"), "{m}")
            }
            other => panic!("{tool}: expected ResourceNotAuthorized, got {other:?}"),
        }
    }
    assert!(h.mock.requests().is_empty(), "{:?}", h.mock.requests());
}

#[tokio::test]
async fn describe_without_connection_is_not_authorized() {
    let h = Harness::start().await;
    match call(&h, "describe_file", json!({"file_id": "x"})).await {
        Err(ToolError::NotAuthorized(_)) => {}
        other => panic!("expected NotAuthorized, got {other:?}"),
    }
}

// ------------------------------------------------- sheet / range selection

#[tokio::test]
async fn read_named_sheet() {
    let (h, _) = big_orders().await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "sheet": "客戶"}),
    )
    .await;
    let s = read_summary(&text);
    assert!(s.contains("Sheet: 客戶"), "{s}");
    assert!(
        s.contains("訂單") && s.contains("客戶"),
        "all sheet names listed: {s}"
    );
    assert!(s.contains("3 rows in total"), "{s}");
    let body = read_body(&text);
    assert!(body.contains("C001,陳先生,0912345678"), "{body}");
    assert!(!body.contains("玫瑰花束"), "{body}");
}

#[tokio::test]
async fn read_default_is_first_sheet() {
    let (h, _) = big_orders().await;
    let text = ok(&h, "read_file", json!({"file_id": BIG_SHEET, "limit": 3})).await;
    let s = read_summary(&text);
    assert!(s.contains("Sheet: 訂單 (2 sheets: 訂單, 客戶)"), "{s}");
}

#[tokio::test]
async fn read_range_a1_c20() {
    let (h, data) = big_orders().await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "range": "A1:C20"}),
    )
    .await;
    let rows_out = read_rows(&text);
    assert_eq!(rows_out.len(), 20);
    assert_eq!(row_numbers(&text), (1..=20).collect::<Vec<_>>());
    for (n, line) in &rows_out {
        let expect = csv_line(&data[n - 1][..3]);
        assert_eq!(line, &expect, "row {n}");
    }
    assert!(
        read_summary(&text).contains("rows in range A1:C20"),
        "{}",
        read_summary(&text)
    );
}

#[tokio::test]
async fn read_range_on_named_sheet() {
    let (h, _) = big_orders().await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "sheet": "客戶", "range": "A1:B2"}),
    )
    .await;
    assert_eq!(read_body(&text), "客戶編號,姓名\nC001,陳先生");
}

#[tokio::test]
async fn read_unknown_sheet_lists_existing() {
    let (h, _) = big_orders().await;
    let msg = invalid(
        call(
            &h,
            "read_file",
            json!({"file_id": BIG_SHEET, "sheet": "品項"}),
        )
        .await,
    );
    assert!(
        msg.contains("品項") && msg.contains("訂單") && msg.contains("客戶"),
        "{msg}"
    );
}

#[tokio::test]
async fn read_sheet_or_range_on_google_doc_is_invalid() {
    let h = doc_harness(10).await;
    for args in [
        json!({"file_id": "meeting-doc", "sheet": "訂單"}),
        json!({"file_id": "meeting-doc", "range": "A1:B2"}),
    ] {
        let msg = invalid(call(&h, "read_file", args).await);
        assert!(msg.contains("only apply to Google Sheets"), "{msg}");
        assert!(msg.contains("meeting-doc"), "{msg}");
    }
}

#[tokio::test]
async fn read_range_with_bang_is_invalid() {
    let (h, _) = big_orders().await;
    let msg = invalid(
        call(
            &h,
            "read_file",
            json!({"file_id": BIG_SHEET, "range": "客戶!A1:B2"}),
        )
        .await,
    );
    assert!(msg.contains("pass the sheet name as `sheet`"), "{msg}");
}

// ----------------------------------------------------- offset / limit paging

#[tokio::test]
async fn read_sheet_middle_rows_with_header() {
    let (h, data) = big_orders().await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "offset": 200, "limit": 50}),
    )
    .await;
    let nums = row_numbers(&text);
    let mut expect = vec![1];
    expect.extend(200..=249);
    assert_eq!(nums, expect);
    let rows_out = read_rows(&text);
    assert_eq!(rows_out[0].1, csv_line(&data[0]));
    assert_eq!(rows_out[1].1, csv_line(&data[199]));
    let s = read_summary(&text);
    assert!(s.contains("558 rows in total"), "{s}");
    assert!(s.contains("searched rows 200-249 (50)"), "{s}");
    assert!(
        s.contains("returned 51 rows (header row 1 + 200-249)"),
        "{s}"
    );
}

#[tokio::test]
async fn read_text_second_half_from_251() {
    let h = doc_harness(300).await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": "meeting-doc", "offset": 251}),
    )
    .await;
    assert_eq!(row_numbers(&text), (251..=300).collect::<Vec<_>>());
    assert_eq!(read_rows(&text)[0].1, "第251行 會議紀錄內容");
    let s = read_summary(&text);
    assert!(s.contains("300 lines in total"), "{s}");
    assert!(s.contains("searched lines 251-300 (50)"), "{s}");
    assert!(s.contains("returned 50 lines (251-300)"), "{s}");
    assert!(s.contains("File: 會議紀錄 (Google Doc)"), "{s}");
}

#[tokio::test]
async fn read_offset_past_end_returns_nothing_not_error() {
    let h = doc_harness(300).await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": "meeting-doc", "offset": 400}),
    )
    .await;
    let s = read_summary(&text);
    assert!(s.contains("no lines from line 400 on"), "{s}");
    assert!(s.contains("returned 0 lines"), "{s}");
    assert!(read_rows(&text).is_empty());
}

#[tokio::test]
async fn read_range_with_offset_or_limit_is_invalid() {
    let (h, _) = big_orders().await;
    for extra in [json!({"offset": 2}), json!({"limit": 2})] {
        let mut args = json!({"file_id": BIG_SHEET, "range": "A1:B5"});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let msg = invalid(call(&h, "read_file", args).await);
        assert!(
            msg.contains("`range` cannot be combined with `offset`/`limit`"),
            "{msg}"
        );
    }
}

// ------------------------------------------------------- argument validation

#[tokio::test]
async fn invalid_arguments_rejected_before_any_google_request() {
    // Even for a file the agent cannot access, nothing reaches Google.
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    h.mock.clear_requests();
    let kw = "`match` needs one or more non-empty keywords";
    let cases = [
        (
            json!({"file_id": "nope", "range": "訂單!A1:B2"}),
            "pass the sheet name as `sheet`",
        ),
        (
            json!({"file_id": "nope", "range": "A1:B2", "offset": 1}),
            "cannot be combined",
        ),
        (
            json!({"file_id": "nope", "offset": 0}),
            "`offset` must be at least 1",
        ),
        (
            json!({"file_id": "nope", "limit": 0}),
            "`limit` must be at least 1",
        ),
        (json!({"file_id": "nope", "match": []}), kw),
        (json!({"file_id": "nope", "match": [""]}), kw),
        (json!({"file_id": "nope", "match": ""}), kw),
        (json!({"file_id": "nope", "range": "  "}), ""),
        (json!({"file_id": "nope", "sheet": ""}), ""),
        (json!({"file_id": "nope", "sheet": "  "}), ""),
    ];
    for (args, needle) in cases {
        let msg = invalid(call(&h, "read_file", args.clone()).await);
        assert!(msg.contains(needle), "{args}: {msg}");
    }
    assert!(h.mock.requests().is_empty(), "{:?}", h.mock.requests());
}

#[tokio::test]
async fn unknown_fields_are_rejected() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    invalid(call(&h, "read_file", json!({"file_id": "x", "colour": "red"})).await);
}

// ---------------------------------------------------------- match filtering

#[tokio::test]
async fn match_customer_name_with_header() {
    let (h, data) = big_orders().await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "match": ["王小姐"]}),
    )
    .await;
    assert_eq!(row_numbers(&text), vec![1, 57, 200, 400]);
    let rows_out = read_rows(&text);
    assert_eq!(rows_out[1].1, csv_line(&data[56]));
    let s = read_summary(&text);
    assert!(s.contains("558 rows in total"), "{s}");
    assert!(s.contains("3 rows match \"王小姐\""), "{s}");
    assert!(s.contains("returned 4 rows (header row 1 + 57-400)"), "{s}");
}

#[tokio::test]
async fn match_accepts_single_string() {
    let (h, _) = big_orders().await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "match": "王小姐"}),
    )
    .await;
    assert_eq!(row_numbers(&text), vec![1, 57, 200, 400]);
}

#[tokio::test]
async fn match_multiple_keywords_case_insensitive() {
    let (h, _) = big_orders().await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "match": ["A1023", "a1024"]}),
    )
    .await;
    // Order id A1000 + row => rows 23 and 24.
    assert_eq!(row_numbers(&text), vec![1, 23, 24]);
    let s = read_summary(&text);
    assert!(s.contains("2 rows match \"A1023\" or \"a1024\""), "{s}");
}

#[tokio::test]
async fn match_single_row_is_singular() {
    let (h, _) = big_orders().await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "match": ["A1023"]}),
    )
    .await;
    assert!(
        read_summary(&text).contains("1 row matches \"A1023\""),
        "{}",
        read_summary(&text)
    );
}

#[tokio::test]
async fn match_spans_whole_row_not_just_one_cell() {
    let (h, _) = big_orders().await;
    // One keyword hits the 品項 cell, the other the 客戶 cell.
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "match": ["a1057", "王小姐"]}),
    )
    .await;
    assert_eq!(row_numbers(&text), vec![1, 57, 200, 400]);
}

#[tokio::test]
async fn match_no_rows_is_not_an_error() {
    let (h, data) = big_orders().await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "match": ["不存在的客戶"]}),
    )
    .await;
    let s = read_summary(&text);
    assert!(s.contains("558 rows in total"), "{s}");
    assert!(s.contains("0 rows match \"不存在的客戶\""), "{s}");
    // Sheets still get the header row.
    assert_eq!(read_rows(&text), vec![(1, csv_line(&data[0]))]);
}

#[tokio::test]
async fn match_within_offset_window() {
    let (h, _) = big_orders().await;
    // 王小姐 rows are 57, 200, 400; searching rows 100-299 finds only 200.
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "match": ["王小姐"], "offset": 100, "limit": 200}),
    )
    .await;
    assert_eq!(row_numbers(&text), vec![1, 200]);
    let s = read_summary(&text);
    assert!(s.contains("searched rows 100-299 (200)"), "{s}");
    assert!(s.contains("1 row matches"), "{s}");
}

#[tokio::test]
async fn match_within_range() {
    let (h, _) = big_orders().await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "range": "A1:C100", "match": ["王小姐"]}),
    )
    .await;
    // Only row 57 is inside the range; header = first row of range.
    assert_eq!(row_numbers(&text), vec![1, 57]);
}

#[tokio::test]
async fn match_on_text_file_has_no_header() {
    let h = doc_harness(300).await;
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": "meeting-doc", "match": ["第150行"]}),
    )
    .await;
    assert_eq!(row_numbers(&text), vec![150]);
    let s = read_summary(&text);
    assert!(s.contains("1 line matches \"第150行\""), "{s}");
    assert!(s.contains("returned 1 line (150-150)"), "{s}");
}

// ------------------------------------------------------------ summary format

#[tokio::test]
async fn read_small_sheet_fully_with_summary() {
    let h = Harness::start_with(|s| s.max_file_bytes = 1 << 20).await;
    h.connect("agent-a", "code-a").await;
    h.mock
        .add_spreadsheet("small", "客戶名單", vec![("名單", order_rows(99))]);
    allow(&h, "small", SHEET_MIME).await;
    let text = ok(&h, "read_file", json!({"file_id": "small"})).await;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        format!("File: 客戶名單 (Google Sheet) · modified {DEFAULT_MODIFIED}")
    );
    assert_eq!(lines[1], "Sheet: 名單 (1 sheet: 名單)");
    let s = read_summary(&text);
    assert!(s.contains("99 rows in total"), "{s}");
    assert!(s.contains("returned 99 rows (1-99)"), "{s}");
    assert!(!s.contains("Truncated"), "{s}");
    assert_eq!(row_numbers(&text), (1..=99).collect::<Vec<_>>());
    assert_eq!(read_rows(&text)[0].1, "日期,客戶,品項,數量,備註");
}

#[tokio::test]
async fn read_doc_summary_shows_modified_time() {
    let h = doc_harness(5).await;
    h.mock
        .set_modified("meeting-doc", "2026-12-01T00:00:00.000Z");
    let text = ok(&h, "read_file", json!({"file_id": "meeting-doc"})).await;
    assert_eq!(
        text.lines().next().unwrap(),
        "File: 會議紀錄 (Google Doc) · modified 2026-12-01T00:00:00.000Z"
    );
    assert!(read_summary(&text).contains("5 lines in total"));
    assert!(read_summary(&text).contains("returned 5 lines (1-5)"));
}

#[tokio::test]
async fn read_singular_row_and_line() {
    let h = Harness::start_with(|s| s.max_file_bytes = 1 << 20).await;
    h.connect("agent-a", "code-a").await;
    h.mock
        .add_spreadsheet("one", "單列", vec![("S", rows(&[&["a", "b"]]))]);
    allow(&h, "one", SHEET_MIME).await;
    h.mock.add_file("one-doc", "單行", DOC, "只有一行");
    allow(&h, "one-doc", DOC).await;
    let s = ok(&h, "read_file", json!({"file_id": "one"})).await;
    assert!(read_summary(&s).contains("1 row in total"), "{s}");
    assert!(read_summary(&s).contains("returned 1 row (1-1)"), "{s}");
    let d = ok(&h, "read_file", json!({"file_id": "one-doc"})).await;
    assert!(read_summary(&d).contains("1 line in total"), "{d}");
}

#[tokio::test]
async fn csv_quoting_and_newlines_in_cells() {
    let h = Harness::start_with(|s| s.max_file_bytes = 1 << 20).await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_spreadsheet(
        "tricky",
        "特殊",
        vec![(
            "S",
            vec![
                vec!["名稱".into(), "備註".into()],
                vec!["花,束".into(), "他說\"好\"".into()],
                vec!["第一行\n第二行".into(), " 前後空白 ".into()],
            ],
        )],
    );
    allow(&h, "tricky", SHEET_MIME).await;
    let text = ok(&h, "read_file", json!({"file_id": "tricky"})).await;
    let r = read_rows(&text);
    assert_eq!(r[0], (1, "名稱,備註".into()));
    assert_eq!(r[1], (2, "\"花,束\",\"他說\"\"好\"\"\"".into()));
    assert_eq!(r[2], (3, "第一行\\n第二行,\" 前後空白 \"".into()));
}

// ----------------------------------------------------------------- the cap

#[tokio::test]
async fn whole_large_sheet_is_truncated_at_20000() {
    let (h, data) = big_orders().await;
    let total = rendered_chars(&data);
    assert!(total > 45_000, "fixture should be ~51k chars, was {total}");
    let text = ok(&h, "read_file", json!({"file_id": BIG_SHEET})).await;
    let n_chars = body_chars(&text);
    assert!(n_chars <= 20_000, "{n_chars}");
    assert!(n_chars > 19_000, "should fill close to the cap: {n_chars}");
    let nums = row_numbers(&text);
    assert_eq!(nums[0], 1);
    // Whole consecutive rows only.
    assert_eq!(nums, (1..=*nums.last().unwrap()).collect::<Vec<_>>());
    let next = nums.last().unwrap() + 1;
    let s = read_summary(&text);
    assert!(s.contains("558 rows in total"), "{s}");
    assert!(
        s.contains("Truncated at the 20000-character read limit"),
        "{s}"
    );
    assert!(
        s.contains(&format!(
            "the next part starts at row {next} (offset={next})"
        )),
        "{s}"
    );
    assert!(
        s.contains("match") && s.contains("offset") && s.contains("gdrive_download_file"),
        "{s}"
    );
    // Following the hint continues exactly where it stopped.
    let text2 = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "offset": next}),
    )
    .await;
    assert_eq!(row_numbers(&text2)[..2], [1, next]);
    // Last returned row is complete.
    let last = read_rows(&text).last().unwrap().1.clone();
    assert_eq!(last, csv_line(&data[nums.last().unwrap() - 1]));
}

#[tokio::test]
async fn filter_exceeding_cap_reports_match_total_and_next() {
    let h = Harness::start_with(|s| {
        s.max_file_bytes = 1 << 20;
        s.max_read_chars = 600;
    })
    .await;
    h.connect("agent-a", "code-a").await;
    h.mock
        .add_spreadsheet(BIG_SHEET, "訂單總表", vec![("訂單", order_rows(558))]);
    allow(&h, BIG_SHEET, SHEET_MIME).await;
    // Every data row contains 玫瑰花束.
    let text = ok(
        &h,
        "read_file",
        json!({"file_id": BIG_SHEET, "match": ["玫瑰花束"]}),
    )
    .await;
    let s = read_summary(&text);
    assert!(s.contains("557 rows match \"玫瑰花束\""), "{s}");
    assert!(
        s.contains("Truncated at the 600-character read limit"),
        "{s}"
    );
    assert!(s.contains("with the same match"), "{s}");
    let nums = row_numbers(&text);
    assert_eq!(nums[0], 1);
    let next = nums.last().unwrap() + 1;
    assert!(s.contains(&format!("offset={next}")), "{s}");
    assert!(body_chars(&text) <= 600, "{}", body_chars(&text));
}

#[tokio::test]
async fn cap_returns_first_data_row_even_if_oversized() {
    // Cap smaller than header + one row: the first data row is still returned.
    let h = Harness::start_with(|s| {
        s.max_file_bytes = 1 << 20;
        s.max_read_chars = 20;
    })
    .await;
    h.connect("agent-a", "code-a").await;
    h.mock
        .add_spreadsheet(BIG_SHEET, "訂單總表", vec![("訂單", order_rows(100))]);
    allow(&h, BIG_SHEET, SHEET_MIME).await;
    let text = ok(&h, "read_file", json!({"file_id": BIG_SHEET, "offset": 50})).await;
    let nums = row_numbers(&text);
    assert!(nums.contains(&50), "{nums:?}");
    let s = read_summary(&text);
    assert!(s.contains("Truncated") || s.contains("Note:"), "{s}");
}

#[tokio::test]
async fn long_text_file_truncates_by_lines() {
    let h = Harness::start_with(|s| {
        s.max_file_bytes = 1 << 20;
        s.max_read_chars = 100;
    })
    .await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_file("long-doc", "長文件", DOC, &lines_doc(300));
    allow(&h, "long-doc", DOC).await;
    let text = ok(&h, "read_file", json!({"file_id": "long-doc"})).await;
    let nums = row_numbers(&text);
    assert_eq!(nums[0], 1);
    let next = nums.last().unwrap() + 1;
    assert!(next < 300);
    let s = read_summary(&text);
    assert!(s.contains("300 lines in total"), "{s}");
    assert!(
        s.contains("Truncated at the 100-character read limit"),
        "{s}"
    );
    assert!(
        s.contains(&format!(
            "the next part starts at line {next} (offset={next}"
        )),
        "{s}"
    );
}

#[tokio::test]
async fn download_tool_has_no_read_parameters() {
    // The platform-level download needs a sandbox, so check the contract via
    // the tool list: download stays registered and has no read-limit params.
    let h = Harness::start().await;
    let tools = h.gdrive.tools();
    let dl = tools
        .iter()
        .find(|t| t.name() == "gdrive_download_file")
        .expect("download tool present");
    let schema = dl.definition()["input_schema"].to_string();
    assert!(
        !schema.contains("offset") && !schema.contains("match"),
        "{schema}"
    );
}

// -------------------------------------------------------------- tool surface

#[tokio::test]
async fn tool_surface_lists_describe_and_documents_read_limit() {
    let h = Harness::start().await;
    let tools = h.gdrive.tools();
    let names: Vec<String> = tools.iter().map(|t| t.name().to_owned()).collect();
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
    let read = tools
        .iter()
        .find(|t| t.name() == "gdrive_read_file")
        .unwrap();
    let def = read.definition();
    let d = def["description"].as_str().unwrap();
    assert!(d.contains("20000-character"), "{d}");
    for kw in ["describe_file", "match", "download_file"] {
        assert!(d.contains(kw), "description lacks {kw}: {d}");
    }
    let props = def["input_schema"]["properties"].clone();
    for p in ["file_id", "sheet", "range", "offset", "limit", "match"] {
        assert!(props.get(p).is_some(), "schema lacks {p}");
    }
}

// -------------------------------------------------------- Sheets API disabled

#[tokio::test]
async fn sheets_api_disabled_gives_clear_error() {
    let (h, _) = big_orders().await;
    h.mock.set_sheets_disabled(true);
    for (tool, args) in [
        ("read_file", json!({"file_id": BIG_SHEET})),
        ("describe_file", json!({"file_id": BIG_SHEET})),
    ] {
        match call(&h, tool, args).await {
            Err(ToolError::Other(m)) => {
                assert!(
                    m.contains("Google Sheets API") && m.contains("SERVICE_DISABLED"),
                    "{tool}: {m}"
                );
                assert!(m.contains("platform has not enabled"), "{tool}: {m}");
            }
            other => panic!("{tool}: expected Other, got {other:?}"),
        }
    }
    // No CSV fallback via Drive export.
    assert!(
        h.mock
            .requests()
            .iter()
            .all(|r| !r.path.contains("export") && !r.query.contains("alt=media")),
        "{:?}",
        h.mock.requests()
    );
}

#[tokio::test]
async fn sheets_disabled_does_not_affect_docs() {
    let h = doc_harness(5).await;
    h.mock.set_sheets_disabled(true);
    let text = ok(&h, "read_file", json!({"file_id": "meeting-doc"})).await;
    assert!(read_summary(&text).contains("5 lines in total"));
}
