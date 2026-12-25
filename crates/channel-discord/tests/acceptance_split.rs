//! Acceptance tests for task 8.4 message splitting ("回覆格式與長度").

use agents_channel_discord::{DISCORD_MESSAGE_LIMIT, split_message};

const LIMIT: usize = DISCORD_MESSAGE_LIMIT;

fn is_fence(line: &str) -> bool {
    line.trim_start().starts_with("```")
}

/// Every chunk fits and every chunk has balanced code fences.
fn assert_valid(chunks: &[String]) {
    assert!(!chunks.is_empty());
    for (i, c) in chunks.iter().enumerate() {
        let n = c.chars().count();
        assert!(n <= LIMIT, "chunk {i} has {n} chars");
        assert!(!c.trim().is_empty(), "chunk {i} is blank");
        let fences = c.lines().filter(|l| is_fence(l)).count();
        assert_eq!(fences % 2, 0, "chunk {i} has unbalanced fences:\n{c}");
    }
}

/// Non-whitespace content with fence lines removed, for comparison.
fn content(text: &str) -> String {
    text.lines()
        .filter(|l| !is_fence(l))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect()
}

fn assert_preserved(original: &str, chunks: &[String]) {
    // Chunks are separate messages: join them on line boundaries.
    assert_eq!(
        content(original),
        content(&chunks.join("\n")),
        "content changed; chunks: {chunks:#?}"
    );
}

#[test]
fn limit_constant_is_discord_limit() {
    assert_eq!(DISCORD_MESSAGE_LIMIT, 2000);
}

#[test]
fn short_text_is_one_unchanged_chunk() {
    assert_eq!(split_message("hello", LIMIT), vec!["hello"]);
    let code = "```rust\nfn main() {}\n```";
    assert_eq!(split_message(code, LIMIT), vec![code]);
}

#[test]
fn exactly_limit_is_one_chunk_and_one_more_is_two() {
    let exact = "a".repeat(LIMIT);
    assert_eq!(split_message(&exact, LIMIT), vec![exact.clone()]);
    let over = "a".repeat(LIMIT + 1);
    let chunks = split_message(&over, LIMIT);
    assert_eq!(chunks.len(), 2);
    assert_valid(&chunks);
    assert_eq!(chunks.concat(), over);
}

#[test]
fn exactly_limit_cjk_is_one_chunk() {
    // 2000 CJK chars are 6000 bytes but only 2000 characters.
    let exact = "測".repeat(LIMIT);
    assert_eq!(split_message(&exact, LIMIT), vec![exact.clone()]);
}

#[test]
fn long_cjk_and_emoji_text_never_breaks_a_char() {
    let text = "這是一段很長的中文說明，沒有任何空白或換行🙂".repeat(300);
    let chunks = split_message(&text, LIMIT);
    assert!(chunks.len() >= 3);
    assert_valid(&chunks);
    // Splitting on char boundaries means concatenation is lossless.
    assert_eq!(chunks.concat(), text);
}

#[test]
fn prefers_paragraph_boundaries() {
    let para = "word ".repeat(150).trim_end().to_owned(); // 749 chars
    let text = [para.as_str(); 5].join("\n\n");
    let chunks = split_message(&text, LIMIT);
    assert_valid(&chunks);
    for c in &chunks {
        // No paragraph is cut in the middle.
        for p in c.split("\n\n") {
            assert_eq!(p, para, "paragraph split mid-way");
        }
    }
    assert_preserved(&text, &chunks);
}

#[test]
fn prefers_line_boundaries() {
    let text: String = (0..300).map(|i| format!("item number {i:03}\n")).collect();
    let chunks = split_message(&text, LIMIT);
    assert_valid(&chunks);
    for c in &chunks {
        for line in c.lines() {
            assert!(line.starts_with("item number "), "broken line {line:?}");
            assert_eq!(line.len(), "item number 000".len());
        }
    }
}

#[test]
fn long_code_block_is_closed_and_reopened_with_language() {
    let body: String = (0..300)
        .map(|i| format!("    let value_{i} = compute({i});\n"))
        .collect();
    let text = format!("Here is the code:\n\n```rust\n{body}```\n\nThat's all.");
    let chunks = split_message(&text, LIMIT);
    assert!(chunks.len() >= 5);
    assert_valid(&chunks);
    for c in &chunks[1..chunks.len() - 1] {
        assert!(c.starts_with("```rust\n"), "not reopened with lang:\n{c}");
        assert!(c.ends_with("```"), "not closed:\n{c}");
    }
    assert!(chunks[0].ends_with("```"));
    assert!(chunks.last().unwrap().contains("That's all."));
    assert_preserved(&text, &chunks);
    // Every code line survives intact.
    let lines: Vec<&str> = chunks.iter().flat_map(|c| c.lines()).collect();
    for i in 0..300 {
        let expected = format!("    let value_{i} = compute({i});");
        assert!(lines.contains(&expected.as_str()), "lost {expected}");
    }
}

#[test]
fn code_block_with_one_huge_line_is_hard_cut_but_fenced() {
    let text = format!("```\n{}\n```", "x".repeat(5000));
    let chunks = split_message(&text, LIMIT);
    assert_valid(&chunks);
    for c in &chunks {
        assert!(c.starts_with("```"), "{}", &c[..10]);
        assert!(c.ends_with("```"));
    }
    assert_preserved(&text, &chunks);
}

#[test]
fn cjk_code_block_across_chunks() {
    let body: String = (0..200)
        .map(|i| format!("# 註解第{i}行：測試資料\n"))
        .collect();
    let text = format!("```python\n{body}```");
    let chunks = split_message(&text, LIMIT);
    assert!(chunks.len() >= 2);
    assert_valid(&chunks);
    assert!(chunks[1].starts_with("```python\n"));
    assert_preserved(&text, &chunks);
}

#[test]
fn several_code_blocks_and_prose_mixed() {
    let block = format!("```js\n{}```", "console.log('hi');\n".repeat(40));
    let prose = "Some explanation sentence here. ".repeat(20);
    let text = (0..10)
        .map(|_| format!("{prose}\n\n{block}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let chunks = split_message(&text, LIMIT);
    assert_valid(&chunks);
    assert_preserved(&text, &chunks);
}

#[test]
fn unclosed_code_block_from_the_agent_is_still_balanced() {
    let text = format!("```sh\n{}", "echo hello\n".repeat(400));
    let chunks = split_message(&text, LIMIT);
    assert_valid(&chunks);
    assert_preserved(&text, &chunks);
}

#[test]
fn text_just_over_limit_ending_in_code_block() {
    // The fence that must be appended pushes the chunk over the limit
    // unless room is reserved for it.
    let filler = "a".repeat(LIMIT - 20);
    let text = format!("{filler}\n```\n{}\n```", "b".repeat(30));
    let chunks = split_message(&text, LIMIT);
    assert_valid(&chunks);
    assert_preserved(&text, &chunks);
}

#[test]
fn split_at_every_offset_around_a_fence_is_valid() {
    // Move the code block across the 2000-char boundary one char at a time.
    for pad in (1900..2010).step_by(3) {
        let text = format!(
            "{}\n```toml\n{}```\nend",
            "p".repeat(pad),
            "key = 1\n".repeat(20)
        );
        let chunks = split_message(&text, LIMIT);
        assert_valid(&chunks);
        assert_preserved(&text, &chunks);
    }
}

#[test]
fn empty_and_whitespace_input_produce_no_messages() {
    assert!(split_message("", LIMIT).is_empty());
    assert!(split_message("  \n\n ", LIMIT).is_empty());
}
