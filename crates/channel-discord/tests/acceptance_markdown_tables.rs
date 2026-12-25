//! Blind acceptance tests for discord-markdown-tables ("Markdown 表格轉換",
//! design D4/D5), written from the spec and public interfaces only.

use agents_channel_discord::{DISCORD_MESSAGE_LIMIT, FORMAT_HINT, render_tables, split_message};
use unicode_width::UnicodeWidthStr;

fn is_fence(line: &str) -> bool {
    line.trim_start().starts_with("```")
}

/// Lines strictly between the first pair of fences of `text`.
fn first_code_block(text: &str) -> Vec<&str> {
    let mut lines = text.lines();
    assert!(lines.by_ref().any(is_fence), "no opening fence in:\n{text}");
    lines.by_ref().take_while(|l| !is_fence(l)).collect()
}

/// Display column (unicode width of the prefix) at which `needle` starts.
fn col_of(line: &str, needle: &str) -> usize {
    let idx = line
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not found in {line:?}"));
    line[..idx].width()
}

fn end_of(line: &str, needle: &str) -> usize {
    col_of(line, needle) + needle.width()
}

fn all_equal(v: &[usize]) -> bool {
    v.iter().all(|c| *c == v[0])
}

fn no_separator_row(text: &str) {
    assert!(!text.contains("|---"), "separator row left in:\n{text}");
    assert!(!text.contains("| ---"), "separator row left in:\n{text}");
}

const THREE_COL: &str = "Before the table.\n\n\
| code | name | price |\n\
|------|------|-------|\n\
| a1 | Alpha | 10 |\n\
| b22 | Beta | 2000 |\n\n\
After the table.";

#[test]
fn table_between_text_becomes_aligned_code_block() {
    let out = render_tables(THREE_COL);
    assert!(out.starts_with("Before the table.\n"), "{out}");
    assert!(out.ends_with("After the table."), "{out}");
    no_separator_row(&out);
    assert!(!out.contains('|'), "pipes remain:\n{out}");
    assert_eq!(out.lines().filter(|l| is_fence(l)).count(), 2, "{out}");

    let block = first_code_block(&out);
    // Header, underline row, two data rows.
    assert_eq!(block.len(), 4, "{block:?}");
    assert!(block[1].contains('-'));
    assert!(block[1].trim().chars().all(|c| c == '-' || c == ' '));

    let c2 = [
        col_of(block[0], "name"),
        col_of(block[2], "Alpha"),
        col_of(block[3], "Beta"),
    ];
    assert!(all_equal(&c2), "name column: {c2:?}\n{out}");
    let c3 = [
        col_of(block[0], "price"),
        col_of(block[2], "10"),
        col_of(block[3], "2000"),
    ];
    assert!(all_equal(&c3), "price column: {c3:?}\n{out}");
    assert!(block.iter().all(|l| !l.starts_with(' ')), "{block:?}");
}

#[test]
fn cjk_cells_align_by_display_width() {
    let input =
        "| 代號 | 名稱 | 收盤 |\n|---|---|---|\n| 2330 | 台積電 | 1,050 |\n| AAPL | TSMC | 99 |";
    let out = render_tables(input);
    no_separator_row(&out);
    let block = first_code_block(&out);
    assert_eq!(block.len(), 4, "{out}");
    let name = [
        col_of(block[0], "名稱"),
        col_of(block[2], "台積電"),
        col_of(block[3], "TSMC"),
    ];
    assert!(all_equal(&name), "{name:?}\n{out}");
    let close = [
        col_of(block[0], "收盤"),
        col_of(block[2], "1,050"),
        col_of(block[3], "99"),
    ];
    assert!(all_equal(&close), "{close:?}\n{out}");
    // The name column is wide enough for the widest cell (台積電 = 6).
    assert!(close[0] > name[0] + 6, "{out}");
}

#[test]
fn inline_markup_is_stripped_from_cells() {
    let input = "| 代號 | 漲跌 |\n|---|---|\n| `2330` | **+1.2%** |\n| ~~old~~ | __bold__ |";
    let out = render_tables(input);
    for t in ["2330", "+1.2%", "old", "bold"] {
        assert!(out.contains(t), "{t} missing:\n{out}");
    }
    assert!(!out.contains("**"), "{out}");
    assert!(!out.contains("__"), "{out}");
    assert!(!out.contains("~~"), "{out}");
    // Only the code fence uses backticks.
    let block = first_code_block(&out);
    assert!(block.iter().all(|l| !l.contains('`')), "{block:?}");
}

#[test]
fn link_cell_becomes_text_then_url() {
    let input = "| site | note |\n|---|---|\n| [Example](https://example.com) | x |";
    let out = render_tables(input);
    assert!(out.contains("Example (https://example.com)"), "{out}");
    assert!(!out.contains("]("), "{out}");
}

#[test]
fn single_underscore_and_asterisk_are_kept() {
    let input = "| k | v |\n|---|---|\n| snake_case | 2*3 |";
    let out = render_tables(input);
    assert!(out.contains("snake_case"), "{out}");
    assert!(out.contains("2*3"), "{out}");
}

