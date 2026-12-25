//! Splitting long replies into Discord-sized messages.
//!
//! Lengths are counted in Unicode scalar values (`char`s), which is how
//! Discord counts its message limit. Splits never fall inside a `char`.

/// Maximum length of one Discord message.
pub const DISCORD_MESSAGE_LIMIT: usize = 2000;

const FENCE: &str = "```";
/// Appended to a chunk that ends inside a code block.
const CLOSE_FENCE: &str = "\n```";
/// Longest language tag carried over when a code block is reopened.
const MAX_LANG_CHARS: usize = 32;
/// Smallest supported limit: a reopened fence plus a closing fence must
/// leave room for content.
const MIN_LIMIT: usize = 64;

/// Split `text` into messages of at most `limit` chars.
///
/// Prefers paragraph breaks, then line breaks, then whitespace, as long as
/// the chunk stays at least half full; otherwise cuts hard. When a cut falls
/// inside a fenced code block, the chunk is closed with a fence and the next
/// chunk reopens it with the same language tag. A code block left open at
/// the end of `text` is closed. Empty input yields no chunks.
///
/// # Panics
/// If `limit` is smaller than 64.
pub fn split_message(text: &str, limit: usize) -> Vec<String> {
    assert!(limit >= MIN_LIMIT, "message limit too small: {limit}");
    let mut text = text.trim_end().trim_start_matches('\n').to_owned();
    if fence_state(&text, None).is_some() {
        // Close a code block the author left open, so every chunk balances.
        text.push_str(CLOSE_FENCE);
    }
    let mut chunks = Vec::new();
    let mut rest = text.as_str();
    // Opening fence line (e.g. "```rust") if `rest` starts inside a code block.
    let mut open: Option<String> = None;

    while !rest.is_empty() {
        let prefix = open.as_ref().map(|f| format!("{f}\n")).unwrap_or_default();
        let budget = limit - char_len(&prefix);
        if char_len(rest) <= budget {
            chunks.push(prefix + rest);
            break;
        }

        let mut cut = choose_cut(rest, budget);
        let mut state = fence_state(&rest[..cut], open.clone());
        if state.is_some() {
            // The chunk will need a closing fence; make room for it.
            cut = choose_cut(rest, budget - CLOSE_FENCE.len());
            state = fence_state(&rest[..cut], open.clone());
        }

        let body = &rest[..cut];
        let mut chunk = prefix;
        match state {
            Some(_) => {
                chunk.push_str(body.trim_end_matches('\n'));
                chunk.push_str(CLOSE_FENCE);
            }
            None => chunk.push_str(body.trim_end()),
        }
        if !chunk.trim().is_empty() {
            chunks.push(chunk);
        }

        rest = &rest[cut..];
        if state.is_none() {
            rest = rest.trim_start_matches('\n');
        }
        open = state;
    }
    chunks
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Byte offset of the end of the first `chars` chars of `s`.
fn byte_offset(s: &str, chars: usize) -> usize {
    s.char_indices().nth(chars).map_or(s.len(), |(i, _)| i)
}

/// Pick a cut point (byte offset, on a char boundary, > 0) such that
/// `rest[..cut]` has at most `budget` chars.
fn choose_cut(rest: &str, budget: usize) -> usize {
    let end = byte_offset(rest, budget.max(1));
    let window = &rest[..end];
    let min = window.len() / 2;
    let paragraph = window.rfind("\n\n").map(|i| i + 2);
    let line = window.rfind('\n').map(|i| i + 1);
    let space = window
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8());
    [paragraph, line, space]
        .into_iter()
        .flatten()
        .find(|&cut| cut > min && cut < rest.len())
        .unwrap_or(end)
}

/// Code-block state after `text`, starting from `open`: the opening fence
/// line if `text` ends inside a code block.
fn fence_state(text: &str, mut open: Option<String>) -> Option<String> {
    for line in text.split('\n') {
        if let Some(info) = line.trim_start().strip_prefix(FENCE) {
            open = match open {
                Some(_) => None,
                None => Some(fence_line(info)),
            };
        }
    }
    open
}

