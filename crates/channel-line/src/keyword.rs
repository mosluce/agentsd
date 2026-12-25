//! Group trigger keyword matching (line-group-keyword-trigger D2): a group
//! text message is addressed to the OA when, after leading whitespace, it
//! starts with the keyword (case-insensitive) followed by whitespace
//! (including U+3000 and newlines) or the end of the message.

/// The text after the keyword and the whitespace that follows it, or `None`
/// when `text` does not start with `keyword` as defined above. An empty
/// keyword never matches.
pub fn strip_keyword<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    if keyword.is_empty() {
        return None;
    }
    let text = text.trim_start();
    let mut rest = text.char_indices();
    for k in keyword.chars() {
        let (_, t) = rest.next()?;
        if !chars_eq_ignore_case(t, k) {
            return None;
        }
    }
    let after = match rest.next() {
        None => return Some(""),
        Some((i, c)) if c.is_whitespace() => &text[i..],
        Some(_) => return None,
    };
    Some(after.trim_start())
}

fn chars_eq_ignore_case(a: char, b: char) -> bool {
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches() {
        for (text, kw, want) in [
            ("oma 幫我整理待辦", "oma", "幫我整理待辦"),
            ("OMA 幫我整理待辦", "oma", "幫我整理待辦"),
            ("Oma 幫我", "OMA", "幫我"),
            ("  oma   hi  ", "oma", "hi  "),
            ("oma\u{3000}幫我查", "oma", "幫我查"),
            ("oma\n幫我查", "oma", "幫我查"),
            ("oma\t幫我查", "oma", "幫我查"),
            ("oma", "oma", ""),
            ("oma   ", "oma", ""),
            ("oma /new", "oma", "/new"),
            ("oma ABCD-EFGH", "oma", "ABCD-EFGH"),
            ("小花 你好", "小花", "你好"),
            ("🌸 hi", "🌸", "hi"),
            ("ÉCLAIR hi", "éclair", "hi"),
        ] {
            assert_eq!(strip_keyword(text, kw), Some(want), "{text:?} / {kw:?}");
        }
    }

    #[test]
    fn does_not_match() {
        for (text, kw) in [
            ("oma幫我查", "oma"),
            ("omaha 好玩嗎", "oma"),
            ("我覺得 oma 很好用", "oma"),
            ("om", "oma"),
            ("", "oma"),
            ("oma hi", ""),
            ("小花園很漂亮", "小花"),
            ("@oma hi", "oma"),
            ("oma, hi", "oma"),
        ] {
            assert_eq!(strip_keyword(text, kw), None, "{text:?} / {kw:?}");
        }
    }
}
