//! Server-sent events decoding and Messages stream assembly.
//!
//! [`SseDecoder`] splits a byte stream into events; [`MessageAccumulator`]
//! applies the Messages stream events (`message_start`,
//! `content_block_start`, `content_block_delta`, `content_block_stop`,
//! `message_delta`, `message_stop`, `ping`, `error`) and produces a complete
//! [`MessagesResponse`].
//!
//! Content blocks are kept as raw JSON:
//! - `text_delta`, `thinking_delta`, `signature_delta` and any other delta
//!   type append their string fields to the same-named field of the block
//!   (so new delta types work without code changes); `citations_delta`
//!   pushes onto `citations`.
//! - `input_json_delta` fragments are buffered and parsed as JSON at
//!   `content_block_stop`. **If the buffered input is not valid JSON**
//!   (typically a stream cut short by `max_tokens`), the block is still
//!   returned and `input` holds the raw text as a JSON *string*. The caller
//!   detects this with `input.is_string()` and reports a tool input error
//!   instead of running the tool; this keeps the partial response (and its
//!   usage) instead of failing the whole call.
//! - A `compaction` block (conversation-compaction D6) arrives complete in
//!   its `content_block_start` (`content` + `signature`, no deltas) and is
//!   kept verbatim like any other block.

use serde_json::{Map, Value};

use crate::error::classify;
use crate::{AppliedEdit, MessagesResponse, ProviderError, StopReason, Usage};

/// One decoded server-sent event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental SSE decoder (`\n`, `\r\n` and `\r` line endings).
#[derive(Debug, Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds bytes and returns the events completed by them.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n' || *b == b'\r') {
            // A lone '\r' at the end may be the first half of "\r\n".
            if self.buf[pos] == b'\r' && pos + 1 == self.buf.len() {
                break;
            }
            let mut skip = 1;
            if self.buf[pos] == b'\r' && self.buf.get(pos + 1) == Some(&b'\n') {
                skip = 2;
            }
            let line: Vec<u8> = self.buf.drain(..pos + skip).take(pos).collect();
            let line = utf8_line(line);
            if let Some(ev) = self.line(&line) {
                out.push(ev);
            }
        }
        out
    }

    /// Flushes a trailing event not terminated by a blank line.
    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.buf.is_empty() {
            let line = utf8_line(std::mem::take(&mut self.buf));
            if let Some(ev) = self.line(line.trim_end_matches('\r')) {
                return Some(ev);
            }
        }
        self.dispatch()
    }

    fn line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            return self.dispatch();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            _ => {}
        }
        None
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        if self.data.is_empty() {
            self.event = None;
            return None;
        }
        Some(SseEvent {
            event: self.event.take(),
            data: std::mem::take(&mut self.data).join("\n"),
        })
    }
}

/// Decodes one SSE line. Invalid UTF-8 is converted lossily (each invalid
/// sequence becomes U+FFFD) and logged with the line's byte length and the
/// number of replacements, never its content (compaction-platform-summary
/// D6): this tells provider-sent invalid bytes apart from U+FFFD characters
/// the provider sent itself.
fn utf8_line(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(line) => line,
        Err(e) => {
            let bytes = e.into_bytes();
            let replacements = bytes
                .utf8_chunks()
                .filter(|c| !c.invalid().is_empty())
                .count();
            tracing::warn!(
                bytes = bytes.len(),
                replacements,
                "SSE line with invalid UTF-8"
            );
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }
}

#[derive(Debug)]
struct BlockState {
    block: Value,
    partial_json: Option<String>,
}

/// Assembles a Messages stream into a [`MessagesResponse`].
#[derive(Debug, Default)]
pub struct MessageAccumulator {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
    stop_reason: Option<String>,
    applied_edits: Vec<AppliedEdit>,
    blocks: Vec<Option<BlockState>>,
    stopped: bool,
}

