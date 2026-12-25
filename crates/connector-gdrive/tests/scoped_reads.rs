//! gdrive-scoped-reads tasks 3.1, 4.1-4.3: spreadsheet reads through the
//! Sheets API, `read_file` scoping parameters and summary, and
//! `describe_file`, against the mock Google of `tests/common`.

mod common;

use agents_core::AgentId;
use agents_core::connector::{ToolError, ToolResult};
use agents_store::DriveFileSource;
#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use common::*;
use serde_json::{Value, json};

const DOC: &str = "application/vnd.google-apps.document";
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

async fn call(h: &Harness, tool: &str, args: Value) -> Result<ToolResult, ToolError> {
    h.gdrive
        .connector()
        .call_tool(&spec("agent-a"), tool, args)
        .await
}

async fn read(h: &Harness, args: Value) -> String {
    match call(h, "read_file", args.clone()).await {
        Ok(r) => r.text,
        Err(e) => panic!("read_file {args} failed: {e:?}"),
    }
}

async fn read_err(h: &Harness, args: Value) -> ToolError {
    match call(h, "read_file", args.clone()).await {
        Ok(r) => panic!("read_file {args} succeeded: {}", r.text),
        Err(e) => e,
    }
}

async fn describe(h: &Harness, id: &str) -> Value {
    let out = call(h, "describe_file", json!({ "file_id": id }))
        .await
        .unwrap_or_else(|e| panic!("describe_file {id}: {e:?}"));
    serde_json::from_str(&out.text).unwrap()
}

async fn allow(h: &Harness, id: &str, name: &str, mime: &str) {
    let a: AgentId = agent("agent-a");
    h.store
        .add_drive_file(&a, id, name, mime, DriveFileSource::Picked)
        .await
        .unwrap();
}

/// 558 rows (header + 557 orders), about 51k characters; rows 57, 300 and
/// 512 are 王小姐's, every order number is `A<1000 + row>`.
fn orders() -> Vec<Vec<String>> {
    let mut v = rows(&[&["日期", "客戶", "品項", "數量", "備註"]]);
    for n in 2..=558 {
        let customer = match n {
            57 | 300 | 512 => "王小姐".to_owned(),
            _ => format!("客戶{n:03}"),
        };
        v.push(vec![
            format!("2026-11-{:02}", n % 28 + 1),
            customer,
            format!("A{} 玫瑰花束", 1000 + n),
            (n % 7 + 1).to_string(),
            "請於下午三點前送達，附卡片與緞帶，包裝用牛皮紙；若收件人不在請改送管理室並以簡訊\
             通知訂購人，謝謝您的配合與耐心"
                .into(),
        ]);
    }
    v
}

fn customers() -> Vec<Vec<String>> {
    rows(&[
        &["客戶", "電話", "地址"],
        &["王小姐", "0912", "台北"],
        &["李先生", "0933", "台中"],
    ])
}

/// agent-a connected (1 MiB file cap) with the orders spreadsheet
/// (`訂單`, `客戶`), a Google Doc of 300 lines, a text file, an xlsx and a
/// folder in its allow-list.
async fn connected() -> Harness {
    let h = Harness::start_with(|s| s.max_file_bytes = 1 << 20).await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_spreadsheet(
        "orders",
        "訂單總表",
        vec![("訂單", orders()), ("客戶", customers())],
    );
    allow(&h, "orders", "訂單總表", SHEET_MIME).await;
    let doc: Vec<String> = (1..=300).map(|n| format!("第 {n} 行")).collect();
    h.mock.add_file("doc-300", "會議紀錄", DOC, &doc.join("\n"));
    h.mock.set_modified("doc-300", "2026-11-17T09:00:00.000Z");
    allow(&h, "doc-300", "會議紀錄", DOC).await;
    h.mock
        .add_file("txt-1", "notes.txt", "text/plain", "alpha\r\nBeta\ngamma\n");
    allow(&h, "txt-1", "notes.txt", "text/plain").await;
    h.mock.add_file("xlsx-1", "報價.xlsx", XLSX, "PK-binary");
    allow(&h, "xlsx-1", "報價.xlsx", XLSX).await;
    h.mock.add_folder("folder-1", "Reports", None);
    allow(&h, "folder-1", "Reports", FOLDER_MIME).await;
    h.mock.add_file("unpicked", "Private", SHEET_MIME, "x,y");
    h.mock.clear_requests();
    h
}

