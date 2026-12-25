//! Whether a session message addresses the session's agent
//! (console-webchat D11).
//!
//! A mention is `@<agent id>` (ASCII case-insensitive) where
//!
//! * the character before `@` is not an ASCII letter or digit, nor one of
//!   `_ - . + @` (so `team@helper` and other e-mail addresses are not
//!   mentions, while CJK text may run straight into it: `幫我@helper`);
//! * the character after the id is not an id character (ASCII letter,
//!   digit, `_`, `-`), and not a `.` followed by an ASCII letter or digit
//!   (so `@helper.example` is a domain, while `@helper.` ends a sentence).

/// Whether `text` mentions the agent with id `agent_id`.
pub fn mentions(text: &str, agent_id: &str) -> bool {
    if agent_id.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let id = agent_id.as_bytes();
    let mut from = 0;
    while let Some(off) = text[from..].find('@') {
        let at = from + off;
        from = at + 1;
        if let Some(prev) = text[..at].chars().next_back()
            && (prev.is_ascii_alphanumeric() || matches!(prev, '_' | '-' | '.' | '+' | '@'))
        {
            continue;
        }
        let start = at + 1;
        let end = start + id.len();
        if end > bytes.len() || !bytes[start..end].eq_ignore_ascii_case(id) {
            continue;
        }
        let rest = &bytes[end..];
        let ends = match rest.first() {
            None => true,
            Some(&c) if c.is_ascii_alphanumeric() || c == b'_' || c == b'-' => false,
            Some(b'.') => !rest.get(1).is_some_and(|c| c.is_ascii_alphanumeric()),
            Some(_) => true,
        };
        if ends {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::mentions;

    #[test]
    fn plain_mentions() {
        assert!(mentions("@helper 列出本週待辦", "helper"));
        assert!(mentions("請幫忙 @helper", "helper"));
        assert!(mentions("@helper", "helper"));
        assert!(mentions("@HELPER hi", "helper"));
        assert!(mentions("ok @helper, thanks", "helper"));
        assert!(mentions("問一下@helper", "helper"));
        assert!(mentions("@helper：今天呢？", "helper"));
        assert!(mentions("（@helper）", "helper"));
        assert!(mentions("thanks @helper.", "helper"));
        assert!(mentions("line one\n@helper line two", "helper"));
    }

    #[test]
    fn not_mentions() {
        assert!(!mentions("午餐吃什麼？", "helper"));
        assert!(!mentions("寄到 team@helpers.example", "helper"));
        assert!(!mentions("寄到 team@helper.example", "helper"));
        assert!(!mentions("see @helper.example", "helper"));
        assert!(!mentions("@helper2 hi", "helper"));
        assert!(!mentions("@helper-bot hi", "helper"));
        assert!(!mentions("@help hi", "helper"));
        assert!(!mentions("helper hi", "helper"));
        assert!(!mentions("a.@helper", "helper"));
        assert!(!mentions("@@helper", "helper"));
        assert!(!mentions("anything", ""));
    }

    #[test]
    fn a_later_mention_counts() {
        assert!(mentions(
            "mail team@helper.example or ask @helper",
            "helper"
        ));
    }
}