#[test]
fn alignment_markers_right_and_center() {
    let input =
        "| l | r | c |\n|:---|---:|:---:|\n| aaaaaaaa | 1 | x |\n| b | 22222222 | yyyyyyyy |";
    let out = render_tables(input);
    let block = first_code_block(&out);
    assert_eq!(block.len(), 4, "{out}");
    // Right-aligned: the short value ends where the long one ends.
    assert_eq!(end_of(block[2], "1"), end_of(block[3], "22222222"), "{out}");
    // Left-aligned: values start at column 0.
    assert_eq!(col_of(block[2], "aaaaaaaa"), 0);
    assert_eq!(col_of(block[3], "b"), 0);
    // Centered: the short value sits strictly inside the long one.
    assert!(
        col_of(block[2], "x") > col_of(block[3], "yyyyyyyy"),
        "{out}"
    );
    assert!(
        end_of(block[2], "x") < end_of(block[3], "yyyyyyyy"),
        "{out}"
    );
}

#[test]
fn rows_have_no_trailing_whitespace() {
    let out = render_tables(THREE_COL);
    for l in first_code_block(&out) {
        assert_eq!(l, l.trim_end(), "trailing space in {l:?}");
    }
}

#[test]
fn table_inside_code_block_is_unchanged() {
    let input = "Look:\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n```\nDone.";
    assert_eq!(render_tables(input), input);
    let with_lang = "```text\n| a | b |\n|---|---|\n| 1 | 2 |\n```";
    assert_eq!(render_tables(with_lang), with_lang);
}

#[test]
fn table_after_code_block_is_still_converted() {
    let input = "```\ncode | here\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |";
    let out = render_tables(input);
    assert!(out.starts_with("```\ncode | here\n```\n"), "{out}");
    no_separator_row(&out);
}

#[test]
fn pipe_prose_without_separator_row_is_unchanged() {
    for input in [
        "Use a | b to pick one.\nNext line of prose.",
        "a | b\nc | d",
        "a | b\n\n|---|---|\n",
        "x | y\n---\nmore",
        "intro\na | b\n",
    ] {
        assert_eq!(render_tables(input), input);
    }
}

#[test]
fn separator_cell_count_must_match_header() {
    let input = "a | b | c\n|---|---|\n1 | 2 | 3";
    assert_eq!(render_tables(input), input);
}

#[test]
fn no_table_input_is_byte_identical() {
    for input in [
        "",
        "plain",
        "# Title\n\n- a\n- b\n\n**bold** text\n",
        "trailing newline\n",
        "  indented\n\n\n  more\n",
        "```\ncode\n```",
        "中文 text 😀\r\nCRLF line\r\n",
    ] {
        assert_eq!(render_tables(input), input);
    }
}

#[test]
fn table_without_data_rows_is_converted() {
    let out = render_tables("| a | b |\n|---|---|");
    no_separator_row(&out);
    assert_eq!(first_code_block(&out).len(), 2, "{out}");
}

#[test]
fn short_and_long_rows_keep_all_text() {
    let input = "| a | b |\n|---|---|\n| 1 |\n| 2 | 3 | extra |";
    let out = render_tables(input);
    for t in ["a", "b", "1", "2", "3", "extra"] {
        assert!(out.contains(t), "missing {t}:\n{out}");
    }
    no_separator_row(&out);
}

#[test]
fn escaped_pipe_stays_in_cell() {
    let input = "| a | b |\n|---|---|\n| x \\| y | z |";
    let out = render_tables(input);
    assert!(out.contains("x | y"), "{out}");
    assert!(!out.contains("\\|"), "{out}");
}

#[test]
fn table_ends_at_blank_line_and_following_text_is_kept() {
    let input = "| a | b |\n|---|---|\n| 1 | 2 |\nnot a row\n\ntail";
    let out = render_tables(input);
    assert!(out.contains("not a row"), "{out}");
    assert!(out.ends_with("tail"), "{out}");
}

#[test]
fn two_tables_both_converted() {
    let input = "| a | b |\n|---|---|\n| 1 | 2 |\n\nmiddle\n\n| c | d |\n|---|---|\n| 3 | 4 |";
    let out = render_tables(input);
    assert_eq!(out.lines().filter(|l| is_fence(l)).count(), 4, "{out}");
    assert!(out.contains("middle"));
    no_separator_row(&out);
}

#[test]
fn long_table_splits_into_valid_messages() {
    let mut input = String::from("Intro line\n\n| id | 名稱 | note |\n|---|---|---|\n");
    for i in 0..300 {
        input.push_str(&format!("| {i} | 台積電{i} | **row** number {i} |\n"));
    }
    input.push_str("\nOutro line");
    let rendered = render_tables(&input);
    assert!(rendered.chars().count() > DISCORD_MESSAGE_LIMIT);
    let chunks = split_message(&rendered, DISCORD_MESSAGE_LIMIT);
    assert!(chunks.len() > 1);
    for (i, c) in chunks.iter().enumerate() {
        let n = c.chars().count();
        assert!(n <= DISCORD_MESSAGE_LIMIT, "chunk {i} has {n} chars");
        let fences = c.lines().filter(|l| is_fence(l)).count();
        assert_eq!(fences % 2, 0, "chunk {i} unbalanced:\n{c}");
        assert!(!c.contains("|---"), "chunk {i}");
    }
    let joined = chunks.join("\n");
    assert!(joined.contains("Intro line") && joined.contains("Outro line"));
    assert!(joined.contains("台積電299"));
    assert!(!joined.contains("**"));
}

#[test]
fn format_hint_discourages_tables_and_suggests_lists() {
    let h = FORMAT_HINT.to_lowercase();
    assert!(h.contains("table"), "{FORMAT_HINT}");
    assert!(h.contains("bullet"), "{FORMAT_HINT}");
    assert!(h.contains("discord"), "{FORMAT_HINT}");
    assert!(h.contains("code block"), "{FORMAT_HINT}");
}