fn fence_line(info: &str) -> String {
    let lang: String = info
        .split_whitespace()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| *c != '`')
        .take(MAX_LANG_CHARS)
        .collect();
    format!("{FENCE}{lang}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = DISCORD_MESSAGE_LIMIT;

    fn assert_valid(chunks: &[String], limit: usize) {
        for (i, c) in chunks.iter().enumerate() {
            assert!(char_len(c) <= limit, "chunk {i} has {} chars", char_len(c));
            assert!(!c.trim().is_empty(), "chunk {i} is empty");
            let fences = c
                .split('\n')
                .filter(|l| l.trim_start().starts_with(FENCE))
                .count();
            assert_eq!(fences % 2, 0, "chunk {i} has unbalanced fences:\n{c}");
        }
    }

    /// Non-whitespace content, with fences removed.
    fn content(s: &str) -> String {
        s.split('\n')
            .filter(|l| !l.trim_start().starts_with(FENCE))
            .flat_map(|l| l.chars())
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    #[test]
    fn short_text_is_one_chunk() {
        assert_eq!(split_message("hello", LIMIT), vec!["hello"]);
        assert!(split_message("", LIMIT).is_empty());
        assert!(split_message(" \n\n ", LIMIT).is_empty());
    }

    #[test]
    fn exact_boundary() {
        let text = "a".repeat(LIMIT);
        assert_eq!(split_message(&text, LIMIT), vec![text.clone()]);

        let text = "a".repeat(LIMIT + 1);
        let chunks = split_message(&text, LIMIT);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), LIMIT);
        assert_eq!(chunks[1], "a");
    }

    #[test]
    fn long_text_prefers_paragraphs_then_lines() {
        let para = "word ".repeat(150); // 750 chars
        let text = format!("{para}\n\n{para}\n\n{para}");
        let chunks = split_message(&text, LIMIT);
        assert_valid(&chunks, LIMIT);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], format!("{para}\n\n{}", para.trim_end()));
        assert_eq!(chunks[1], para.trim_end());

        let lines: Vec<String> = (0..300).map(|i| format!("line number {i}")).collect();
        let text = lines.join("\n");
        let chunks = split_message(&text, LIMIT);
        assert_valid(&chunks, LIMIT);
        assert!(chunks.len() >= 2);
        // Every chunk consists of whole lines.
        let rejoined: Vec<&str> = chunks.iter().flat_map(|c| c.split('\n')).collect();
        assert_eq!(
            rejoined,
            lines.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    #[test]
    fn cjk_text_is_split_on_char_boundaries() {
        let text = "漢字テキスト".repeat(500); // 3000 chars, 9000 bytes
        let chunks = split_message(&text, LIMIT);
        assert_valid(&chunks, LIMIT);
        assert_eq!(chunks.len(), 2);
        assert_eq!(char_len(&chunks[0]), LIMIT);
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn mixed_cjk_and_emoji_never_exceeds_limit() {
        let text = "這是一段中文，包含 emoji 🎉🚀 與標點。\n".repeat(200);
        let chunks = split_message(&text, LIMIT);
        assert_valid(&chunks, LIMIT);
        assert_eq!(content(&chunks.concat()), content(&text));
    }

    #[test]
    fn code_block_across_chunks_is_closed_and_reopened() {
        let code: String = (0..200)
            .map(|i| format!("    let value_{i} = compute({i});\n"))
            .collect();
        let text = format!("Here is the code:\n\n```rust\n{code}```\n\nDone.");
        let chunks = split_message(&text, LIMIT);
        assert_valid(&chunks, LIMIT);
        assert!(chunks.len() >= 4, "{}", chunks.len());
        assert!(chunks[0].starts_with("Here is the code:"));
        assert!(chunks[0].ends_with("\n```"));
        for c in &chunks[1..chunks.len() - 1] {
            assert!(c.starts_with("```rust\n"), "{c}");
            assert!(c.ends_with("\n```"), "{c}");
        }
        assert!(chunks.last().unwrap().ends_with("Done."));
        assert_eq!(content(&chunks.concat()), content(&text));
    }

    #[test]
    fn code_block_without_newlines_is_hard_cut_within_limit() {
        let text = format!("```\n{}\n```", "x".repeat(5000));
        let chunks = split_message(&text, LIMIT);
        assert_valid(&chunks, LIMIT);
        for c in &chunks {
            assert!(c.starts_with("```\n") && c.ends_with("\n```"), "{c}");
        }
        assert_eq!(content(&chunks.concat()), content(&text));
    }

    #[test]
    fn closed_block_is_not_reopened() {
        let text = format!("```py\nprint(1)\n```\n\n{}", "z ".repeat(1500));
        let chunks = split_message(&text, LIMIT);
        assert_valid(&chunks, LIMIT);
        assert!(chunks[0].starts_with("```py\nprint(1)\n```"));
        assert!(chunks[1..].iter().all(|c| !c.contains(FENCE)));
    }

    #[test]
    fn small_limits_hold_for_many_shapes() {
        let samples = [
            "a ".repeat(500),
            "長".repeat(333),
            format!("intro\n```js\n{}```\nafter", "console.log(1);\n".repeat(40)),
            format!("```\n{}", "unterminated\n".repeat(50)),
        ];
        for limit in [64, 100, 257] {
            for s in &samples {
                let chunks = split_message(s, limit);
                assert_valid(&chunks, limit);
                assert_eq!(content(&chunks.concat()), content(s), "limit {limit}");
            }
        }
    }

    #[test]
    fn long_language_tag_is_truncated() {
        let lang = "l".repeat(100);
        let text = format!("```{lang}\n{}```", "code line\n".repeat(300));
        let chunks = split_message(&text, LIMIT);
        assert_valid(&chunks, LIMIT);
        assert!(chunks[1].starts_with(&format!("```{}\n", "l".repeat(MAX_LANG_CHARS))));
    }
}
