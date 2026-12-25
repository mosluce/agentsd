//! Text for LINE (design D10): LINE renders no Markdown, so the system
//! prompt asks for plain text ([`FORMAT_HINT`]) and [`to_plain_text`]
//! rewrites what is left; [`split_for_line`] cuts long text into message
//! objects.

/// LINE's limit is 5,000 characters per text message; keep a buffer.
pub const LINE_TEXT_LIMIT: usize = 4_800;

/// Message objects per reply or push request (LINE's limit).
pub const MAX_OBJECTS_PER_REQUEST: usize = 5;

/// Output-format hint for runs that reply in LINE. Static, so the system
/// prompt stays cacheable.
pub const FORMAT_HINT: &str = "- Replies are shown in LINE, which renders no Markdown at all. \
Write plain text: no headings (`#`), no bold or italics (`**`, `_`), no tables and no code \
fences. Use short paragraphs; for lists start lines with `・` or `1.`; for tabular data write \
one line per row (for example `2330 TSMC: close 1,050, +1.2%`). Write links as the bare URL.";

/// Rewrites Markdown into readable plain text: tables become one line per
/// row (`header: value, header: value`), `**`/`__`/`*`/`_` emphasis
/// markers and `#` heading markers are removed, `[text](url)` becomes
/// `text (url)`, code fences lose their ``` lines but keep their content,
/// inline code loses its backticks. Text without Markdown is unchanged.
pub fn to_plain_text(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_fence = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            i += 1;
            continue;
        }
        if in_fence {
            out.push(line.to_owned());
            i += 1;
            continue;
        }
        if is_table_line(line) {
            let start = i;
            while i < lines.len() && is_table_line(lines[i]) {
                i += 1;
            }
            render_table(&lines[start..i], &mut out);
            continue;
        }
        i += 1;
        if is_rule(line) {
            continue;
        }
        if let Some(heading) = strip_heading(line) {
            out.push(inline(&heading));
            continue;
        }
        // `* item` / `+ item` bullets would otherwise read as emphasis.
        let indent = &line[..line.len() - trimmed.len()];
        if let Some(item) = trimmed
            .strip_prefix("* ")
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            out.push(format!("{indent}・{}", inline(item)));
            continue;
        }
        out.push(inline(line));
    }
    out.join("\n")
}

/// Splits `text` into chunks of at most `limit` characters (Unicode scalar
/// values), preferring paragraph breaks, then line breaks, then spaces;
/// a single overlong word is cut hard. No chunk is empty; joining the
/// chunks (with the separators that were split on) gives back the text
/// without loss. `limit` is normally [`LINE_TEXT_LIMIT`].
pub fn split_for_line(text: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(1);
    let mut chunks = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        // Byte index just past the first `limit` characters, if there are more.
        let Some((cut, _)) = rest.char_indices().nth(limit) else {
            chunks.push(rest.to_owned());
            break;
        };
        let window = &rest[..cut];
        let (end, next) = split_point(window, limit).unwrap_or((cut, cut));
        chunks.push(rest[..end].to_owned());
        rest = &rest[next..];
    }
    chunks
}

/// Where to split `window` (at most `limit` characters): `(end of the
/// chunk, start of the rest)` in bytes, the separator in between. Prefers a
/// paragraph break, then a line break, then a space, each only when the
/// chunk keeps at least half the limit; then any non-empty split; `None`
/// means cut hard.
fn split_point(window: &str, limit: usize) -> Option<(usize, usize)> {
    const SEPARATORS: [&str; 3] = ["\n\n", "\n", " "];
    let min_chars = limit / 2;
    for sep in SEPARATORS {
        if let Some(pos) = window.rfind(sep)
            && pos > 0
            && window[..pos].chars().count() >= min_chars
        {
            return Some((pos, pos + sep.len()));
        }
    }
    SEPARATORS.iter().find_map(|sep| {
        window
            .rfind(sep)
            .filter(|&pos| pos > 0)
            .map(|pos| (pos, pos + sep.len()))
    })
}

/// A row of a Markdown table: the cells without the outer pipes.
fn table_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| c.trim().to_owned()).collect()
}

fn is_table_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.len() > 1
}

