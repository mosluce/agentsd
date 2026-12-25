//! Helpers for the append-only conversation history (design D4).
//!
//! Stored messages are never edited. Two situations still need care so that
//! every request is a valid alternation of `user` / `assistant` turns:
//!
//! - An assistant message whose `tool_use` blocks never got results (the run
//!   crashed, timed out, or stopped without running them) is answered by
//!   *appending* a user message with an error `tool_result` per block.
//! - That repair (or a run that failed before the model answered) can leave
//!   two user messages in a row. When building a request, consecutive
//!   messages of the same role are merged into one turn (content blocks
//!   concatenated in order); the stored rows stay untouched. The merge is
//!   deterministic, so the request prefix stays cacheable.

use agents_core::tool::ToolOutput;
use agents_store::{MessageRole, StoredMessage};
use serde_json::{Value, json};

/// Content of the error result appended for a tool call that never finished.
pub const INTERRUPTED: &str = "執行中斷 (interrupted): the run ended before this tool call finished; it may or may not have taken effect.";

/// Content of the error result for tool calls that were not executed because
/// the response was cut off at the output limit.
pub const NOT_EXECUTED_TRUNCATED: &str =
    "not executed: the response was cut off at the output token limit";

/// Content of the error result for tool calls in a response that ended the
/// run without executing them (refusal, unexpected stop reason).
pub const NOT_EXECUTED: &str = "not executed: the run ended before this tool call ran";

/// One `tool_use` block of an assistant response.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub input: Value,
}