fn numbers(text: &str) -> Vec<usize> {
    read_rows(text).into_iter().map(|(n, _)| n).collect()
}

fn invalid(e: ToolError) -> String {
    match e {
        ToolError::InvalidArguments(m) => m,
        other => panic!("expected invalid arguments, got {other:?}"),
    }
}

// ------------------------------------------------------- 3.1 Sheets API

#[tokio::test]
async fn sheet_reads_use_spreadsheets_get_and_formatted_values() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "orders", "match": "王小姐" })).await;
    assert_eq!(numbers(&out), [1, 57, 300, 512]);
    let sheets = h.mock.sheets_requests();
    assert_eq!(sheets.len(), 2, "{sheets:?}");
    assert!(sheets[0].path.ends_with("/sheets/v4/spreadsheets/orders"));
    assert_eq!(
        sheets[0].query_map()["fields"],
        "sheets.properties(title,index)"
    );
    assert!(sheets[1].path.contains("/spreadsheets/orders/values/"));
    let q = sheets[1].query_map();
    assert_eq!(q["valueRenderOption"], "FORMATTED_VALUE");
    assert_eq!(q["majorDimension"], "ROWS");
    // Same credential as Drive, and no CSV export.
    for r in h.mock.drive_requests() {
        assert_eq!(r.auth.as_deref(), Some("Bearer ya29.ACCESS-1"), "{r:?}");
        assert!(!r.path.ends_with("/export"), "{r:?}");
    }
}

#[tokio::test]
async fn sheet_names_with_spaces_and_quotes_are_escaped() {
    let h = connected().await;
    h.mock.add_spreadsheet(
        "odd",
        "Odd",
        vec![
            ("First", rows(&[&["x"]])),
            ("Bob's sheet", rows(&[&["名稱"], &["Bob"]])),
            ("a!b", rows(&[&["h"], &["bang"]])),
        ],
    );
    allow(&h, "odd", "Odd", SHEET_MIME).await;
    let out = read(&h, json!({ "file_id": "odd", "sheet": "Bob's sheet" })).await;
    assert_eq!(read_body(&out), "名稱\nBob");
    assert!(
        out.contains("Sheet: Bob's sheet (3 sheets: First, Bob's sheet, a!b)"),
        "{out}"
    );
    let out = read(
        &h,
        json!({ "file_id": "odd", "sheet": "a!b", "range": "A2:A2" }),
    )
    .await;
    assert_eq!(read_rows(&out), [(2, "bang".to_owned())]);
}

#[tokio::test]
async fn missing_sheet_lists_the_existing_ones() {
    let h = connected().await;
    let e = read_err(&h, json!({ "file_id": "orders", "sheet": "品項" })).await;
    let m = invalid(e);
    assert!(m.contains("品項") && m.contains("訂單, 客戶"), "{m}");
    // Only the sheet list was fetched.
    assert_eq!(h.mock.sheets_requests().len(), 1);
}

#[tokio::test]
async fn sheets_api_disabled_is_a_clear_error_without_csv_fallback() {
    let h = connected().await;
    h.mock.set_sheets_disabled(true);
    for e in [
        read_err(&h, json!({ "file_id": "orders" })).await,
        call(&h, "describe_file", json!({ "file_id": "orders" }))
            .await
            .unwrap_err(),
    ] {
        let ToolError::Other(m) = e else {
            panic!("{e:?}")
        };
        assert!(
            m.contains("not enabled the Google Sheets API") && m.contains("SERVICE_DISABLED"),
            "{m}"
        );
        assert!(!m.contains("ya29."), "{m}");
    }
    assert!(
        !h.mock
            .drive_requests()
            .iter()
            .any(|r| r.path.ends_with("/export")),
        "no silent CSV export fallback"
    );
    // Text files are unaffected.
    assert_eq!(
        read_body(&read(&h, json!({ "file_id": "txt-1" })).await),
        "alpha\nBeta\ngamma"
    );
}

#[tokio::test]
async fn sheet_values_over_the_file_cap_are_an_error() {
    let h = Harness::start_with(|s| s.max_file_bytes = 10_000).await;
    h.connect("agent-a", "code-a").await;
    h.mock
        .add_spreadsheet("big", "Big", vec![("訂單", orders())]);
    allow(&h, "big", "Big", SHEET_MIME).await;
    let e = read_err(&h, json!({ "file_id": "big" })).await;
    let ToolError::Other(m) = e else {
        panic!("{e:?}")
    };
    assert!(m.contains("10000-byte limit"), "{m}");
    // A narrow range fits.
    let out = read(&h, json!({ "file_id": "big", "range": "A1:B3" })).await;
    assert_eq!(numbers(&out), [1, 2, 3]);
}