/// `|---|:--:|` and the like.
fn is_separator_row(line: &str) -> bool {
    let cells = table_cells(line);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let c = c.trim_start_matches(':').trim_end_matches(':');
            !c.is_empty() && c.chars().all(|ch| ch == '-')
        })
}

/// A thematic break (`---`, `***`, `___`).
fn is_rule(line: &str) -> bool {
    let t: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    t.chars().count() >= 3 && ['-', '*', '_'].iter().any(|&m| t.chars().all(|c| c == m))
}

fn render_table(rows: &[&str], out: &mut Vec<String>) {
    let has_header = rows.len() >= 2 && is_separator_row(rows[1]);
    if !has_header {
        for row in rows {
            let cells: Vec<String> = table_cells(row)
                .iter()
                .map(|c| inline(c))
                .filter(|c| !c.is_empty())
                .collect();
            out.push(cells.join(", "));
        }
        return;
    }
    let header: Vec<String> = table_cells(rows[0]).iter().map(|c| inline(c)).collect();
    for row in &rows[2..] {
        if is_separator_row(row) {
            continue;
        }
        let parts: Vec<String> = table_cells(row)
            .iter()
            .enumerate()
            .filter_map(|(i, cell)| {
                let value = inline(cell);
                if value.is_empty() {
                    return None;
                }
                match header.get(i).filter(|h| !h.is_empty()) {
                    Some(h) => Some(format!("{h}: {value}")),
                    None => Some(value),
                }
            })
            .collect();
        out.push(parts.join(", "));
    }
}