/// The `tool_use` blocks of an assistant message content, in block order.
/// Blocks without an `id` cannot be answered and are skipped.
pub fn tool_uses(content: &Value) -> Vec<ToolUse> {
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(|b| {
            Some(ToolUse {
                id: b.get("id")?.as_str()?.to_owned(),
                name: b
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                input: b.get("input").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// A `tool_result` block.
pub fn tool_result_block(tool_use_id: &str, output: &ToolOutput) -> Value {
    json!({
        "type": "tool_result",
        "tool_use_id": tool_use_id,
        "content": output.content,
        "is_error": output.is_error,
    })
}

/// User message content answering every call in `uses` with the same error.
pub fn error_results(uses: &[ToolUse], message: &str) -> Value {
    let out = ToolOutput::error(message);
    Value::Array(
        uses.iter()
            .map(|u| tool_result_block(&u.id, &out))
            .collect(),
    )
}

/// If the last stored message is an assistant message with `tool_use`
/// blocks, the user message content that answers them with "interrupted".
pub fn interrupted_repair(history: &[StoredMessage]) -> Option<Value> {
    let last = history.last()?;
    if last.role != MessageRole::Assistant {
        return None;
    }
    let uses = tool_uses(&last.content);
    (!uses.is_empty()).then(|| error_results(&uses, INTERRUPTED))
}

fn as_blocks(content: Value) -> Vec<Value> {
    match content {
        Value::Array(blocks) => blocks,
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        other => vec![other],
    }
}

fn is_blank_text(b: &Value) -> bool {
    b.get("type").and_then(Value::as_str) == Some("text")
        && b.get("text")
            .and_then(Value::as_str)
            .is_none_or(|t| t.trim().is_empty())
}

/// `content` without blank text blocks, which providers reject (older
/// stored user messages may carry one, e.g. a mention-only LINE message);
/// `None` when nothing is left.
fn without_blank_text(content: Value) -> Option<Value> {
    match content {
        Value::String(s) if s.trim().is_empty() => None,
        Value::Array(mut blocks) => {
            blocks.retain(|b| !is_blank_text(b));
            (!blocks.is_empty()).then_some(Value::Array(blocks))
        }
        other => Some(other),
    }
}

/// The request `messages` for a stored history: blank text blocks are
/// dropped and consecutive messages of the same role are merged into one
/// turn.
pub fn request_messages(history: &[StoredMessage]) -> Vec<Value> {
    merged_messages(history)
}

/// [`request_messages`] over any sequence of stored messages (the
/// compacted history is a summary message followed by part of the stored
/// one, conversation-compaction D4).
pub(crate) fn merged_messages<'a>(
    history: impl IntoIterator<Item = &'a StoredMessage>,
) -> Vec<Value> {
    let mut out: Vec<(MessageRole, Value)> = Vec::new();
    for m in history {
        let Some(content) = without_blank_text(m.content.clone()) else {
            continue;
        };
        match out.last_mut() {
            Some((role, prev)) if *role == m.role => {
                let mut blocks = as_blocks(std::mem::take(prev));
                blocks.extend(as_blocks(content));
                *prev = Value::Array(blocks);
            }
            _ => out.push((m.role, content)),
        }
    }
    out.into_iter()
        .map(|(role, content)| json!({"role": role.as_str(), "content": content}))
        .collect()
}

/// Cuts `content` to at most `max_bytes` bytes (on a character boundary),
/// ending with a note that it was truncated.
pub fn truncate_content(content: &mut String, max_bytes: usize) {
    if content.len() <= max_bytes {
        return;
    }
    // Prefer the descriptive note, fall back to a short marker, and drop the
    // marker entirely when even that does not fit: the result must never
    // exceed `max_bytes`.
    let long_note = format!("\n[truncated: tool result exceeded {max_bytes} bytes]");
    let note = [long_note.as_str(), "[truncated]"]
        .into_iter()
        .find(|n| n.len() <= max_bytes)
        .unwrap_or("");
    let mut end = max_bytes - note.len();
    while !content.is_char_boundary(end) {
        end -= 1;
    }
    content.truncate(end);
    content.push_str(note);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(seq: u32, role: MessageRole, content: Value) -> StoredMessage {
        StoredMessage { seq, role, content }
    }

    #[test]
    fn extracts_tool_uses_in_order() {
        let c = json!([
            {"type": "thinking", "thinking": "", "signature": "s"},
            {"type": "tool_use", "id": "a", "name": "bash", "input": {"command": "ls"}},
            {"type": "text", "text": "x"},
            {"type": "tool_use", "id": "b", "name": "other", "input": {}},
        ]);
        let uses = tool_uses(&c);
        assert_eq!(uses.len(), 2);
        assert_eq!(uses[0].id, "a");
        assert_eq!(uses[1].name, "other");
    }

    #[test]
    fn repair_only_for_trailing_assistant_tool_use() {
        let tu = json!([{"type": "tool_use", "id": "t1", "name": "bash", "input": {}}]);
        let h = vec![
            msg(1, MessageRole::User, json!("hi")),
            msg(2, MessageRole::Assistant, tu.clone()),
        ];
        let fix = interrupted_repair(&h).unwrap();
        assert_eq!(fix[0]["tool_use_id"], "t1");
        assert_eq!(fix[0]["is_error"], true);
        assert!(fix[0]["content"].as_str().unwrap().contains("執行中斷"));

        let mut answered = h.clone();
        answered.push(msg(3, MessageRole::User, fix));
        assert!(interrupted_repair(&answered).is_none());
        let text_only = vec![msg(
            1,
            MessageRole::Assistant,
            json!([{"type": "text", "text": "x"}]),
        )];
        assert!(interrupted_repair(&text_only).is_none());
        assert!(interrupted_repair(&[]).is_none());
    }

    #[test]
    fn consecutive_same_role_messages_are_merged() {
        let h = vec![
            msg(1, MessageRole::User, json!("first")),
            msg(
                2,
                MessageRole::User,
                json!([{"type": "text", "text": "second"}]),
            ),
            msg(
                3,
                MessageRole::Assistant,
                json!([{"type": "text", "text": "r"}]),
            ),
        ];
        let m = request_messages(&h);
        assert_eq!(m.len(), 2);
        assert_eq!(
            m[0],
            json!({"role": "user", "content": [
                {"type": "text", "text": "first"},
                {"type": "text", "text": "second"},
            ]})
        );
        assert_eq!(m[1]["role"], "assistant");
    }

    #[test]
    fn blank_text_blocks_are_dropped() {
        let h = vec![
            msg(
                1,
                MessageRole::User,
                json!([{"type": "text", "text": "[context] t"}, {"type": "text", "text": ""}]),
            ),
            msg(
                2,
                MessageRole::Assistant,
                json!([{"type": "text", "text": " \n"}]),
            ),
            msg(3, MessageRole::User, json!("")),
            msg(
                4,
                MessageRole::User,
                json!([{"type": "text", "text": "hi"}]),
            ),
        ];
        assert_eq!(
            request_messages(&h),
            vec![json!({"role": "user", "content": [
                {"type": "text", "text": "[context] t"},
                {"type": "text", "text": "hi"},
            ]})]
        );
    }

    #[test]
    fn truncation_respects_limit_and_char_boundaries() {
        let mut s = "é".repeat(1000);
        truncate_content(&mut s, 200);
        assert!(s.len() <= 200);
        assert!(s.contains("[truncated"));
        let mut short = "ok".to_owned();
        truncate_content(&mut short, 200);
        assert_eq!(short, "ok");
    }

    #[test]
    fn truncation_never_exceeds_tiny_limits() {
        for limit in 0..60 {
            let mut s = "é".repeat(300);
            truncate_content(&mut s, limit);
            assert!(s.len() <= limit, "limit {limit}: {} bytes", s.len());
        }
        let mut s = "x".repeat(500);
        truncate_content(&mut s, 12);
        assert_eq!(s, "x[truncated]");
    }
}