// ------------------------------------------- 4.1 read_file sheet/range/...

#[tokio::test]
async fn default_read_is_the_first_sheet_and_names_all_sheets() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "orders", "limit": 2 })).await;
    assert!(
        out.starts_with(
            "File: 訂單總表 (Google Sheet) · modified 2026-11-01T08:30:00.000Z\n\
             Sheet: 訂單 (2 sheets: 訂單, 客戶)\n"
        ),
        "{out}"
    );
    assert_eq!(
        read_rows(&out)[0],
        (1, "日期,客戶,品項,數量,備註".to_owned())
    );
    let values = h.mock.sheets_requests().pop().unwrap();
    let last = values.path.rsplit('/').next().unwrap();
    assert_eq!(
        url::form_urlencoded::parse(format!("x={last}").as_bytes())
            .next()
            .unwrap()
            .1,
        "'訂單'"
    );
}

#[tokio::test]
async fn explicit_sheet_reads_that_sheet() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "orders", "sheet": "客戶" })).await;
    assert_eq!(
        read_body(&out),
        "客戶,電話,地址\n王小姐,0912,台北\n李先生,0933,台中"
    );
    let summary = read_summary(&out);
    assert!(
        summary.contains("File: 訂單總表 (Google Sheet) · modified 2026-11-01T08:30:00.000Z"),
        "{summary}"
    );
    assert!(
        summary.contains("Sheet: 客戶 (2 sheets: 訂單, 客戶)"),
        "{summary}"
    );
    assert!(
        summary.contains("3 rows in total; returned 3 rows (1-3)"),
        "{summary}"
    );
}

#[tokio::test]
async fn range_returns_only_those_columns_and_rows() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "orders", "range": "A1:C20" })).await;
    let rows = read_rows(&out);
    assert_eq!(
        rows.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
        (1..=20).collect::<Vec<_>>()
    );
    assert_eq!(rows[0].1, "日期,客戶,品項");
    assert!(rows.iter().all(|(_, l)| l.split(',').count() == 3), "{out}");
    assert!(
        read_summary(&out).contains("20 rows in range A1:C20"),
        "{out}"
    );
    // A range not starting at row 1 keeps sheet row numbers; its first
    // row is the header.
    let out = read(
        &h,
        json!({ "file_id": "orders", "range": "B5:B9", "match": "客戶008" }),
    )
    .await;
    assert_eq!(
        read_rows(&out),
        [(5, "客戶005".to_owned()), (8, "客戶008".to_owned())]
    );
    assert!(out.contains("(header row 5 + 8-8)"), "{out}");
    let range = h.mock.sheets_requests().pop().unwrap();
    assert!(range.path.ends_with("!B5:B9"), "{}", range.path);
}

#[tokio::test]
async fn sheet_only_parameters_on_a_doc_are_invalid() {
    let h = connected().await;
    for args in [
        json!({ "file_id": "doc-300", "sheet": "訂單" }),
        json!({ "file_id": "doc-300", "range": "A1:B2" }),
        json!({ "file_id": "txt-1", "range": "A1:B2" }),
    ] {
        let m = invalid(read_err(&h, args).await);
        assert!(m.contains("only apply to Google Sheets"), "{m}");
    }
    assert!(h.mock.sheets_requests().is_empty());
    assert!(
        !h.mock
            .drive_requests()
            .iter()
            .any(|r| r.path.ends_with("/export")
                || r.query_map().get("alt").map(String::as_str) == Some("media")),
        "content never fetched"
    );
}