/// Inline Markdown of one line: emphasis, code spans, links.
fn inline(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '`' => {
                let n = run_len(&chars, i, '`');
                if let Some(close) = find_run(&chars, i + n, '`', n) {
                    let inner: String = chars[i + n..close].iter().collect();
                    out.push_str(trim_code_padding(&inner));
                    i = close + n;
                } else {
                    chars[i..i + n].iter().for_each(|&c| out.push(c));
                    i += n;
                }
            }
            '!' if chars.get(i + 1) == Some(&'[') => {
                if let Some((label, url, end)) = parse_link(&chars, i + 1) {
                    push_link(&mut out, &label, &url);
                    i = end;
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            '[' => {
                if let Some((label, url, end)) = parse_link(&chars, i) {
                    push_link(&mut out, &label, &url);
                    i = end;
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            '<' => {
                let rest: String = chars[i + 1..].iter().collect();
                let autolink = (rest.starts_with("http://") || rest.starts_with("https://"))
                    .then(|| rest.find('>'))
                    .flatten()
                    .filter(|&end| !rest[..end].contains(char::is_whitespace));
                if let Some(end) = autolink {
                    out.push_str(&rest[..end]);
                    i += 1 + rest[..end].chars().count() + 1;
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            '*' | '_' => {
                let n = run_len(&chars, i, c);
                match emphasis_close(&chars, i, n) {
                    Some(close) => {
                        let inner: String = chars[i + n..close].iter().collect();
                        out.push_str(&inline(&inner));
                        i = close + n;
                    }
                    None => {
                        chars[i..i + n].iter().for_each(|&c| out.push(c));
                        i += n;
                    }
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

fn run_len(chars: &[char], at: usize, c: char) -> usize {
    chars[at..].iter().take_while(|&&x| x == c).count()
}

/// The next run of exactly `n` `c` characters at or after `from`.
fn find_run(chars: &[char], from: usize, c: char, n: usize) -> Option<usize> {
    let mut j = from;
    while j < chars.len() {
        if chars[j] == c {
            let len = run_len(chars, j, c);
            if len == n {
                return Some(j);
            }
            j += len;
        } else {
            j += 1;
        }
    }
    None
}

fn trim_code_padding(inner: &str) -> &str {
    if inner.len() >= 2
        && inner.starts_with(' ')
        && inner.ends_with(' ')
        && !inner.trim().is_empty()
    {
        &inner[1..inner.len() - 1]
    } else {
        inner
    }
}

/// The closing delimiter of an emphasis run of `n` markers at `open`, if
/// the run opens emphasis: followed by a non-space, a matching run later
/// preceded by a non-space; `_` only at word boundaries (`snake_case`
/// stays).
fn emphasis_close(chars: &[char], open: usize, n: usize) -> Option<usize> {
    let c = chars[open];
    if n > 3 {
        return None;
    }
    let after = *chars.get(open + n)?;
    if after.is_whitespace() {
        return None;
    }
    if c == '_' && open > 0 && chars[open - 1].is_alphanumeric() {
        return None;
    }
    let mut j = open + n;
    while j < chars.len() {
        if chars[j] == c {
            let len = run_len(chars, j, c);
            let before = chars[j - 1];
            let next = chars.get(j + len);
            let word_ok = c != '_' || next.is_none_or(|x| !x.is_alphanumeric());
            if len == n && j > open + n && !before.is_whitespace() && word_ok {
                return Some(j);
            }
            j += len;
        } else {
            j += 1;
        }
    }
    None
}

/// `[label](url)` starting at `open` (the `[`): label, url and the index
/// after `)`.
fn parse_link(chars: &[char], open: usize) -> Option<(String, String, usize)> {
    let mut depth = 0usize;
    let mut close = None;
    for (k, &ch) in chars.iter().enumerate().skip(open) {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(k);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let url_start = close + 2;
    let url_end = url_start + chars[url_start..].iter().position(|&c| c == ')')?;
    let url: String = chars[url_start..url_end].iter().collect();
    let url = url.trim();
    // `[text](url "title")`: keep the url only.
    let url = url.split_whitespace().next().unwrap_or("").to_owned();
    if url.is_empty() {
        return None;
    }
    let label: String = chars[open + 1..close].iter().collect();
    Some((inline(&label), url, url_end + 1))
}

fn push_link(out: &mut String, label: &str, url: &str) {
    let label = label.trim();
    if label.is_empty() || label == url {
        out.push_str(url);
    } else {
        out.push_str(label);
        out.push_str(" (");
        out.push_str(url);
        out.push(')');
    }
}

/// `# Heading` → `Heading` (closing `#`s dropped too).
fn strip_heading(line: &str) -> Option<String> {
    let t = line.trim_start();
    let hashes = t.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &t[hashes..];
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim();
    let rest = rest.trim_end_matches('#').trim_end();
    Some(rest.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_unchanged() {
        for t in [
            "Hello, world.\n\nSecond paragraph with 2 * 3 = 6 and snake_case_name.",
            "・第一項\n・第二項\n1. 編號",
            "2330 TSMC: close 1,050, +1.2%",
            "a_b and x*y and 5 * 3 * 2",
            "price: $5 [note] (see below)",
            "- dash list\n- item",
            "",
        ] {
            assert_eq!(to_plain_text(t), t, "{t:?}");
        }
    }

    #[test]
    fn table_becomes_lines() {
        let md = "Prices:\n\n| Code | Name | Close |\n|---|:---:|--:|\n| 2330 | **TSMC** | 1,050 |\n| 2317 | 鴻海 |  |\n\nDone.";
        assert_eq!(
            to_plain_text(md),
            "Prices:\n\nCode: 2330, Name: TSMC, Close: 1,050\nCode: 2317, Name: 鴻海\n\nDone."
        );
    }

    #[test]
    fn table_without_header_separator() {
        assert_eq!(to_plain_text("| a | b |\n| c | d |"), "a, b\nc, d");
    }

    #[test]
    fn emphasis_and_headings() {
        assert_eq!(
            to_plain_text(
                "# Title\n## Sub ##\nThis is **bold**, __also__, *it* and _em_.\n#hashtag"
            ),
            "Title\nSub\nThis is bold, also, it and em.\n#hashtag"
        );
        assert_eq!(to_plain_text("***both***"), "both");
        assert_eq!(to_plain_text("**未閉合"), "**未閉合");
    }

    #[test]
    fn links_and_code() {
        assert_eq!(
            to_plain_text("See [the docs](https://example.com/a_b) or <https://x.y/z>."),
            "See the docs (https://example.com/a_b) or https://x.y/z."
        );
        assert_eq!(
            to_plain_text("[https://a.b](https://a.b) ![logo](https://i.png)"),
            "https://a.b logo (https://i.png)"
        );
        assert_eq!(
            to_plain_text("Run `cargo test` now; `` a`b ``"),
            "Run cargo test now; a`b"
        );
    }

    #[test]
    fn code_fences_keep_content() {
        let md = "Before\n```rust\nlet x = **y**;\n| not | table |\n```\nAfter";
        assert_eq!(
            to_plain_text(md),
            "Before\nlet x = **y**;\n| not | table |\nAfter"
        );
    }

    #[test]
    fn bullets_and_rules() {
        assert_eq!(
            to_plain_text("* one\n* **two**\n---\n+ three"),
            "・one\n・two\n・three"
        );
    }

    #[test]
    fn cjk_markdown() {
        assert_eq!(
            to_plain_text("## 今日重點\n**台積電**收盤 1,050 元，漲 *1.2%*。"),
            "今日重點\n台積電收盤 1,050 元，漲 1.2%。"
        );
    }

    /// Rebuilds the text from the chunks, allowing one separator between
    /// consecutive chunks.
    fn rejoins(text: &str, chunks: &[String]) -> bool {
        fn go(rest: &str, chunks: &[String]) -> bool {
            match chunks.split_first() {
                None => rest.is_empty(),
                Some((first, more)) => {
                    let Some(after) = rest.strip_prefix(first.as_str()) else {
                        return false;
                    };
                    if more.is_empty() {
                        return after.is_empty();
                    }
                    ["\n\n", "\n", " ", ""]
                        .iter()
                        .any(|sep| after.strip_prefix(sep).is_some_and(|r| go(r, more)))
                }
            }
        }
        go(text, chunks)
    }

    fn check(text: &str, limit: usize) -> Vec<String> {
        let chunks = split_for_line(text, limit);
        for c in &chunks {
            assert!(!c.is_empty(), "empty chunk in {chunks:?}");
            assert!(c.chars().count() <= limit, "chunk over {limit}: {c:?}");
        }
        assert!(rejoins(text, &chunks), "lossy: {chunks:?}");
        chunks
    }

    #[test]
    fn short_and_empty_input() {
        assert!(split_for_line("", 10).is_empty());
        assert_eq!(check("hello", 10), vec!["hello"]);
        assert_eq!(check("0123456789", 10), vec!["0123456789"]);
    }

    #[test]
    fn prefers_paragraphs_then_lines_then_spaces() {
        assert_eq!(
            check("aaaa bbbb\ncccc\n\ndddd", 16),
            vec!["aaaa bbbb\ncccc", "dddd"]
        );
        assert_eq!(
            check("aaaa bbbb\ncccc dddd", 16),
            vec!["aaaa bbbb", "cccc dddd"]
        );
        assert_eq!(
            check("aaaa bbbb cccc dddd", 16),
            vec!["aaaa bbbb cccc", "dddd"]
        );
    }

    #[test]
    fn overlong_word_is_cut_hard() {
        assert_eq!(check("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        assert_eq!(
            check("x abcdefghijkl", 5),
            vec!["x", "abcde", "fghij", "kl"]
        );
    }

    #[test]
    fn counts_chars_not_bytes() {
        let text = "台積電今日收盤上漲百分之一點二".repeat(50);
        let chunks = check(&text, 100);
        assert_eq!(chunks.len(), (text.chars().count()).div_ceil(100));
        assert!(chunks.iter().all(|c| c.chars().count() <= 100));
        let emoji = "😀".repeat(25);
        assert_eq!(check(&emoji, 10).len(), 3);
    }

    #[test]
    fn long_mixed_text_respects_limit() {
        let para = "這是一段中文說明，含有 English words 與數字 12345。\n".repeat(40);
        let text = format!("{para}\n{para}\n{}", "z".repeat(300));
        let chunks = check(&text, 250);
        assert!(chunks.len() > 1);
        let chunks = check(&text, LINE_TEXT_LIMIT);
        assert_eq!(chunks.len(), 1);
    }

    #[test]
    fn separators_only_and_zero_limit() {
        check("\n\n\n\n\n", 2);
        check("     ", 2);
        // A zero limit behaves like 1 instead of looping forever.
        assert_eq!(split_for_line("a b", 0), vec!["a", " ", "b"]);
    }
}
