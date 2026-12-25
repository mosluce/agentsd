//! Markdown tables to aligned code blocks (discord-markdown-tables D4, D5).
//!
//! Discord does not render Markdown tables. [`render_tables`] rewrites every
//! GFM table outside a fenced code block into a code block whose columns are
//! aligned by display width (CJK / full-width chars count as two columns).

use std::borrow::Cow;

use unicode_width::UnicodeWidthStr;

const FENCE: &str = "```";
/// Separator between two columns of a rendered table.
const COLUMN_GAP: &str = "  ";

/// `text` with every Markdown table outside a code block replaced by an
/// aligned code block. Text that contains no table is returned unchanged
/// (`Cow::Borrowed`, byte-identical).
pub fn render_tables(text: &str) -> Cow<'_, str> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<Cow<'_, str>> = Vec::with_capacity(lines.len());
    let mut found = false;
    let mut in_fence = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if is_fence(line) {
            in_fence = !in_fence;
        } else if !in_fence && let Some(table) = parse_table(&lines[i..]) {
            out.push(Cow::Owned(table.render()));
            i += table.line_count;
            found = true;
            continue;
        }
        out.push(Cow::Borrowed(line));
        i += 1;
    }
    if found {
        Cow::Owned(out.join("\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Same rule as `split.rs`: a line whose trimmed start is ```` ``` ````
/// opens or closes a code block.
fn is_fence(line: &str) -> bool {
    line.trim_start().starts_with(FENCE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
    Center,
}

struct Table {
    aligns: Vec<Align>,
    /// Header first, then body rows; cells already cleaned.
    rows: Vec<Vec<String>>,
    /// Source lines the table occupies (header, delimiter, body rows).
    line_count: usize,
}

/// A table starting at `lines[0]`: a header line containing `|`, a
/// delimiter row with the same cell count, then body rows.
fn parse_table(lines: &[&str]) -> Option<Table> {
    let header = *lines.first()?;
    if !header.contains('|') {
        return None;
    }
    let aligns = parse_delimiter(lines.get(1)?)?;
    let header_cells = split_cells(header);
    if header_cells.len() != aligns.len() {
        return None;
    }
    let mut rows = vec![header_cells];
    for line in &lines[2..] {
        if line.trim().is_empty() || !line.contains('|') || is_fence(line) {
            break;
        }
        rows.push(split_cells(line));
    }
    let line_count = rows.len() + 1;
    let rows = rows
        .into_iter()
        .map(|row| row.iter().map(|c| clean_cell(c)).collect())
        .collect();
    Some(Table {
        aligns,
        rows,
        line_count,
    })
}

/// Alignments of a delimiter row (`| :--- | ---: | :-: |`), or `None` if
/// `line` is not one.
fn parse_delimiter(line: &str) -> Option<Vec<Align>> {
    let line = line.trim();
    if !line.contains('|') {
        return None;
    }
    let inner = line.strip_prefix('|').unwrap_or(line);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    inner
        .split('|')
        .map(|cell| {
            let cell = cell.trim();
            let (left, rest) = match cell.strip_prefix(':') {
                Some(rest) => (true, rest),
                None => (false, cell),
            };
            let (right, dashes) = match rest.strip_suffix(':') {
                Some(dashes) => (true, dashes),
                None => (false, rest),
            };
            if dashes.is_empty() || !dashes.chars().all(|c| c == '-') {
                return None;
            }
            Some(match (left, right) {
                (true, true) => Align::Center,
                (false, true) => Align::Right,
                _ => Align::Left,
            })
        })
        .collect()
}

/// Cells of a table row: optional leading / trailing `|` removed, split on
/// unescaped `|`, `\|` turned into `|`, each cell trimmed.
fn split_cells(line: &str) -> Vec<String> {
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    let line = match line.strip_suffix('|') {
        Some(rest) if !rest.ends_with('\\') => rest,
        _ => line,
    };
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cell.push('|');
                chars.next();
            }
            '|' => cells.push(std::mem::take(&mut cell)),
            _ => cell.push(c),
        }
    }
    cells.push(cell);
    cells.iter().map(|c| c.trim().to_owned()).collect()
}

/// Inline Markdown removed from a cell: `**`, `__`, `~~` and backticks are
/// dropped, `[text](url)` becomes `text (url)`. Single `*` / `_` stay.
fn clean_cell(cell: &str) -> String {
    let stripped = cell
        .replace("**", "")
        .replace("__", "")
        .replace("~~", "")
        .replace('`', "");
    unlink(&stripped).trim().to_owned()
}

/// `[text](url)` → `text (url)` (and `![alt](url)` → `alt (url)`).
fn unlink(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let link = after.find("](").and_then(|close| {
            let url_start = close + 2;
            after[url_start..].find(')').map(|end| {
                (
                    &after[..close],
                    &after[url_start..url_start + end],
                    url_start + end + 1,
                )
            })
        });
        match link {
            Some((text, url, consumed)) if !text.contains('[') => {
                let before = &rest[..open];
                out.push_str(before.strip_suffix('!').unwrap_or(before));
                out.push_str(text);
                out.push_str(" (");
                out.push_str(url);
                out.push(')');
                rest = &after[consumed..];
            }
            _ => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

impl Table {
    /// The table as a bare code block with columns aligned by display width.
    fn render(&self) -> String {
        let columns = self.rows.iter().map(Vec::len).max().unwrap_or(0);
        let widths: Vec<usize> = (0..columns)
            .map(|col| {
                self.rows
                    .iter()
                    .filter_map(|row| row.get(col))
                    .map(|cell| UnicodeWidthStr::width(cell.as_str()))
                    .max()
                    .unwrap_or(0)
                    .max(1)
            })
            .collect();
        let align = |col: usize| self.aligns.get(col).copied().unwrap_or(Align::Left);

        let mut lines = Vec::with_capacity(self.rows.len() + 3);
        lines.push(FENCE.to_owned());
        for (index, row) in self.rows.iter().enumerate() {
            let cells: Vec<String> = widths
                .iter()
                .enumerate()
                .map(|(col, &width)| {
                    let cell = row.get(col).map_or("", String::as_str);
                    pad(cell, width, align(col))
                })
                .collect();
            lines.push(cells.join(COLUMN_GAP).trim_end().to_owned());
            if index == 0 {
                let rule: Vec<String> = widths.iter().map(|&w| "-".repeat(w)).collect();
                lines.push(rule.join(COLUMN_GAP));
            }
        }
        lines.push(FENCE.to_owned());
        lines.join("\n")
    }
}

/// `cell` padded with spaces to `width` display columns.
fn pad(cell: &str, width: usize, align: Align) -> String {
    let fill = width.saturating_sub(UnicodeWidthStr::width(cell));
    let (left, right) = match align {
        Align::Left => (0, fill),
        Align::Right => (fill, 0),
        Align::Center => (fill / 2, fill - fill / 2),
    };
    format!("{}{cell}{}", " ".repeat(left), " ".repeat(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(text: &str) -> String {
        render_tables(text).into_owned()
    }

    /// Display column at which `needle` starts in `line`.
    fn display_col(line: &str, needle: &str) -> usize {
        let at = line
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in {line:?}"));
        UnicodeWidthStr::width(&line[..at])
    }

    fn assert_borrowed(text: &str) {
        match render_tables(text) {
            Cow::Borrowed(out) => assert_eq!(out, text),
            Cow::Owned(out) => panic!("expected unchanged, got:\n{out}"),
        }
    }

    #[test]
    fn text_without_table_is_borrowed() {
        assert_borrowed("");
        assert_borrowed("hello\nworld\n");
        assert_borrowed("# Title\n\n- **bold** item\n- `code`\n\n[link](https://x.y)\n");
        assert_borrowed("```rust\nlet x = a | b;\n```\n");
    }

    #[test]
    fn reply_with_table_is_converted_and_surrounding_text_kept() {
        let text = "Here are the prices:\n\n\
                    | Code | Close | Change |\n\
                    |------|-------|--------|\n\
                    | 2330 | 1,050 | +1.2% |\n\
                    | 2317 | 180 | -0.5% |\n\n\
                    That's all.\n";
        let out = render(text);
        assert_eq!(
            out,
            "Here are the prices:\n\n\
             ```\n\
             Code  Close  Change\n\
             ----  -----  ------\n\
             2330  1,050  +1.2%\n\
             2317  180    -0.5%\n\
             ```\n\n\
             That's all.\n"
        );
        assert!(!out.contains("|---"));
        assert!(!out.contains('|'));
        // Every row starts each column at the same display position.
        let lines: Vec<&str> = out.lines().collect();
        let rows = [
            (lines[3], ["Code", "Close", "Change"]),
            (lines[5], ["2330", "1,050", "+1.2%"]),
            (lines[6], ["2317", "180", "-0.5%"]),
        ];
        for (line, cells) in rows {
            let starts: Vec<usize> = cells.iter().map(|c| display_col(line, c)).collect();
            assert_eq!(starts, vec![0, 6, 13], "{line}");
        }
    }

    #[test]
    fn cjk_cells_align_by_display_width() {
        let text = "| 代號 | 名稱 | 收盤 |\n\
                    | --- | --- | --- |\n\
                    | 2330 | 台積電 | 1,050 |\n\
                    | TSM | TSMC ADR | 180 |\n\
                    | 2317 | 鴻海 | 200 |";
        let out = render(text);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.first(), Some(&"```"));
        assert_eq!(lines.last(), Some(&"```"));
        let rows = [
            (lines[1], ["代號", "名稱", "收盤"]),
            (lines[3], ["2330", "台積電", "1,050"]),
            (lines[4], ["TSM", "TSMC ADR", "180"]),
            (lines[5], ["2317", "鴻海", "200"]),
        ];
        for (line, cells) in rows {
            let starts: Vec<usize> = cells.iter().map(|c| display_col(line, c)).collect();
            assert_eq!(starts, vec![0, 6, 16], "{line}");
        }
        // Underline spans each column's display width.
        assert_eq!(lines[2], "----  --------  -----");
    }

    #[test]
    fn inline_markup_is_removed_from_cells() {
        let text = "| Code | Change | Note | Link |\n\
                    |---|---|---|---|\n\
                    | `2330` | **+1.2%** | ~~old~~ __new__ | [site](https://x.tw/a_b) |\n\
                    | snake_case | 2 * 3 | *em* _em_ | ![logo](https://x.tw/l.png) |";
        let out = render(text);
        assert!(!out.contains("**"), "{out}");
        assert!(!out.contains("~~"), "{out}");
        assert!(!out.contains("__"), "{out}");
        assert_eq!(out.matches('`').count(), 6, "only the fences: {out}");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[3],
            "2330        +1.2%   old new    site (https://x.tw/a_b)"
        );
        assert_eq!(
            lines[4],
            "snake_case  2 * 3   *em* _em_  logo (https://x.tw/l.png)"
        );
    }

    #[test]
    fn table_inside_code_block_is_untouched() {
        assert_borrowed("Example:\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n```\nend");
        assert_borrowed("  ```markdown\n| a | b |\n| - | - |\n  ```\n");
        // An unterminated code block runs to the end of the text.
        assert_borrowed("```\n| a | b |\n|---|---|\n");
    }

    #[test]
    fn prose_with_pipe_is_untouched() {
        assert_borrowed("Use a | b to pipe.\nThen run it.\n");
        assert_borrowed("a | b\n\n|---|---|\n");
        // Setext heading / horizontal rule after a pipe line.
        assert_borrowed("a | b\n---\n");
        assert_borrowed("a | b\n- item\n");
    }

    #[test]
    fn delimiter_with_different_cell_count_is_untouched() {
        assert_borrowed("| a | b | c |\n|---|---|\n| 1 | 2 | 3 |\n");
        assert_borrowed("| a | b |\n|---|---|---|\n");
        // Not a delimiter row: text or an empty cell.
        assert_borrowed("| a | b |\n| -- | x |\n");
        assert_borrowed("| a | b |\n| -- |  |\n");
    }

    #[test]
    fn escaped_pipes_stay_in_cells() {
        let out = render("| expr | value |\n|---|---|\n| a \\| b | 1 |\n| x | y \\| |");
        assert_eq!(
            out,
            "```\nexpr   value\n-----  -----\na | b  1\nx      y |\n```"
        );
    }

    #[test]
    fn short_rows_are_padded_and_long_rows_widen_the_table() {
        let out = render("| a | b | c |\n|---|---|---|\n| 1 |\n| 1 | 2 | 3 | 4 |");
        assert_eq!(out, "```\na  b  c\n-  -  -  -\n1\n1  2  3  4\n```");
    }

    #[test]
    fn alignment_markers() {
        let out = render(
            "| name | qty | mid |\n| :--- | ---: | :---: |\n| apple | 5 | x |\n| fig | 120 | yy |",
        );
        assert_eq!(
            out,
            "```\n\
             name   qty  mid\n\
             -----  ---  ---\n\
             apple    5   x\n\
             fig    120  yy\n\
             ```"
        );
    }

    #[test]
    fn delimiter_without_outer_pipes() {
        let out = render("a | b\n:-- | --:\n1 | 22\n333 | 4");
        assert_eq!(out, "```\na     b\n---  --\n1    22\n333   4\n```");
    }

    #[test]
    fn body_ends_at_blank_line_line_without_pipe_or_fence() {
        let out = render("| a | b |\n|---|---|\n| 1 | 2 |\nplain\n| 3 | 4 |");
        assert_eq!(out, "```\na  b\n-  -\n1  2\n```\nplain\n| 3 | 4 |");

        let out = render("| a | b |\n|---|---|\n| 1 | 2 |\n```\n| 3 | 4 |\n```");
        assert_eq!(out, "```\na  b\n-  -\n1  2\n```\n```\n| 3 | 4 |\n```");

        let out = render("| a | b |\n|---|---|\n\n| 1 | 2 |");
        assert_eq!(out, "```\na  b\n-  -\n```\n\n| 1 | 2 |");
    }

    #[test]
    fn multiple_tables_and_code_blocks_mixed() {
        let text = "Intro\n\
                    | k | v |\n\
                    |---|---|\n\
                    | 台 | 1 |\n\
                    \n\
                    ```sh\n\
                    | not | table |\n\
                    |-----|-------|\n\
                    ```\n\
                    Middle a | b\n\
                    \n\
                    | x | y | z |\n\
                    |:-:|--:|---|\n\
                    | **1** | 2 | 3 |\n\
                    Outro";
        let out = render(text);
        assert_eq!(
            out,
            "Intro\n\
             ```\n\
             k   v\n\
             --  -\n\
             台  1\n\
             ```\n\
             \n\
             ```sh\n\
             | not | table |\n\
             |-----|-------|\n\
             ```\n\
             Middle a | b\n\
             \n\
             ```\n\
             x  y  z\n\
             -  -  -\n\
             1  2  3\n\
             ```\n\
             Outro"
        );
        assert_eq!(out.lines().filter(|l| is_fence(l)).count() % 2, 0);
    }

    #[test]
    fn trailing_whitespace_is_trimmed_and_crlf_tolerated() {
        let out = render("| a | long header |\r\n|---|---|\r\n| xyz |  |\r\n");
        assert_eq!(out, "```\na    long header\n---  -----------\nxyz\n```\n");
        assert!(out.lines().all(|l| l == l.trim_end()));
    }

    #[test]
    fn header_only_table() {
        assert_eq!(render("| a | b |\n|---|---|"), "```\na  b\n-  -\n```");
    }

    #[test]
    fn helpers() {
        assert_eq!(split_cells("|a|b|"), vec!["a", "b"]);
        assert_eq!(split_cells("a|b"), vec!["a", "b"]);
        assert_eq!(split_cells("| a \\|"), vec!["a |"]);
        assert_eq!(split_cells("| a || b |"), vec!["a", "", "b"]);
        assert_eq!(
            parse_delimiter("|:-|-:|:-:|---|"),
            Some(vec![Align::Left, Align::Right, Align::Center, Align::Left])
        );
        assert_eq!(parse_delimiter("---"), None);
        assert_eq!(parse_delimiter("|:|"), None);
        assert_eq!(parse_delimiter("| -- | x |"), None);
        assert_eq!(unlink("see [a](u) and [b]"), "see a (u) and [b]");
        assert_eq!(unlink("[x] (y)"), "[x] (y)");
        assert_eq!(
            clean_cell(" **[2330](https://t.w)** "),
            "2330 (https://t.w)"
        );
    }
}
