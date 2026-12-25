//! Complete Messages response assembled from the SSE stream.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A complete assistant response.
#[derive(Debug, Clone, PartialEq)]
pub struct MessagesResponse {
    pub id: String,
    /// Model id as reported by the provider (Bedrock ids keep their prefix).
    pub model: String,
    /// Raw content blocks in index order. Blocks the platform does not model
    /// (`thinking`, `redacted_thinking`, server tool blocks, …) are kept as
    /// parsed so they can be sent back unchanged.
    ///
    /// A `tool_use` block whose streamed input was not valid JSON keeps the
    /// raw text as a JSON string under `input` (see [`crate::sse`]).
    pub content: Vec<Value>,
    pub stop_reason: StopReason,
    pub usage: Usage,
    /// Context edits the provider applied to this call's prompt (final
    /// `message_delta`'s `context_management.applied_edits`); empty when
    /// none (context-editing D3).
    pub applied_edits: Vec<AppliedEdit>,
}

/// One context edit the provider applied (context-editing D3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedEdit {
    /// Edit type, e.g. `clear_thinking_20251015`, `clear_tool_uses_20250919`.
    pub kind: String,
    /// Tool uses (or thinking turns) cleared.
    pub cleared_count: u64,
    pub cleared_input_tokens: u64,
}

impl MessagesResponse {
    /// Concatenated text of all `text` blocks.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect()
    }

    /// The `tool_use` blocks, in order.
    pub fn tool_uses(&self) -> impl Iterator<Item = &Value> {
        self.content
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
    }
}