#[tokio::test]
async fn bad_parameters_are_refused_before_any_google_request() {
    let h = connected().await;
    for (args, needle) in [
        (
            json!({ "file_id": "orders", "range": "A1:C9", "offset": 2 }),
            "cannot be combined",
        ),
        (
            json!({ "file_id": "orders", "range": "A1:C9", "limit": 2 }),
            "cannot be combined",
        ),
        (
            json!({ "file_id": "orders", "range": "訂單!A1:C9" }),
            "pass the sheet name as `sheet`",
        ),
        (json!({ "file_id": "orders", "offset": 0 }), "at least 1"),
        (json!({ "file_id": "orders", "limit": 0 }), "at least 1"),
        (json!({ "file_id": "orders", "offset": -3 }), ""),
        (json!({ "file_id": "orders", "match": [] }), "keyword"),
        (json!({ "file_id": "orders", "match": [""] }), "keyword"),
        (json!({ "file_id": "orders", "match": 5 }), ""),
        (json!({ "file_id": "orders", "range": " " }), "A1"),
        (json!({ "file_id": "orders", "sheet": "" }), "sheet"),
        (json!({ "file_id": "orders", "bogus": 1 }), ""),
        // Even for a file the agent may not read.
        (
            json!({ "file_id": "unpicked", "range": "A1", "offset": 1 }),
            "cannot be combined",
        ),
    ] {
        let m = invalid(read_err(&h, args.clone()).await);
        assert!(m.contains(needle), "{args}: {m}");
    }
    assert!(h.mock.requests().is_empty(), "{:?}", h.mock.requests());
}

#[tokio::test]
async fn offset_and_limit_return_the_window_plus_header() {
    let h = connected().await;
    let out = read(
        &h,
        json!({ "file_id": "orders", "offset": 200, "limit": 50 }),
    )
    .await;
    let mut want = vec![1];
    want.extend(200..250);
    assert_eq!(numbers(&out), want);
    assert!(
        read_summary(&out).contains(
            "558 rows in total; searched rows 200-249 (50); returned 51 rows (header row 1 + \
             200-249)"
        ),
        "{out}"
    );
}

#[tokio::test]
async fn doc_lines_from_an_offset_to_the_end() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "doc-300", "offset": 251 })).await;
    assert_eq!(numbers(&out), (251..=300).collect::<Vec<_>>());
    assert_eq!(read_rows(&out)[0].1, "第 251 行");
    assert!(
        read_summary(&out).contains(
            "300 lines in total; searched lines 251-300 (50); returned 50 lines (251-300)"
        ),
        "{out}"
    );
    assert!(
        out.starts_with("File: 會議紀錄 (Google Doc) · modified 2026-11-17T09:00:00.000Z\n"),
        "{out}"
    );
}

#[tokio::test]
async fn match_keywords_string_or_array_case_insensitive() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "orders", "match": "王小姐" })).await;
    assert!(
        read_summary(&out).contains(
            "558 rows in total; 3 rows match \"王小姐\"; returned 4 rows (header row 1 + \
             57-512)"
        ),
        "{out}"
    );
    let out = read(
        &h,
        json!({ "file_id": "orders", "match": ["A1023", "a1024"] }),
    )
    .await;
    assert_eq!(numbers(&out), [1, 23, 24]);
    // Text lines too, no header.
    let out = read(&h, json!({ "file_id": "txt-1", "match": ["BETA"] })).await;
    assert_eq!(read_rows(&out), [(2, "Beta".to_owned())]);
}

#[tokio::test]
async fn no_match_is_a_result_with_the_header() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "orders", "match": "nobody" })).await;
    assert_eq!(numbers(&out), [1]);
    assert!(
        read_summary(&out).contains("558 rows in total; 0 rows match \"nobody\""),
        "{out}"
    );
}

// tool-call-efficiency 1.2: a zero-match read ends its summary with the next
// step (locate by a narrow column, then read those rows), not a whole read.
#[tokio::test]
async fn no_match_suggests_locating_by_column_before_reading_rows() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "orders", "match": ["幼貓"] })).await;
    assert_eq!(numbers(&out), [1]);
    let summary = read_summary(&out);
    assert!(summary.contains("0 rows match \"幼貓\""), "{out}");
    for part in [
        "No row matched",
        "together with a range",
        "range B:B",
        "offset/limit",
        "Do not read the whole sheet",
    ] {
        assert!(summary.contains(part), "{part}: {out}");
    }
    // A match that finds rows carries no hint; neither does a doc with a hit.
    let out = read(
        &h,
        json!({ "file_id": "orders", "match": "nobody-at-all-x" }),
    )
    .await;
    assert!(out.contains("No row matched"), "{out}");
    let out = read(&h, json!({ "file_id": "txt-1", "match": ["BETA"] })).await;
    assert!(!out.contains("matched."), "{out}");
    let out = read(&h, json!({ "file_id": "txt-1", "match": ["zzz"] })).await;
    assert!(out.contains("No line matched"), "{out}");
    assert!(!out.contains("range B:B"), "{out}");
}