impl MessageAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Usage seen so far (`None` until `message_start` carried usage).
    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    /// Whether `message_stop` was received.
    pub fn is_complete(&self) -> bool {
        self.stopped
    }

    /// Applies one SSE event. An `error` event becomes a classified
    /// [`ProviderError`]; malformed events become [`ProviderError::Other`].
    pub fn apply_event(&mut self, ev: &SseEvent) -> Result<(), ProviderError> {
        let data: Value = serde_json::from_str(&ev.data)
            .map_err(|e| ProviderError::Other(format!("malformed stream event data: {e}")))?;
        self.apply(&data, ev.event.as_deref())
    }

    /// Applies one parsed stream event (`event_name` is the SSE `event:`
    /// field, used only when the data has no `type`).
    pub fn apply(&mut self, data: &Value, event_name: Option<&str>) -> Result<(), ProviderError> {
        let ty = data
            .get("type")
            .and_then(Value::as_str)
            .or(event_name)
            .unwrap_or("");
        match ty {
            "message_start" => {
                let msg = data.get("message").unwrap_or(&Value::Null);
                self.id = msg.get("id").and_then(Value::as_str).map(str::to_string);
                self.model = msg.get("model").and_then(Value::as_str).map(str::to_string);
                if let Some(u) = msg.get("usage").filter(|u| u.is_object()) {
                    self.usage.get_or_insert_with(Usage::default).merge_json(u);
                }
                if let Some(sr) = msg.get("stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(sr.to_string());
                }
            }
            "content_block_start" => {
                let index = index_of(data)?;
                let block = data
                    .get("content_block")
                    .filter(|b| b.is_object())
                    .cloned()
                    .ok_or_else(|| malformed("content_block_start without content_block"))?;
                if self.blocks.len() <= index {
                    self.blocks.resize_with(index + 1, || None);
                }
                self.blocks[index] = Some(BlockState {
                    block,
                    partial_json: None,
                });
            }
            "content_block_delta" => {
                let index = index_of(data)?;
                let delta = data
                    .get("delta")
                    .and_then(Value::as_object)
                    .ok_or_else(|| malformed("content_block_delta without delta"))?;
                let state = self
                    .blocks
                    .get_mut(index)
                    .and_then(Option::as_mut)
                    .ok_or_else(|| malformed("delta for a block that was not started"))?;
                apply_delta(state, delta);
            }
            "content_block_stop" => {
                let index = index_of(data)?;
                if let Some(state) = self.blocks.get_mut(index).and_then(Option::as_mut) {
                    finish_block(state);
                }
            }
            "message_delta" => {
                if let Some(sr) = data
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = Some(sr.to_string());
                }
                if let Some(u) = data.get("usage").filter(|u| u.is_object()) {
                    self.usage.get_or_insert_with(Usage::default).merge_json(u);
                }
                if let Some(edits) = data
                    .get("context_management")
                    .and_then(|c| c.get("applied_edits"))
                {
                    self.applied_edits = AppliedEdit::parse_list(edits);
                }
            }
            "message_stop" => self.stopped = true,
            "error" => {
                let err = data.get("error").unwrap_or(data);
                let et = err.get("type").and_then(Value::as_str);
                let msg = err.get("message").and_then(Value::as_str).unwrap_or("");
                return Err(classify(None, et, msg, None));
            }
            // `ping` and event types added later are ignored.
            _ => {}
        }
        Ok(())
    }

    /// Produces the complete response. Fails with a transient error when the
    /// stream ended before `message_stop` (the connection was cut).
    pub fn finish(mut self) -> Result<MessagesResponse, ProviderError> {
        if !self.stopped {
            return Err(ProviderError::transient("stream ended before message_stop"));
        }
        let stop_reason = self
            .stop_reason
            .take()
            .ok_or_else(|| ProviderError::Other("stream finished without stop_reason".into()))?;
        let content = self
            .blocks
            .into_iter()
            .flatten()
            .map(|mut s| {
                finish_block(&mut s);
                s.block
            })
            .collect();
        Ok(MessagesResponse {
            id: self.id.unwrap_or_default(),
            model: self.model.unwrap_or_default(),
            content,
            stop_reason: StopReason::parse(&stop_reason),
            usage: self.usage.unwrap_or_default(),
            applied_edits: self.applied_edits,
        })
    }
}

fn malformed(what: &str) -> ProviderError {
    ProviderError::Other(format!("malformed stream: {what}"))
}

fn index_of(data: &Value) -> Result<usize, ProviderError> {
    data.get("index")
        .and_then(Value::as_u64)
        .and_then(|i| usize::try_from(i).ok())
        .filter(|i| *i < 4096)
        .ok_or_else(|| malformed("event without a valid index"))
}