impl AppliedEdit {
    /// Parses `context_management.applied_edits`; entries without a `type`
    /// are skipped, missing counts are 0.
    pub fn parse_list(applied_edits: &Value) -> Vec<AppliedEdit> {
        let Some(list) = applied_edits.as_array() else {
            return Vec::new();
        };
        list.iter()
            .filter_map(|e| {
                let kind = e.get("type").and_then(Value::as_str)?;
                let count = e
                    .get("cleared_tool_uses")
                    .or_else(|| e.get("cleared_thinking_turns"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                Some(AppliedEdit {
                    kind: kind.to_string(),
                    cleared_count: count,
                    cleared_input_tokens: e
                        .get("cleared_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                })
            })
            .collect()
    }
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Refusal,
    PauseTurn,
    StopSequence,
    /// An on-demand compaction request produced its summary block
    /// (conversation-compaction D6).
    Compaction,
    Other(String),
}

impl StopReason {
    pub fn parse(s: &str) -> Self {
        match s {
            "end_turn" => Self::EndTurn,
            "tool_use" => Self::ToolUse,
            "max_tokens" => Self::MaxTokens,
            "refusal" => Self::Refusal,
            "pause_turn" => Self::PauseTurn,
            "stop_sequence" => Self::StopSequence,
            "compaction" => Self::Compaction,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::EndTurn => "end_turn",
            Self::ToolUse => "tool_use",
            Self::MaxTokens => "max_tokens",
            Self::Refusal => "refusal",
            Self::PauseTurn => "pause_turn",
            Self::StopSequence => "stop_sequence",
            Self::Compaction => "compaction",
            Self::Other(s) => s,
        }
    }
}

/// Token usage of one model call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
}

impl Usage {
    /// Overwrites the fields present in a provider `usage` object; fields
    /// missing or `null` keep their current value. Streams report usage in
    /// `message_start` and again in `message_delta`; the last value wins.
    ///
    /// When the object carries a non-empty `usage.iterations` list, all four
    /// fields are set to the sum over its entries instead (conversation-
    /// compaction D6): a compaction call reports zeros at the top level and
    /// its real usage in an `{"type": "compaction", ...}` iteration, while a
    /// normal turn's single `{"type": "message", ...}` iteration equals the
    /// top level.
    pub fn merge_json(&mut self, usage: &Value) {
        if let Some(iterations) = usage
            .get("iterations")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            let sum = |name: &str| -> u64 {
                iterations
                    .iter()
                    .filter_map(|i| i.get(name).and_then(Value::as_u64))
                    .fold(0u64, u64::saturating_add)
            };
            self.input_tokens = sum("input_tokens");
            self.output_tokens = sum("output_tokens");
            self.cache_creation_input_tokens = sum("cache_creation_input_tokens");
            self.cache_read_input_tokens = sum("cache_read_input_tokens");
            return;
        }
        let field = |name: &str| usage.get(name).and_then(Value::as_u64);
        if let Some(v) = field("input_tokens") {
            self.input_tokens = v;
        }
        if let Some(v) = field("output_tokens") {
            self.output_tokens = v;
        }
        if let Some(v) = field("cache_creation_input_tokens") {
            self.cache_creation_input_tokens = v;
        }
        if let Some(v) = field("cache_read_input_tokens") {
            self.cache_read_input_tokens = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stop_reason_round_trip() {
        for s in [
            "end_turn",
            "tool_use",
            "max_tokens",
            "refusal",
            "pause_turn",
            "stop_sequence",
            "compaction",
            "model_context_window_exceeded",
        ] {
            assert_eq!(StopReason::parse(s).as_str(), s);
        }
        assert_eq!(
            StopReason::parse("weird"),
            StopReason::Other("weird".into())
        );
    }

    #[test]
    fn usage_merge_keeps_missing_fields() {
        let mut u = Usage::default();
        u.merge_json(
            &json!({"input_tokens": 10, "output_tokens": 1, "cache_read_input_tokens": 5}),
        );
        u.merge_json(&json!({"output_tokens": 42, "cache_creation_input_tokens": null}));
        assert_eq!(
            u,
            Usage {
                input_tokens: 10,
                output_tokens: 42,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 5
            }
        );
    }

    #[test]
    fn usage_iterations_sum_replaces_zero_top_level() {
        // usage-metering "壓縮呼叫": top level 0, compaction iteration 80k/3k.
        let mut u = Usage::default();
        u.merge_json(&json!({
            "input_tokens": 0, "output_tokens": 0,
            "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0,
            "iterations": [{
                "type": "compaction", "input_tokens": 80_000, "output_tokens": 3_000,
                "cache_creation_input_tokens": 1_200, "cache_read_input_tokens": 40_000,
                "cache_creation": {"ephemeral_5m_input_tokens": 1_200}
            }]
        }));
        assert_eq!(
            u,
            Usage {
                input_tokens: 80_000,
                output_tokens: 3_000,
                cache_creation_input_tokens: 1_200,
                cache_read_input_tokens: 40_000
            }
        );
    }

    #[test]
    fn usage_iterations_are_summed_and_missing_fields_count_zero() {
        let mut u = Usage::default();
        u.merge_json(&json!({
            "input_tokens": 0, "output_tokens": 0,
            "iterations": [
                {"type": "compaction", "input_tokens": 100, "output_tokens": 10},
                {"type": "message", "input_tokens": 5, "output_tokens": 2,
                 "cache_read_input_tokens": 7}
            ]
        }));
        assert_eq!(
            u,
            Usage {
                input_tokens: 105,
                output_tokens: 12,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 7
            }
        );
    }

    #[test]
    fn usage_message_iteration_equals_top_level() {
        let top = json!({"input_tokens": 12, "output_tokens": 34,
            "cache_creation_input_tokens": 56, "cache_read_input_tokens": 78});
        let mut with = top.clone();
        with["iterations"] = json!([{"type": "message", "input_tokens": 12, "output_tokens": 34,
            "cache_creation_input_tokens": 56, "cache_read_input_tokens": 78}]);
        let (mut a, mut b) = (Usage::default(), Usage::default());
        a.merge_json(&top);
        b.merge_json(&with);
        assert_eq!(a, b);
        // An empty list falls back to the top-level fields.
        let mut c = Usage::default();
        let mut empty = top.clone();
        empty["iterations"] = json!([]);
        c.merge_json(&empty);
        assert_eq!(a, c);
    }
}