#[tokio::test]
async fn whole_large_sheet_is_truncated_at_the_read_limit() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "orders" })).await;
    let rows = read_rows(&out);
    let body: usize = rows
        .iter()
        .map(|(n, l)| format!("{n}: {l}\n").chars().count())
        .sum();
    assert!(body <= 20_000, "{body}");
    assert!(body > 18_000, "fills the limit: {body}");
    let last = rows.last().unwrap().0;
    let next = last + 1;
    let summary = read_summary(&out);
    assert!(summary.contains("558 rows in total"), "{summary}");
    assert!(
        summary.contains(&format!(
            "Truncated at the 20000-character read limit: the next part starts at row {next}"
        )),
        "{summary}"
    );
    assert!(
        summary.contains("match") && summary.contains("gdrive_download_file"),
        "{summary}"
    );
    // The next part continues there, with the header.
    let more = read(&h, json!({ "file_id": "orders", "offset": next })).await;
    assert_eq!(&numbers(&more)[..2], [1, next]);
}

#[tokio::test]
async fn broad_match_is_capped_with_count_and_next_start() {
    let h = connected().await;
    let out = read(&h, json!({ "file_id": "orders", "match": "2026" })).await;
    let summary = read_summary(&out);
    assert!(summary.contains("557 rows match \"2026\""), "{summary}");
    let next = numbers(&out).last().unwrap() + 1;
    assert!(
        summary.contains(&format!("(offset={next} with the same match)")),
        "{summary}"
    );
}

#[tokio::test]
async fn small_read_limit_from_settings_applies() {
    let h = Harness::start_with(|s| {
        s.max_file_bytes = 1 << 20;
        s.max_read_chars = 100;
    })
    .await;
    h.connect("agent-a", "code-a").await;
    let text: String = (1..=50).map(|n| format!("line {n}\n")).collect();
    h.mock.add_file("t", "t.txt", "text/plain", &text);
    allow(&h, "t", "t.txt", "text/plain").await;
    let out = read(&h, json!({ "file_id": "t" })).await;
    // "N: line N\n" is 11-12 chars: 9 of them fit in 100.
    assert_eq!(numbers(&out), (1..=9).collect::<Vec<_>>());
    assert!(out.contains("100-character read limit"), "{out}");
    let defs = h.gdrive.connector().tools();
    let read_def = defs.iter().find(|d| d.name == "read_file").unwrap();
    assert!(read_def.description.contains("100-character"));
}

// ---------------------------------------------------- 4.2 describe_file

#[tokio::test]
async fn describe_spreadsheet_lists_sheets_with_counts_and_first_rows() {
    let h = connected().await;
    let v = describe(&h, "orders").await;
    assert_eq!(v["file"]["name"], "訂單總表");
    assert_eq!(v["file"]["mime_type"], SHEET_MIME);
    assert_eq!(v["file"]["modified_time"], DEFAULT_MODIFIED);
    assert_eq!(v["kind"], "google_sheet");
    assert_eq!(
        v["sheets"],
        json!([
            { "title": "訂單", "rows": 558, "columns": 5,
              "first_row": ["日期", "客戶", "品項", "數量", "備註"] },
            { "title": "客戶", "rows": 3, "columns": 3,
              "first_row": ["客戶", "電話", "地址"] },
        ])
    );
    let text = v.to_string();
    assert!(
        !text.contains("王小姐") && !text.contains("A1002"),
        "{text}"
    );
    // Titles once, then every sheet's values in one batchGet.
    let reqs = h.mock.sheets_requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[1].path.ends_with("/values:batchGet"),
        "{}",
        reqs[1].path
    );
    let ranges: Vec<String> = url::form_urlencoded::parse(reqs[1].query.as_bytes())
        .filter(|(k, _)| k == "ranges")
        .map(|(_, v)| v.into_owned())
        .collect();
    assert_eq!(ranges, ["'訂單'", "'客戶'"]);
}

#[tokio::test]
async fn describe_spreadsheet_over_the_cap_gives_names_only() {
    let h = Harness::start_with(|s| s.max_file_bytes = 20_000).await;
    h.connect("agent-a", "code-a").await;
    h.mock.add_spreadsheet(
        "big",
        "Big",
        vec![("訂單", orders()), ("客戶", customers())],
    );
    allow(&h, "big", "Big", SHEET_MIME).await;
    let v = describe(&h, "big").await;
    assert_eq!(
        v["sheets"],
        json!([{ "title": "訂單" }, { "title": "客戶" }])
    );
    assert!(
        v["note"].as_str().unwrap().contains("20000-byte limit"),
        "{v}"
    );
}

