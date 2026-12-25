//! Platform-side scoping of `read_file` results (gdrive-scoped-reads D2-D5).
//!
//! Content fetched from Google is cut into numbered rows (spreadsheet rows
//! or text lines), narrowed by `offset`/`limit` and `match`, capped at
//! `max_read_chars` (whole rows only) and rendered behind a summary that
//! tells the model what it got and where the next part starts. Pure
//! functions only: no I/O here.

use std::fmt::Write as _;

/// One spreadsheet row or text line, numbered as in the file (1-based).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub number: usize,
    /// The row as one line: CSV for spreadsheets, the text for lines.
    pub line: String,
    /// Lower-cased text `match` compares against (cells joined by spaces).
    key: String,
}

impl Row {
    fn cost(&self) -> usize {
        // "<n>: <line>\n"
        digits(self.number) + 2 + self.line.chars().count() + 1
    }
}

fn digits(mut n: usize) -> usize {
    let mut d = 1;
    while n >= 10 {
        n /= 10;
        d += 1;
    }
    d
}

/// What a read is made of: spreadsheet rows or text lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unit {
    Row,
    Line,
}

impl Unit {
    fn word(self, n: usize) -> &'static str {
        match (self, n == 1) {
            (Unit::Row, true) => "row",
            (Unit::Row, false) => "rows",
            (Unit::Line, true) => "line",
            (Unit::Line, false) => "lines",
        }
    }

    fn count(self, n: usize) -> String {
        format!("{n} {}", self.word(n))
    }
}

/// One cell as CSV: line breaks become a literal `\n` so a row stays on one
/// line; quoted when it holds a comma or a quote (or starts/ends with a
/// space), with quotes doubled.
fn csv_cell(cell: &str) -> String {
    let cell = cell.replace("\r\n", "\\n").replace(['\n', '\r'], "\\n");
    if cell.contains([',', '"']) || cell.starts_with(' ') || cell.ends_with(' ') {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell
    }
}

/// A spreadsheet row rendered as one CSV line.
pub(crate) fn csv_line(cells: &[String]) -> String {
    cells
        .iter()
        .map(|c| csv_cell(c))
        .collect::<Vec<_>>()
        .join(",")
}

/// Spreadsheet values (as returned for a range) as rows numbered from
/// `first_row`; empty rows keep their number.
pub(crate) fn sheet_rows(values: Vec<Vec<String>>, first_row: usize) -> Vec<Row> {
    values
        .into_iter()
        .enumerate()
        .map(|(i, cells)| Row {
            number: first_row + i,
            line: csv_line(&cells),
            key: cells.join(" ").to_lowercase(),
        })
        .collect()
}

/// Text split into lines numbered from 1 (`\r\n` normalized; a final line
/// break does not start another line).
pub(crate) fn text_rows(text: &str) -> Vec<Row> {
    let text = text.replace("\r\n", "\n");
    let text = text.strip_suffix('\n').unwrap_or(&text);
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\n')
        .enumerate()
        .map(|(i, line)| Row {
            number: i + 1,
            line: line.to_owned(),
            key: line.to_lowercase(),
        })
        .collect()
}

/// How the model narrowed the read (D4); already validated.
#[derive(Debug, Clone, Default)]
pub(crate) struct Scope {
    /// First row/line number to consider (1-based).
    pub offset: Option<usize>,
    /// Most rows/lines to consider from `offset`.
    pub limit: Option<usize>,
    /// Case-insensitive substrings; a row matching any of them is kept.
    pub matches: Vec<String>,
}

/// The rows a read returns, and the numbers its summary reports.
#[derive(Debug)]
pub(crate) struct Selection<'a> {
    /// Rows (lines) fetched: the whole sheet, range or file.
    pub total: usize,
    /// `(first, last, count)` of the offset/limit window, when one was given.
    pub window: Option<(usize, usize, usize)>,
    /// Rows of the window matching `match`, when keywords were given.
    pub matched: Option<usize>,
    /// What is returned, in order (the header row first when added).
    pub rows: Vec<&'a Row>,
    /// The header row was prepended (it was not part of the selection).
    pub header_added: bool,
    /// Truncated at the cap: number of the first selected row left out.
    pub next: Option<usize>,
    /// What is returned exceeds the cap (a single row longer than it).
    pub oversized: bool,
}