fn apply_delta(state: &mut BlockState, delta: &Map<String, Value>) {
    let dtype = delta.get("type").and_then(Value::as_str).unwrap_or("");
    match dtype {
        "input_json_delta" => {
            if let Some(p) = delta.get("partial_json").and_then(Value::as_str) {
                state
                    .partial_json
                    .get_or_insert_with(String::new)
                    .push_str(p);
            }
        }
        "citations_delta" => {
            if let (Some(c), Some(obj)) = (delta.get("citation"), state.block.as_object_mut()) {
                let list = obj
                    .entry("citations")
                    .or_insert_with(|| Value::Array(Vec::new()));
                if !list.is_array() {
                    *list = Value::Array(Vec::new());
                }
                if let Value::Array(a) = list {
                    a.push(c.clone());
                }
            }
        }
        // text_delta / thinking_delta / signature_delta and unknown deltas:
        // append string fields, replace other values.
        _ => {
            let Some(obj) = state.block.as_object_mut() else {
                return;
            };
            for (k, v) in delta {
                if k == "type" {
                    continue;
                }
                match (obj.get_mut(k), v) {
                    (Some(Value::String(existing)), Value::String(add)) => existing.push_str(add),
                    _ => {
                        obj.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
}

fn finish_block(state: &mut BlockState) {
    let Some(raw) = state.partial_json.take() else {
        return;
    };
    let input = if raw.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(&raw).unwrap_or(Value::String(raw))
    };
    if let Some(obj) = state.block.as_object_mut() {
        obj.insert("input".into(), input);
    }
}

/// Parses a complete SSE body (for tests and fixtures).
pub fn parse_stream(body: &[u8]) -> Result<MessagesResponse, ProviderError> {
    let mut dec = SseDecoder::new();
    let mut acc = MessageAccumulator::new();
    let mut events = dec.push(body);
    events.extend(dec.finish());
    for ev in &events {
        acc.apply_event(ev)?;
    }
    acc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decoder_handles_split_chunks_and_crlf() {
        let mut d = SseDecoder::new();
        assert!(d.push(b"event: ping\r").is_empty());
        assert!(d.push(b"\ndata: {\"type\":").is_empty());
        let evs = d.push(b"\"ping\"}\r\n\r\n: comment\n\ndata: a\ndata: b\n\n");
        assert_eq!(
            evs,
            vec![
                SseEvent {
                    event: Some("ping".into()),
                    data: "{\"type\":\"ping\"}".into()
                },
                SseEvent {
                    event: None,
                    data: "a\nb".into()
                }
            ]
        );
        assert!(d.push(b"data: tail").is_empty());
        assert_eq!(
            d.finish(),
            Some(SseEvent {
                event: None,
                data: "tail".into()
            })
        );
    }

    #[derive(Clone, Default)]
    struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Runs `f` with a thread-local subscriber and returns the log output.
    fn capture_logs(f: impl FnOnce()) -> String {
        let buf = LogBuf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        agents_core::testing::ensure_log_capture();
        tracing::subscriber::with_default(subscriber, f);
        String::from_utf8(buf.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn invalid_utf8_is_lossy_and_logged_without_content() {
        // A CJK character with its last byte cut off, then a stray 0xFF: two
        // invalid sequences in one 24-byte line; then a 12-byte trailing
        // line without a newline, flushed by finish().
        let mut chunk = b"data: hidden-\xe7\xa7\x98\xe5\xaf".to_vec();
        chunk.extend_from_slice(b" x \xff y\n\ndata: tail-\xff");
        let mut evs = Vec::new();
        let mut tail = None;
        let logs = capture_logs(|| {
            let mut d = SseDecoder::new();
            evs = d.push(&chunk);
            tail = d.finish();
        });
        assert_eq!(
            evs,
            vec![SseEvent {
                event: None,
                data: "hidden-\u{79d8}\u{fffd} x \u{fffd} y".into()
            }]
        );
        assert_eq!(tail.unwrap().data, "tail-\u{fffd}");
        assert_eq!(
            logs.matches("SSE line with invalid UTF-8").count(),
            2,
            "{logs}"
        );
        assert_eq!(logs.matches("WARN").count(), 2, "{logs}");
        assert!(logs.contains("bytes=24 replacements=2"), "{logs}");
        assert!(logs.contains("bytes=12 replacements=1"), "{logs}");
        assert!(!logs.contains("hidden"), "content in logs: {logs}");
        assert!(!logs.contains("tail"), "content in logs: {logs}");
    }

    #[test]
    fn valid_utf8_logs_nothing() {
        let body = "data: 你好 \u{fffd} ok\n\ndata: tail";
        let mut evs = Vec::new();
        let logs = capture_logs(|| {
            let mut d = SseDecoder::new();
            evs = d.push(body.as_bytes());
            evs.extend(d.finish());
        });
        assert_eq!(evs.len(), 2);
        // A U+FFFD the provider sent itself is valid UTF-8: kept, not logged.
        assert_eq!(evs[0].data, "你好 \u{fffd} ok");
        assert!(logs.is_empty(), "{logs}");
    }

    fn stream(events: &[Value]) -> Vec<u8> {
        let mut out = String::new();
        for e in events {
            out.push_str(&format!(
                "event: {}\ndata: {}\n\n",
                e["type"].as_str().unwrap(),
                e
            ));
        }
        out.into_bytes()
    }

    #[test]
    fn invalid_tool_json_is_kept_as_string() {
        let body = stream(&[
            json!({"type":"message_start","message":{"id":"m","model":"x","content":[],"usage":{"input_tokens":3}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"bash","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\": \"ls"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ]);
        let r = parse_stream(&body).unwrap();
        assert_eq!(r.stop_reason, StopReason::MaxTokens);
        assert_eq!(r.content[0]["input"], json!("{\"command\": \"ls"));
    }

    #[test]
    fn tool_use_without_deltas_keeps_empty_input() {
        let body = stream(&[
            json!({"type":"message_start","message":{"id":"m","model":"x","content":[],"usage":{}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"noargs","input":{}}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ]);
        let r = parse_stream(&body).unwrap();
        assert_eq!(r.content[0]["input"], json!({}));
    }

    #[test]
    fn citations_and_unknown_deltas() {
        let body = stream(&[
            json!({"type":"message_start","message":{"id":"m","model":"x","content":[],"usage":{}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"a"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"citations_delta","citation":{"cited_text":"c"}}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"future_block","note":"x"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"note_delta","note":"y","extra":1}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{}}),
            json!({"type":"message_stop"}),
        ]);
        let r = parse_stream(&body).unwrap();
        assert_eq!(
            r.content,
            vec![
                json!({"type":"text","text":"a","citations":[{"cited_text":"c"}]}),
                json!({"type":"future_block","note":"xy","extra":1}),
            ]
        );
    }

    #[test]
    fn truncated_stream_is_transient() {
        let body = stream(&[
            json!({"type":"message_start","message":{"id":"m","model":"x","content":[],"usage":{"input_tokens":1}}}),
        ]);
        assert!(parse_stream(&body).unwrap_err().is_transient());
    }

    #[test]
    fn delta_for_unknown_block_is_malformed() {
        let body = stream(&[
            json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"a"}}),
        ]);
        assert!(matches!(parse_stream(&body), Err(ProviderError::Other(_))));
    }

    fn applied_edits_stream(final_delta: Value) -> Vec<u8> {
        stream(&[
            json!({"type":"message_start","message":{"id":"m","model":"x","content":[],"usage":{"input_tokens":3}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
            json!({"type":"content_block_stop","index":0}),
            final_delta,
            json!({"type":"message_stop"}),
        ])
    }

    #[test]
    fn applied_edits_both_kinds() {
        let body = applied_edits_stream(json!({
            "type":"message_delta",
            "delta":{"stop_reason":"end_turn"},
            "usage":{"output_tokens":4},
            "context_management":{"applied_edits":[
                {"type":"clear_thinking_20251015","cleared_thinking_turns":3,"cleared_input_tokens":15000},
                {"type":"clear_tool_uses_20250919","cleared_tool_uses":8,"cleared_input_tokens":50000}
            ]}
        }));
        let r = parse_stream(&body).unwrap();
        assert_eq!(
            r.applied_edits,
            vec![
                AppliedEdit {
                    kind: "clear_thinking_20251015".into(),
                    cleared_count: 3,
                    cleared_input_tokens: 15_000
                },
                AppliedEdit {
                    kind: "clear_tool_uses_20250919".into(),
                    cleared_count: 8,
                    cleared_input_tokens: 50_000
                },
            ]
        );
        assert_eq!(r.usage.output_tokens, 4);
    }

    #[test]
    fn applied_edits_single_kind() {
        let body = applied_edits_stream(json!({
            "type":"message_delta",
            "delta":{"stop_reason":"end_turn"},
            "usage":{},
            "context_management":{"applied_edits":[
                {"type":"clear_tool_uses_20250919","cleared_tool_uses":2,"cleared_input_tokens":900}
            ]}
        }));
        let r = parse_stream(&body).unwrap();
        assert_eq!(r.applied_edits.len(), 1);
        assert_eq!(r.applied_edits[0].kind, "clear_tool_uses_20250919");
        assert_eq!(r.applied_edits[0].cleared_count, 2);
        assert_eq!(r.applied_edits[0].cleared_input_tokens, 900);
    }

    /// The event sequence the 1.1 spike observed for a compaction call:
    /// zero top-level usage, the real usage in `message_delta`'s
    /// `usage.iterations`.
    fn compaction_stream(block: Option<Value>, stop_reason: &str) -> Vec<u8> {
        let mut events = vec![json!({"type":"message_start","message":{
            "id":"msg_c","model":"anthropic.claude-sonnet-5","content":[],
            "usage":{"input_tokens":0,"output_tokens":0,
                     "cache_creation_input_tokens":0,"cache_read_input_tokens":0}}})];
        if let Some(b) = block {
            events.push(json!({"type":"content_block_start","index":0,"content_block":b}));
            events.push(json!({"type":"content_block_stop","index":0}));
        }
        events.push(json!({
            "type":"message_delta","delta":{"stop_reason":stop_reason},
            "usage":{"input_tokens":0,"output_tokens":0,
                     "cache_creation_input_tokens":0,"cache_read_input_tokens":0,
                     "iterations":[{"type":"compaction","input_tokens":80_000,"output_tokens":3_000,
                                    "cache_creation_input_tokens":0,"cache_read_input_tokens":39_871,
                                    "cache_creation":{"ephemeral_5m_input_tokens":0}}]}
        }));
        events.push(json!({"type":"message_stop"}));
        stream(&events)
    }

    #[test]
    fn compaction_block_is_kept_verbatim() {
        let block = json!({"type":"compaction","content":"摘要：使用者偏好繁體中文","signature":"c2lnbmF0dXJl"});
        let r = parse_stream(&compaction_stream(Some(block.clone()), "compaction")).unwrap();
        assert_eq!(r.stop_reason, StopReason::Compaction);
        assert_eq!(r.content, vec![block]);
        assert_eq!(
            r.usage,
            Usage {
                input_tokens: 80_000,
                output_tokens: 3_000,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 39_871
            }
        );
    }

    #[test]
    fn compaction_without_block_reports_stop_reason_and_usage() {
        for (sr, expected) in [
            ("max_tokens", StopReason::MaxTokens),
            ("refusal", StopReason::Refusal),
            ("tool_use", StopReason::ToolUse),
        ] {
            let r = parse_stream(&compaction_stream(None, sr)).unwrap();
            assert!(r.content.is_empty(), "{sr}");
            assert_eq!(r.stop_reason, expected);
            assert_eq!(r.usage.input_tokens, 80_000);
            assert_eq!(r.usage.output_tokens, 3_000);
        }
    }

    #[test]
    fn normal_turn_with_message_iteration_keeps_top_level_usage() {
        let body = stream(&[
            json!({"type":"message_start","message":{"id":"m","model":"x","content":[],
                "usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":500}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
                "usage":{"input_tokens":10,"output_tokens":7,"cache_creation_input_tokens":0,
                         "cache_read_input_tokens":500,
                         "iterations":[{"type":"message","input_tokens":10,"output_tokens":7,
                                        "cache_creation_input_tokens":0,"cache_read_input_tokens":500}]}}),
            json!({"type":"message_stop"}),
        ]);
        let r = parse_stream(&body).unwrap();
        assert_eq!(
            r.usage,
            Usage {
                input_tokens: 10,
                output_tokens: 7,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 500
            }
        );
    }

    #[test]
    fn applied_edits_absent_or_empty() {
        let none = applied_edits_stream(
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{}}),
        );
        assert!(parse_stream(&none).unwrap().applied_edits.is_empty());
        let empty = applied_edits_stream(json!({
            "type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{},
            "context_management":{"applied_edits":[]}
        }));
        assert!(parse_stream(&empty).unwrap().applied_edits.is_empty());
    }
}