#[tokio::test]
async fn describe_doc_counts_lines_and_chars_without_content() {
    let h = connected().await;
    let v = describe(&h, "doc-300").await;
    assert_eq!(v["kind"], "text");
    assert_eq!(v["lines"], 300);
    assert!(v["chars"].as_u64().unwrap() > 1500);
    assert_eq!(v["file"]["modified_time"], "2026-11-17T09:00:00.000Z");
    assert!(!v.to_string().contains("第 1 行"), "{v}");
    let v = describe(&h, "txt-1").await;
    assert_eq!(v["lines"], 3);
    assert_eq!(v["chars"], "alpha\r\nBeta\ngamma\n".chars().count());
}

#[tokio::test]
async fn describe_binary_gives_size_and_download_hint_without_downloading() {
    let h = connected().await;
    let v = describe(&h, "xlsx-1").await;
    assert_eq!(v["kind"], "binary");
    assert_eq!(v["size_bytes"], "PK-binary".len());
    assert!(v["note"].as_str().unwrap().contains("download_file"), "{v}");
    assert!(
        !h.mock
            .drive_requests()
            .iter()
            .any(|r| r.query_map().get("alt").map(String::as_str) == Some("media")),
        "binary content is not downloaded"
    );
}

#[tokio::test]
async fn describe_folder_and_unpicked_file_are_refused_locally() {
    let h = connected().await;
    let m = invalid(
        call(&h, "describe_file", json!({ "file_id": "folder-1" }))
            .await
            .unwrap_err(),
    );
    assert!(m.contains("is a folder"), "{m}");
    // Names the folder and the operation, and says how to use it instead
    // (prod: refused describes led the model to create test files in each
    // folder to check it existed).
    for want in [
        "`Reports`",
        "describe_file only works on files",
        "folder_id to create_file or upload_file",
        "Do not create test files",
        "list_files",
    ] {
        assert!(m.contains(want), "missing {want:?}: {m}");
    }
    match call(&h, "describe_file", json!({ "file_id": "unpicked" })).await {
        Err(ToolError::ResourceNotAuthorized(m)) => {
            assert!(m.contains("not in this agent's accessible files"), "{m}");
            assert!(m.contains("Google services"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    assert!(h.mock.requests().is_empty(), "{:?}", h.mock.requests());
}

// ------------------------------------------------- 4.3 tool definitions

#[tokio::test]
async fn definitions_guide_the_model_to_scoped_reads() {
    let h = connected().await;
    let tools = h.gdrive.tools();
    let def = |name: &str| {
        tools
            .iter()
            .find(|t| t.name() == name)
            .unwrap_or_else(|| panic!("{name}"))
            .definition()
    };
    let describe = def("gdrive_describe_file");
    assert_eq!(describe["input_schema"]["required"], json!(["file_id"]));
    let d = describe["description"].as_str().unwrap();
    for needle in ["header", "row and column count", "skill", "read_file"] {
        assert!(d.contains(needle), "describe_file: {needle}: {d}");
    }

    let read = def("gdrive_read_file");
    let schema = &read["input_schema"];
    assert_eq!(schema["required"], json!(["file_id"]));
    let props = schema["properties"].as_object().unwrap();
    let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["file_id", "limit", "match", "offset", "range", "sheet"]
    );
    assert_eq!(props["offset"]["type"], "integer");
    assert_eq!(props["offset"]["minimum"], 1);
    assert_eq!(props["match"]["type"], "array");
    let d = read["description"].as_str().unwrap();
    for needle in [
        "describe_file",
        "`match`",
        "download_file",
        "totals",
        "skill",
        "20000-character",
        // tool-call-efficiency D2: locate first, then read those rows.
        "locate first",
        "range B:B",
        "`offset`/`limit` (without `range`)",
        "the two combine",
    ] {
        assert!(d.contains(needle), "read_file: {needle}: {d}");
    }
    // Fixed text: a second listing gives the identical definition.
    let again = h
        .gdrive
        .tools()
        .iter()
        .find(|t| t.name() == "gdrive_read_file")
        .unwrap()
        .definition();
    assert_eq!(again, read);
    assert!(
        !tools
            .iter()
            .find(|t| t.name() == "gdrive_describe_file")
            .unwrap()
            .uses_sandbox()
    );
}