/// Apply offset/limit, then match, then the header row (spreadsheets), then
/// the `max_chars` cap (D4/D5). The header row is the first fetched row.
pub(crate) fn select<'a>(
    rows: &'a [Row],
    with_header: bool,
    scope: &Scope,
    max_chars: usize,
) -> Selection<'a> {
    let total = rows.len();
    let offset = scope.offset.unwrap_or(1);
    let windowed: Vec<&Row> = rows
        .iter()
        .filter(|r| r.number >= offset)
        .take(scope.limit.unwrap_or(usize::MAX))
        .collect();
    let window = (scope.offset.is_some() || scope.limit.is_some()).then(|| {
        (
            windowed.first().map_or(offset, |r| r.number),
            windowed.last().map_or(offset, |r| r.number),
            windowed.len(),
        )
    });
    let keys: Vec<String> = scope.matches.iter().map(|m| m.to_lowercase()).collect();
    let selected: Vec<&Row> = if keys.is_empty() {
        windowed
    } else {
        windowed
            .into_iter()
            .filter(|r| keys.iter().any(|k| r.key.contains(k.as_str())))
            .collect()
    };
    let matched = (!keys.is_empty()).then_some(selected.len());

    let header = rows.first().filter(|_| with_header);
    let header_added =
        header.is_some_and(|h| selected.first().is_none_or(|r| r.number != h.number));
    let mut out: Vec<&Row> = Vec::new();
    let mut used = 0;
    if header_added && let Some(h) = header {
        out.push(h);
        used += h.cost();
    }
    let mut next = None;
    let mut data = 0;
    for row in &selected {
        let cost = row.cost();
        // Whole rows only; the first selected row is returned even when it
        // alone exceeds the cap.
        if used + cost > max_chars && data > 0 {
            next = Some(row.number);
            break;
        }
        out.push(row);
        used += cost;
        if header.is_none_or(|h| h.number != row.number) {
            data += 1;
        }
    }
    Selection {
        total,
        window,
        matched,
        rows: out,
        header_added,
        next,
        oversized: used > max_chars,
    }
}

/// What the summary says about the source, besides the counts.
pub(crate) struct Source<'a> {
    /// Leading summary lines (file, sheet, ...).
    pub intro: Vec<String>,
    pub unit: Unit,
    /// The A1 range read, for spreadsheets read with `range`.
    pub range: Option<&'a str>,
    pub max_chars: usize,
}

fn quoted_keywords(matches: &[String]) -> String {
    matches
        .iter()
        .map(|m| format!("\"{m}\""))
        .collect::<Vec<_>>()
        .join(" or ")
}

/// Next step after a spreadsheet `match` found no row (tool-call-efficiency
/// D1): retry the keyword inside the identifying column only (match + a
/// narrow range), then read the rows found, instead of reading the whole
/// sheet or every column of many rows.
pub(crate) const NO_MATCH_ROWS_HINT: &str = "No row matched. Keywords are case-insensitive \
substrings of the whole row. Next, try a shorter keyword or another spelling together with a \
range of only the column that identifies the items (e.g. match [\"<shorter keyword>\"] with range \
B:B): it returns just that column of the matching rows, with their row numbers. Then read those \
rows with offset/limit (without range). Do not read the whole sheet to search it, and do not \
search whole rows with a short keyword: that returns every column of many rows.";

/// Next step after a text `match` found no line (tool-call-efficiency D1).
pub(crate) const NO_MATCH_LINES_HINT: &str = "No line matched. Keywords are case-insensitive \
substrings of the whole line: try a shorter keyword or another spelling, or read one part with \
offset/limit. Do not read the whole file to search it.";

/// The summary, `---`, then one `<number>: <line>` per returned row.
pub(crate) fn render(source: &Source<'_>, scope: &Scope, sel: &Selection<'_>) -> String {
    let unit = source.unit;
    let mut out = String::new();
    for line in &source.intro {
        out.push_str(line);
        out.push('\n');
    }
    let mut parts = Vec::new();
    parts.push(match source.range {
        Some(range) => format!("{} in range {range}", unit.count(sel.total)),
        None => format!("{} in total", unit.count(sel.total)),
    });
    if let Some((first, last, count)) = sel.window {
        parts.push(if count == 0 {
            format!("no {} from {} {first} on", unit.word(2), unit.word(1))
        } else {
            format!("searched {} {first}-{last} ({count})", unit.word(2))
        });
    }
    if let Some(m) = sel.matched {
        let verb = if m == 1 { "matches" } else { "match" };
        parts.push(format!(
            "{} {verb} {}",
            unit.count(m),
            quoted_keywords(&scope.matches)
        ));
    }
    let mut returned = format!("returned {}", unit.count(sel.rows.len()));
    if sel.header_added {
        // "(header row 1 + 200-249)": the span covers the data rows only, so
        // it never suggests that rows between the header and them came back.
        if let Some(header) = sel.rows.first() {
            let _ = write!(returned, " (header row {}", header.number);
            if let (Some(first), Some(last)) = (sel.rows.get(1), sel.rows.last()) {
                let _ = write!(returned, " + {}-{}", first.number, last.number);
            }
            returned.push(')');
        }
    } else if let (Some(first), Some(last)) = (sel.rows.first(), sel.rows.last()) {
        let _ = write!(returned, " ({}-{})", first.number, last.number);
    }
    parts.push(returned);
    out.push_str(&parts.join("; "));
    out.push('\n');
    if let Some(next) = sel.next {
        let again = if scope.matches.is_empty() {
            String::new()
        } else {
            " with the same match".to_owned()
        };
        let _ = writeln!(
            out,
            "Truncated at the {}-character read limit: the next part starts at {} {next} \
             (offset={next}{again}). Narrow the read with match (or range for a \
             spreadsheet), read further parts with offset, or use gdrive_download_file and \
             process the whole file in the workspace with a script.",
            source.max_chars,
            unit.word(1),
        );
    } else if sel.oversized {
        let _ = writeln!(
            out,
            "Note: this result exceeds the {}-character read limit because a single {} is \
             longer than it.",
            source.max_chars,
            unit.word(1),
        );
    }
    if sel.matched == Some(0) {
        out.push_str(match unit {
            Unit::Row => NO_MATCH_ROWS_HINT,
            Unit::Line => NO_MATCH_LINES_HINT,
        });
        out.push('\n');
    }
    out.push_str("---");
    for row in &sel.rows {
        let _ = write!(out, "\n{}: {}", row.number, row.line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_owned()).collect()
    }

    fn scope(offset: Option<usize>, limit: Option<usize>, matches: &[&str]) -> Scope {
        Scope {
            offset,
            limit,
            matches: matches.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn numbers(sel: &Selection<'_>) -> Vec<usize> {
        sel.rows.iter().map(|r| r.number).collect()
    }

    fn sheet_source(max_chars: usize) -> Source<'static> {
        Source {
            intro: vec!["File: Orders (Google Sheet)".into()],
            unit: Unit::Row,
            range: None,
            max_chars,
        }
    }

    /// 558 rows (header + 557 orders), about 51k characters; rows 57, 300
    /// and 512 are 王小姐's.
    fn orders() -> Vec<Vec<String>> {
        let mut v = vec![cells(&["日期", "客戶", "品項", "數量", "備註"])];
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
                "請於下午三點前送達，附卡片與緞帶，包裝用牛皮紙；若收件人不在請改送管理室並以簡訊通知訂購人，謝謝您的配合與耐心".into(),
            ]);
        }
        v
    }

    #[test]
    fn csv_rendering_quotes_commas_quotes_and_newlines() {
        assert_eq!(csv_line(&cells(&["a", "b c", ""])), "a,b c,");
        assert_eq!(csv_line(&cells(&["1,200", "x"])), "\"1,200\",x");
        assert_eq!(csv_line(&cells(&["say \"hi\""])), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_line(&cells(&["line1\nline2", "z"])), "line1\\nline2,z");
        assert_eq!(csv_line(&cells(&["a\r\nb\rc"])), "a\\nb\\nc");
        assert_eq!(csv_line(&cells(&[" pad"])), "\" pad\"");
        // A cell with a line break never splits the row.
        let rows = sheet_rows(vec![cells(&["x\ny", "q,r"])], 1);
        assert_eq!(rows[0].line, "x\\ny,\"q,r\"");
        assert!(!rows[0].line.contains('\n'));
    }

    #[test]
    fn empty_rows_keep_their_number_and_ranges_start_at_their_row() {
        let rows = sheet_rows(vec![cells(&["h"]), vec![], cells(&["c"])], 1);
        assert_eq!(
            rows.iter()
                .map(|r| (r.number, r.line.as_str()))
                .collect::<Vec<_>>(),
            [(1, "h"), (2, ""), (3, "c")]
        );
        let rows = sheet_rows(vec![cells(&["a"]), cells(&["b"])], 5);
        assert_eq!(rows[0].number, 5);
        assert_eq!(rows[1].number, 6);
    }

    #[test]
    fn text_lines_normalize_crlf_and_ignore_a_final_break() {
        let rows = text_rows("a\r\nb\n\nd\n");
        assert_eq!(
            rows.iter()
                .map(|r| (r.number, r.line.as_str()))
                .collect::<Vec<_>>(),
            [(1, "a"), (2, "b"), (3, ""), (4, "d")]
        );
        assert!(text_rows("").is_empty());
        assert_eq!(text_rows("one").len(), 1);
    }

    #[test]
    fn small_sheet_is_returned_whole_with_numbers() {
        let mut v = vec![cells(&["h1", "h2"])];
        for n in 2..=99 {
            v.push(vec![n.to_string(), "x".into()]);
        }
        let rows = sheet_rows(v, 1);
        let sc = Scope::default();
        let sel = select(&rows, true, &sc, 20_000);
        assert_eq!(sel.rows.len(), 99);
        assert!(!sel.header_added && sel.next.is_none());
        let out = render(&sheet_source(20_000), &sc, &sel);
        assert!(
            out.contains("99 rows in total; returned 99 rows (1-99)\n---\n1: h1,h2\n2: 2,x\n"),
            "{out}"
        );
        assert!(out.ends_with("\n99: 99,x"), "{out}");
        assert!(!out.contains("Truncated"));
    }

    #[test]
    fn offset_and_limit_window_adds_the_header_row() {
        let rows = sheet_rows(orders(), 1);
        let sc = scope(Some(200), Some(50), &[]);
        let sel = select(&rows, true, &sc, usize::MAX);
        let mut want = vec![1];
        want.extend(200..250);
        assert_eq!(numbers(&sel), want);
        assert!(sel.header_added);
        assert_eq!(sel.window, Some((200, 249, 50)));
        let out = render(&sheet_source(usize::MAX), &sc, &sel);
        assert!(
            out.contains(
                "558 rows in total; searched rows 200-249 (50); returned 51 rows (header row 1 \
                 + 200-249)"
            ),
            "{out}"
        );
        assert!(out.contains("\n1: 日期,客戶"), "{out}");
        assert!(out.contains("\n200: "), "{out}");
        assert!(!out.contains("\n250: "), "{out}");
    }

    #[test]
    fn text_offset_without_limit_reads_to_the_end_without_header() {
        let text: String = (1..=300).map(|n| format!("line {n}\n")).collect();
        let rows = text_rows(&text);
        let sc = scope(Some(251), None, &[]);
        let sel = select(&rows, false, &sc, 20_000);
        assert_eq!(numbers(&sel), (251..=300).collect::<Vec<_>>());
        let src = Source {
            intro: vec![],
            unit: Unit::Line,
            range: None,
            max_chars: 20_000,
        };
        let out = render(&src, &sc, &sel);
        assert!(
            out.starts_with(
                "300 lines in total; searched lines 251-300 (50); returned 50 lines (251-300)\n---\n251: line 251\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn match_is_case_insensitive_or_of_keywords_over_whole_row() {
        let rows = sheet_rows(orders(), 1);
        let sc = scope(None, None, &["王小姐"]);
        let sel = select(&rows, true, &sc, 20_000);
        assert_eq!(numbers(&sel), [1, 57, 300, 512]);
        assert_eq!(sel.matched, Some(3));
        let out = render(&sheet_source(20_000), &sc, &sel);
        assert!(
            out.contains(
                "558 rows in total; 3 rows match \"王小姐\"; returned 4 rows (header row 1 \
                 + 57-512)"
            ),
            "{out}"
        );
        assert!(out.contains("\n57: "), "{out}");

        let sc = scope(None, None, &["A1023", "a1024"]);
        let sel = select(&rows, true, &sc, 20_000);
        assert_eq!(numbers(&sel), [1, 23, 24]);

        // Cells are joined: a keyword spanning two cells matches.
        let rows = sheet_rows(vec![cells(&["h"]), cells(&["王", "小姐"])], 1);
        let sel = select(&rows, true, &scope(None, None, &["王 小姐"]), 100);
        assert_eq!(numbers(&sel), [1, 2]);
    }

    #[test]
    fn match_within_offset_window() {
        let rows = sheet_rows(orders(), 1);
        let sc = scope(Some(100), Some(300), &["王小姐"]);
        let sel = select(&rows, true, &sc, 20_000);
        assert_eq!(numbers(&sel), [1, 300]);
        let out = render(&sheet_source(20_000), &sc, &sel);
        assert!(
            out.contains("searched rows 100-399 (300); 1 row matches \"王小姐\""),
            "{out}"
        );
    }

    #[test]
    fn no_match_is_not_an_error_and_keeps_the_header() {
        let rows = sheet_rows(orders(), 1);
        let sc = scope(None, None, &["nobody"]);
        let sel = select(&rows, true, &sc, 20_000);
        assert_eq!(numbers(&sel), [1]);
        assert_eq!(sel.matched, Some(0));
        let out = render(&sheet_source(20_000), &sc, &sel);
        assert!(
            out.contains(
                "558 rows in total; 0 rows match \"nobody\"; returned 1 row (header row 1)"
            ),
            "{out}"
        );
        // Text files: nothing returned at all.
        let rows = text_rows("a\nb\n");
        let sel = select(&rows, false, &sc, 20_000);
        assert!(sel.rows.is_empty());
        let src = Source {
            intro: vec![],
            unit: Unit::Line,
            range: None,
            max_chars: 20_000,
        };
        let out = render(&src, &sc, &sel);
        assert_eq!(
            out,
            format!(
                "2 lines in total; 0 lines match \"nobody\"; returned 0 lines\n\
                 {NO_MATCH_LINES_HINT}\n---"
            )
        );
        assert!(!out.contains("range B:B"), "{out}");
    }

    /// tool-call-efficiency D1: a zero-match sheet read suggests a narrow
    /// column read; the hint sits between the summary and `---`.
    #[test]
    fn no_match_on_a_sheet_suggests_locating_by_column() {
        let rows = sheet_rows(orders(), 1);
        let sc = scope(None, None, &["幼貓"]);
        let sel = select(&rows, true, &sc, 20_000);
        let out = render(&sheet_source(20_000), &sc, &sel);
        let (head, body) = out.split_once("\n---").expect("separator");
        assert!(head.ends_with(NO_MATCH_ROWS_HINT), "{out}");
        for part in [
            "case-insensitive",
            "shorter keyword",
            "together with a range",
            "range B:B",
            "offset/limit",
            "Do not read the whole sheet",
            "do not search whole rows with a short keyword",
        ] {
            assert!(NO_MATCH_ROWS_HINT.contains(part), "{part}");
        }
        assert!(body.starts_with("\n1: "), "{out}");
    }

    #[test]
    fn a_match_gets_no_hint() {
        let rows = sheet_rows(orders(), 1);
        for (sc, max) in [
            (scope(None, None, &["王小姐"]), 20_000),
            (scope(None, None, &[]), 20_000),
            (scope(None, None, &["客戶"]), 2_000),
        ] {
            let sel = select(&rows, true, &sc, max);
            let out = render(&sheet_source(max), &sc, &sel);
            assert!(!out.contains("No row matched"), "{out}");
        }
    }

    fn body_chars(sel: &Selection<'_>) -> usize {
        sel.rows.iter().map(|r| r.cost()).sum()
    }

    #[test]
    fn large_sheet_is_cut_at_the_cap_on_whole_rows() {
        let rows = sheet_rows(orders(), 1);
        let all: usize = rows.iter().map(|r| r.cost()).sum();
        assert!(
            (48_000..56_000).contains(&all),
            "synthetic sheet is about 51k chars: {all}"
        );
        let sc = Scope::default();
        let sel = select(&rows, true, &sc, 20_000);
        assert!(body_chars(&sel) <= 20_000);
        let next = sel.next.expect("truncated");
        assert_eq!(next, sel.rows.last().unwrap().number + 1);
        // One more row would not fit.
        assert!(body_chars(&sel) + rows[next - 1].cost() > 20_000);
        assert!(!sel.header_added);
        let out = render(&sheet_source(20_000), &sc, &sel);
        assert!(out.contains("558 rows in total; returned"), "{out}");
        assert!(
            out.contains(&format!(
                "Truncated at the 20000-character read limit: the next part starts at row {next} (offset={next})"
            )),
            "{out}"
        );
        assert!(out.contains("match") && out.contains("gdrive_download_file"));
        // Continue from `next`: the header comes along, counted in the cap.
        let sc = scope(Some(next), None, &[]);
        let sel2 = select(&rows, true, &sc, 20_000);
        assert!(sel2.header_added);
        assert_eq!(sel2.rows[1].number, next);
        assert!(body_chars(&sel2) <= 20_000);
    }

    #[test]
    fn matches_over_the_cap_report_count_and_next_start() {
        let rows = sheet_rows(orders(), 1);
        let sc = scope(None, None, &["2026"]);
        let sel = select(&rows, true, &sc, 20_000);
        assert_eq!(sel.matched, Some(557));
        assert!(body_chars(&sel) <= 20_000);
        let next = sel.next.expect("truncated");
        let out = render(&sheet_source(20_000), &sc, &sel);
        assert!(out.contains("557 rows match \"2026\""), "{out}");
        assert!(
            out.contains(&format!("offset={next} with the same match")),
            "{out}"
        );
    }

    #[test]
    fn a_single_row_over_the_cap_is_still_returned() {
        let long = "長".repeat(300);
        let rows = sheet_rows(
            vec![cells(&["h"]), vec![long.clone()], cells(&["short"])],
            1,
        );
        let sel = select(&rows, true, &Scope::default(), 100);
        assert_eq!(numbers(&sel), [1, 2]);
        assert_eq!(sel.next, Some(3));
        assert!(sel.oversized);
        // As the only row: returned, flagged, nothing to continue with.
        let rows = text_rows(&long);
        let sel = select(&rows, false, &Scope::default(), 100);
        assert_eq!(numbers(&sel), [1]);
        assert!(sel.next.is_none() && sel.oversized);
        let src = Source {
            intro: vec![],
            unit: Unit::Line,
            range: None,
            max_chars: 100,
        };
        assert!(render(&src, &Scope::default(), &sel).contains("single line is longer"));
    }

    #[test]
    fn cap_counts_unicode_scalars_and_number_prefixes() {
        // "1: " + 7 chars + "\n" = 11 per row.
        let rows = text_rows("一二三四五六七\n一二三四五六七\n一二三四五六七");
        let sel = select(&rows, false, &Scope::default(), 22);
        assert_eq!(numbers(&sel), [1, 2]);
        let sel = select(&rows, false, &Scope::default(), 21);
        assert_eq!(numbers(&sel), [1]);
        assert_eq!(sel.next, Some(2));
    }

    #[test]
    fn range_reads_use_the_range_first_row_as_header_and_say_so() {
        let rows = sheet_rows(
            vec![
                cells(&["名稱", "數量"]),
                cells(&["a", "1"]),
                cells(&["b", "2"]),
            ],
            5,
        );
        let sc = scope(None, None, &["b"]);
        let sel = select(&rows, true, &sc, 1000);
        assert_eq!(numbers(&sel), [5, 7]);
        let src = Source {
            intro: vec![],
            unit: Unit::Row,
            range: Some("A5:B7"),
            max_chars: 1000,
        };
        let out = render(&src, &sc, &sel);
        assert!(
            out.starts_with("3 rows in range A5:B7; 1 row matches \"b\"; returned 2 rows (header row 5 + 7-7)\n---\n5: 名稱,數量\n7: b,2"),
            "{out}"
        );
    }

    #[test]
    fn offset_past_the_end_returns_only_the_header() {
        let rows = sheet_rows(orders(), 1);
        let sc = scope(Some(600), None, &[]);
        let sel = select(&rows, true, &sc, 20_000);
        assert_eq!(numbers(&sel), [1]);
        let out = render(&sheet_source(20_000), &sc, &sel);
        assert!(out.contains("no rows from row 600 on"), "{out}");
    }
}
