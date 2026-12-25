//! OpenAI Responses stream assembly and error classification
//! (tenant-byok-providers design D1, D8, D9).
//!
//! Sources (developers.openai.com, read 2026-11-04):
//! - API reference "Responses streaming events" (`/api/reference/resources/
//!   responses/streaming-events`): `response.created` / `in_progress` /
//!   `queued` carry the `response` object; `response.output_item.added` /
//!   `.done` carry `{output_index, item}`; `response.content_part.added`,
//!   `response.output_text.delta {item_id, output_index, content_index,
//!   delta}`, `response.refusal.delta`, `response.function_call_arguments
//!   .delta {output_index, delta}` / `.done {arguments}`; terminal events
//!   `response.completed`, `response.incomplete` (`incomplete_details
//!   .reason`, e.g. `max_output_tokens`, `content_filter`) and
//!   `response.failed` (`response.error {code, message}`); the `error`
//!   event is `{code, message, param}`. Reasoning items must be taken from
//!   `response.output_item.done` (the `encrypted_content` in `.added` may be
//!   incomplete).
//! - `ResponseUsage`: `input_tokens`, `input_tokens_details {cached_tokens,
//!   cache_write_tokens}`, `output_tokens` (includes `output_tokens_details
//!   .reasoning_tokens`). Guide "Prompt caching": cache-write pricing "is not
//!   an additive fee: input tokens use the uncached-input, cached-input, or
//!   cache-write rate", so `input_tokens` includes cached and cache-written
//!   tokens.
//! - Guide "Error codes": 401 invalid authentication / incorrect API key;
//!   429 rate limit (honour `Retry-After`) and `slow_down`; 429 billing
//!   errors `credit_balance_exhausted`, `organization_spend_limit_exceeded`,
//!   `project_spend_limit_exceeded`, `organization_usage_limit_exceeded`
//!   (type may be `insufficient_quota`; retrying will not help); 500 server
//!   error; 503 `server_is_overloaded`. Guide "Rate limits": `Retry-After`
//!   is the minimum number of seconds to wait.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::OPENAI_REASONING_BLOCK;
use crate::error::{classify, labelled};
use crate::http_client::StreamAssembler;
use crate::sse::SseEvent;
use crate::{MessagesResponse, ProviderError, StopReason, Usage};

/// Converts a Responses `usage` object (D8): cached and cache-written
/// tokens are reported inside `input_tokens` and are split out of it.
pub(crate) fn usage_from_json(u: &Value) -> Usage {
    let n = |v: Option<&Value>| v.and_then(Value::as_u64).unwrap_or(0);
    let details = u.get("input_tokens_details");
    let cached = n(details.and_then(|d| d.get("cached_tokens")));
    let written = n(details.and_then(|d| d.get("cache_write_tokens")));
    Usage {
        input_tokens: n(u.get("input_tokens"))
            .saturating_sub(cached)
            .saturating_sub(written),
        output_tokens: n(u.get("output_tokens")),
        cache_creation_input_tokens: written,
        cache_read_input_tokens: cached,
    }
}

/// Error codes / types meaning the account has no usable quota left.
const QUOTA_CODES: &[&str] = &[
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
    "billing_hard_limit_reached",
];

const TRANSIENT_CODES: &[&str] = &[
    "rate_limit_exceeded",
    "rate_limit_error",
    "slow_down",
    "server_error",
    "server_is_overloaded",
    "service_unavailable_error",
];

/// Classifies an OpenAI failure (D9). `code` and `error_type` are
/// `error.code` / `error.type`; `status` is `None` for stream events.
/// `message` must already be scrubbed.
pub(crate) fn classify_openai(
    status: Option<u16>,
    code: Option<&str>,
    error_type: Option<&str>,
    message: &str,
    retry_after: Option<Duration>,
) -> ProviderError {
    let is = |list: &[&str]| {
        code.is_some_and(|c| list.contains(&c)) || error_type.is_some_and(|t| list.contains(&t))
    };
    let label = code.or(error_type);
    let text = || labelled(status, label, message);
    if is(QUOTA_CODES)
        || message
            .to_ascii_lowercase()
            .contains("exceeded your current quota")
    {
        return ProviderError::QuotaExhausted(text());
    }
    if is(TRANSIENT_CODES) {
        return ProviderError::Transient {
            retry_after,
            message: text(),
        };
    }
    if is(&["invalid_api_key", "authentication_error"]) {
        return ProviderError::Auth(text());
    }
    if is(&["context_length_exceeded"]) {
        return ProviderError::ContextTooLong(text());
    }
    // `invalid_prompt`, `invalid_request_error`, HTTP status rules, …
    let mapped = match label {
        Some("invalid_prompt" | "invalid_request_error" | "invalid_value") => {
            Some("invalid_request_error")
        }
        Some(l) => Some(l),
        None => None,
    };
    let err = classify(status, mapped, message, retry_after);
    // Keep OpenAI's own code in the message rather than the mapped type.
    match err {
        ProviderError::InvalidRequest(_) => ProviderError::InvalidRequest(text()),
        ProviderError::ContextTooLong(_) => ProviderError::ContextTooLong(text()),
        other => other,
    }
}

/// Parses an OpenAI error body `{"error": {"message", "type", "param",
/// "code"}}` into `(code, type, message)`; falls back to the raw text.
pub(crate) fn parse_openai_error(body: &str) -> (Option<String>, Option<String>, String) {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        let err = v.get("error").filter(|e| e.is_object()).unwrap_or(&v);
        let s = |k: &str| err.get(k).and_then(Value::as_str).map(str::to_string);
        let (code, ty, msg) = (s("code"), s("type"), s("message"));
        if code.is_some() || ty.is_some() || msg.is_some() {
            return (code, ty, msg.unwrap_or_default());
        }
    }
    (None, None, body.trim().to_string())
}

/// How the response ended.
#[derive(Debug)]
enum Terminal {
    Completed,
    Incomplete(Option<String>),
}

/// Assembles a Responses event stream into an Anthropic-shaped
/// [`MessagesResponse`] (D1):
/// - `message` items → `text` blocks (one per `output_text` part); a
///   `refusal` part → [`StopReason::Refusal`] (the refusal text is not
///   kept, and no tool call of that response is returned to be run).
/// - `function_call` items → `tool_use {id: call_id, name, input}`;
///   arguments that are not valid JSON are kept as a JSON string under
///   `input`, as for Claude (see [`crate::sse`]).
/// - `reasoning` items → `{"type": "openai_reasoning", "item": {...}}`.
/// - Stop reason: refusal → `Refusal`; incomplete for `max_output_tokens`
///   → `MaxTokens`, for `content_filter` → `Refusal`; a function call →
///   `ToolUse`; otherwise `EndTurn`.
#[derive(Debug, Default)]
pub struct ResponsesAccumulator {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
    items: BTreeMap<u64, Value>,
    terminal: Option<Terminal>,
}

impl ResponsesAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one SSE event.
    pub fn apply_event(&mut self, ev: &SseEvent) -> Result<(), ProviderError> {
        if ev.data.trim() == "[DONE]" {
            return Ok(());
        }
        let data: Value = serde_json::from_str(&ev.data)
            .map_err(|e| ProviderError::Other(format!("malformed stream event data: {e}")))?;
        self.apply(&data, ev.event.as_deref())
    }

    /// Applies one parsed event (`event_name` is used only when the data
    /// has no `type`).
    pub fn apply(&mut self, data: &Value, event_name: Option<&str>) -> Result<(), ProviderError> {
        let ty = data
            .get("type")
            .and_then(Value::as_str)
            .or(event_name)
            .unwrap_or("");
        match ty {
            "response.created" | "response.in_progress" | "response.queued" => {
                if let Some(r) = data.get("response") {
                    self.take_response_meta(r);
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                let index = output_index(data)?;
                let item = data
                    .get("item")
                    .filter(|i| i.is_object())
                    .cloned()
                    .ok_or_else(|| malformed("output item event without item"))?;
                // `.done` carries the complete item and replaces what the
                // deltas built.
                self.items.insert(index, item);
            }
            "response.content_part.added" => {
                let part = data.get("part").filter(|p| p.is_object()).cloned();
                if let Some(part) = part {
                    let ci = content_index(data);
                    let slot = self.content_slot(data, ci, &part)?;
                    *slot = part;
                }
            }
            "response.output_text.delta" => self.append_part(data, "output_text", "text")?,
            "response.refusal.delta" => self.append_part(data, "refusal", "refusal")?,
            "response.function_call_arguments.delta" => {
                let delta = data.get("delta").and_then(Value::as_str).unwrap_or("");
                let item = self.item_mut(data)?;
                match item.get_mut("arguments") {
                    Some(Value::String(s)) => s.push_str(delta),
                    _ => {
                        item["arguments"] = Value::String(delta.to_string());
                    }
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(args) = data.get("arguments").and_then(Value::as_str) {
                    let item = self.item_mut(data)?;
                    item["arguments"] = Value::String(args.to_string());
                }
            }
            "response.completed" | "response.incomplete" => {
                let r = data.get("response").unwrap_or(&Value::Null);
                self.take_response_meta(r);
                self.take_output(r);
                self.terminal = Some(if ty == "response.completed" {
                    Terminal::Completed
                } else {
                    Terminal::Incomplete(
                        r.get("incomplete_details")
                            .and_then(|d| d.get("reason"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    )
                });
            }
            "response.failed" => {
                let r = data.get("response").unwrap_or(&Value::Null);
                self.take_response_meta(r);
                let err = r.get("error").unwrap_or(&Value::Null);
                return Err(stream_error(err));
            }
            "error" => {
                // `{code, message, param}`; tolerate a nested `error` too.
                let err = data.get("error").filter(|e| e.is_object()).unwrap_or(data);
                return Err(stream_error(err));
            }
            // Reasoning summary deltas, annotations and event types added
            // later are not needed: the complete items arrive in
            // `response.output_item.done`.
            _ => {}
        }
        Ok(())
    }

    fn take_response_meta(&mut self, r: &Value) {
        if let Some(id) = r.get("id").and_then(Value::as_str) {
            self.id = Some(id.to_string());
        }
        if let Some(m) = r.get("model").and_then(Value::as_str) {
            self.model = Some(m.to_string());
        }
        if let Some(u) = r.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(usage_from_json(u));
        }
    }

    /// The terminal event's `output` is authoritative when present.
    fn take_output(&mut self, r: &Value) {
        if let Some(out) = r.get("output").and_then(Value::as_array)
            && !out.is_empty()
        {
            self.items = out
                .iter()
                .enumerate()
                .map(|(i, item)| (i as u64, item.clone()))
                .collect();
        }
    }

    fn item_mut(&mut self, data: &Value) -> Result<&mut Value, ProviderError> {
        let index = output_index(data)?;
        self.items
            .get_mut(&index)
            .ok_or_else(|| malformed("delta for an output item that was not added"))
    }

    fn content_slot(
        &mut self,
        data: &Value,
        ci: usize,
        default: &Value,
    ) -> Result<&mut Value, ProviderError> {
        let item = self.item_mut(data)?;
        let obj = item
            .as_object_mut()
            .ok_or_else(|| malformed("output item is not an object"))?;
        let content = obj
            .entry("content")
            .or_insert_with(|| Value::Array(Vec::new()));
        if !content.is_array() {
            *content = Value::Array(Vec::new());
        }
        let Value::Array(parts) = content else {
            unreachable!()
        };
        while parts.len() <= ci {
            parts.push(default.clone());
        }
        Ok(&mut parts[ci])
    }

    fn append_part(
        &mut self,
        data: &Value,
        part_type: &str,
        field: &str,
    ) -> Result<(), ProviderError> {
        let delta = data.get("delta").and_then(Value::as_str).unwrap_or("");
        let ci = content_index(data);
        let default = json!({"type": part_type, field: ""});
        let part = self.content_slot(data, ci, &default)?;
        if !part.is_object() {
            *part = default;
        }
        match part.get_mut(field) {
            Some(Value::String(s)) => s.push_str(delta),
            _ => part[field] = Value::String(delta.to_string()),
        }
        Ok(())
    }

    /// Usage reported so far (`None` until a `response` object carried it).
    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    /// Whether `response.completed` or `response.incomplete` was received.
    pub fn is_complete(&self) -> bool {
        self.terminal.is_some()
    }

    /// Produces the complete response. Fails with a transient error when the
    /// stream ended before its terminal event.
    pub fn finish(self) -> Result<MessagesResponse, ProviderError> {
        let Some(terminal) = self.terminal else {
            return Err(ProviderError::transient(
                "stream ended before response.completed",
            ));
        };
        let mut content = Vec::new();
        let mut refusal = false;
        let mut tool_call = false;
        for item in self.items.into_values() {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "message" => {
                    for part in item
                        .get("content")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        match part.get("type").and_then(Value::as_str) {
                            Some("output_text") => {
                                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                                if !text.is_empty() {
                                    content.push(json!({"type": "text", "text": text}));
                                }
                            }
                            Some("refusal") => refusal = true,
                            _ => {}
                        }
                    }
                }
                "function_call" => {
                    tool_call = true;
                    let raw = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                    let input = if raw.trim().is_empty() {
                        Value::Object(Map::new())
                    } else {
                        serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.into()))
                    };
                    content.push(json!({
                        "type": "tool_use",
                        "id": item.get("call_id").and_then(Value::as_str).unwrap_or(""),
                        "name": item.get("name").and_then(Value::as_str).unwrap_or(""),
                        "input": input,
                    }));
                }
                "reasoning" => {
                    content.push(json!({"type": OPENAI_REASONING_BLOCK, "item": item}));
                }
                // Hosted tool items are never requested.
                _ => {}
            }
        }
        let stop_reason = match (&terminal, refusal) {
            (_, true) => StopReason::Refusal,
            (Terminal::Incomplete(Some(r)), _) if r == "max_output_tokens" => StopReason::MaxTokens,
            (Terminal::Incomplete(Some(r)), _) if r == "content_filter" => StopReason::Refusal,
            (Terminal::Incomplete(r), _) => {
                StopReason::Other(r.clone().unwrap_or_else(|| "incomplete".into()))
            }
            (Terminal::Completed, _) if tool_call => StopReason::ToolUse,
            (Terminal::Completed, _) => StopReason::EndTurn,
        };
        if stop_reason == StopReason::Refusal {
            // Never hand tool calls of a refused response to the loop.
            content.retain(|b| b.get("type").and_then(Value::as_str) != Some("tool_use"));
        }
        Ok(MessagesResponse {
            id: self.id.unwrap_or_default(),
            model: self.model.unwrap_or_default(),
            content,
            stop_reason,
            usage: self.usage.unwrap_or_default(),
            applied_edits: Vec::new(),
        })
    }
}

impl StreamAssembler for ResponsesAccumulator {
    fn apply_event(&mut self, ev: &SseEvent) -> Result<(), ProviderError> {
        ResponsesAccumulator::apply_event(self, ev)
    }

    fn is_complete(&self) -> bool {
        ResponsesAccumulator::is_complete(self)
    }

    fn usage(&self) -> Option<Usage> {
        ResponsesAccumulator::usage(self)
    }

    fn finish(self: Box<Self>) -> Result<MessagesResponse, ProviderError> {
        ResponsesAccumulator::finish(*self)
    }
}

fn stream_error(err: &Value) -> ProviderError {
    let s = |k: &str| err.get(k).and_then(Value::as_str);
    classify_openai(None, s("code"), s("type"), s("message").unwrap_or(""), None)
}

fn malformed(what: &str) -> ProviderError {
    ProviderError::Other(format!("malformed stream: {what}"))
}

fn output_index(data: &Value) -> Result<u64, ProviderError> {
    data.get("output_index")
        .and_then(Value::as_u64)
        .filter(|i| *i < 4096)
        .ok_or_else(|| malformed("event without a valid output_index"))
}

fn content_index(data: &Value) -> usize {
    data.get("content_index")
        .and_then(Value::as_u64)
        .and_then(|i| usize::try_from(i).ok())
        .filter(|i| *i < 4096)
        .unwrap_or(0)
}

/// Parses a complete Responses SSE body (for tests and fixtures).
pub fn parse_responses_stream(body: &[u8]) -> Result<MessagesResponse, ProviderError> {
    let mut dec = crate::sse::SseDecoder::new();
    let mut acc = ResponsesAccumulator::new();
    let mut events = dec.push(body);
    events.extend(dec.finish());
    for ev in &events {
        if acc.is_complete() {
            break;
        }
        acc.apply_event(ev)?;
    }
    acc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encodes events the way the API does (`event:` line = `type`).
    fn stream(events: &[Value]) -> Vec<u8> {
        let mut out = String::new();
        for (i, e) in events.iter().enumerate() {
            let mut e = e.clone();
            e["sequence_number"] = json!(i);
            out.push_str(&format!(
                "event: {}\ndata: {}\n\n",
                e["type"].as_str().unwrap(),
                e
            ));
        }
        out.into_bytes()
    }

    fn created() -> Value {
        json!({"type": "response.created", "response": {
            "id": "resp_1", "object": "response", "status": "in_progress",
            "model": "gpt-6.1-sol", "output": [], "usage": null
        }})
    }

    fn completed(usage: Value) -> Value {
        json!({"type": "response.completed", "response": {
            "id": "resp_1", "status": "completed", "model": "gpt-6.1-sol",
            "output": [], "usage": usage
        }})
    }

    fn usage(input: u64, cached: u64, output: u64) -> Value {
        json!({
            "input_tokens": input,
            "input_tokens_details": {"cached_tokens": cached, "cache_write_tokens": 0},
            "output_tokens": output,
            "output_tokens_details": {"reasoning_tokens": 3},
            "total_tokens": input + output
        })
    }

    #[test]
    fn text_response() {
        let body = stream(&[
            created(),
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "msg_1", "type": "message", "status": "in_progress", "role": "assistant", "content": []}}),
            json!({"type": "response.content_part.added", "item_id": "msg_1", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "Hello, "}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "世界!"}),
            json!({"type": "response.output_text.done", "item_id": "msg_1", "output_index": 0, "content_index": 0, "text": "Hello, 世界!"}),
            completed(usage(1000, 800, 20)),
        ]);
        let r = parse_responses_stream(&body).unwrap();
        assert_eq!(r.id, "resp_1");
        assert_eq!(r.model, "gpt-6.1-sol");
        assert_eq!(
            r.content,
            vec![json!({"type": "text", "text": "Hello, 世界!"})]
        );
        assert_eq!(r.stop_reason, StopReason::EndTurn);
        // usage-metering "OpenAI 的 cache 用量": 1000 input, 800 cached.
        assert_eq!(
            r.usage,
            Usage {
                input_tokens: 200,
                output_tokens: 20,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 800
            }
        );
    }

    #[test]
    fn cache_writes_are_split_out_of_input() {
        let u = usage_from_json(&json!({
            "input_tokens": 3000,
            "input_tokens_details": {"cached_tokens": 1000, "cache_write_tokens": 1500},
            "output_tokens": 7
        }));
        assert_eq!(
            u,
            Usage {
                input_tokens: 500,
                output_tokens: 7,
                cache_creation_input_tokens: 1500,
                cache_read_input_tokens: 1000
            }
        );
        // Missing details: everything is uncached input.
        assert_eq!(
            usage_from_json(&json!({"input_tokens": 5, "output_tokens": 1})).input_tokens,
            5
        );
    }

    #[test]
    fn reasoning_and_parallel_function_calls() {
        let reasoning_done = json!({"id": "rs_1", "type": "reasoning", "summary": [], "encrypted_content": "gAAAA-full", "status": "completed"});
        let body = stream(&[
            created(),
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "rs_1", "type": "reasoning", "summary": [], "encrypted_content": "gAA"}}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning_done}),
            json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "fc_1", "type": "function_call", "status": "in_progress", "call_id": "call_a", "name": "bash", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "output_index": 1, "delta": "{\"command\":"}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "output_index": 1, "delta": " \"ls\"}"}),
            json!({"type": "response.output_item.added", "output_index": 2, "item": {"id": "fc_2", "type": "function_call", "status": "in_progress", "call_id": "call_b", "name": "str_replace_based_edit_tool", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_2", "output_index": 2, "delta": "{\"command\":\"view\",\"path\":\"/workspace\"}"}),
            json!({"type": "response.function_call_arguments.done", "item_id": "fc_2", "output_index": 2, "arguments": "{\"command\":\"view\",\"path\":\"/workspace\"}"}),
            completed(usage(10, 0, 5)),
        ]);
        let r = parse_responses_stream(&body).unwrap();
        assert_eq!(r.stop_reason, StopReason::ToolUse);
        assert_eq!(
            r.content,
            vec![
                json!({"type": "openai_reasoning", "item": reasoning_done}),
                json!({"type": "tool_use", "id": "call_a", "name": "bash", "input": {"command": "ls"}}),
                json!({"type": "tool_use", "id": "call_b", "name": "str_replace_based_edit_tool", "input": {"command": "view", "path": "/workspace"}}),
            ]
        );
        assert_eq!(r.tool_uses().count(), 2);
    }

    #[test]
    fn invalid_arguments_are_kept_as_string_on_max_tokens() {
        let body = stream(&[
            created(),
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "fc_1", "type": "function_call", "call_id": "call_a", "name": "bash", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"command\": \"ca"}),
            json!({"type": "response.incomplete", "response": {
                "id": "resp_1", "status": "incomplete", "model": "gpt-6.1-sol", "output": [],
                "incomplete_details": {"reason": "max_output_tokens"}, "usage": usage(4, 0, 9)
            }}),
        ]);
        let r = parse_responses_stream(&body).unwrap();
        assert_eq!(r.stop_reason, StopReason::MaxTokens);
        assert_eq!(r.content[0]["input"], json!("{\"command\": \"ca"));
        assert_eq!(r.usage.output_tokens, 9);
    }

    #[test]
    fn refusal_drops_tool_calls() {
        let body = stream(&[
            created(),
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}}),
            json!({"type": "response.content_part.added", "output_index": 0, "content_index": 0, "part": {"type": "refusal", "refusal": ""}}),
            json!({"type": "response.refusal.delta", "output_index": 0, "content_index": 0, "delta": "I can't help"}),
            json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "fc_1", "type": "function_call", "call_id": "c", "name": "bash", "arguments": "{}"}}),
            completed(usage(1, 0, 1)),
        ]);
        let r = parse_responses_stream(&body).unwrap();
        assert_eq!(r.stop_reason, StopReason::Refusal);
        assert_eq!(r.tool_uses().count(), 0);
    }

    #[test]
    fn content_filter_is_refusal() {
        let body = stream(&[
            created(),
            json!({"type": "response.incomplete", "response": {"id": "resp_1", "output": [], "incomplete_details": {"reason": "content_filter"}}}),
        ]);
        assert_eq!(
            parse_responses_stream(&body).unwrap().stop_reason,
            StopReason::Refusal
        );
    }

    #[test]
    fn terminal_output_is_authoritative() {
        let body = stream(&[
            created(),
            json!({"type": "response.completed", "response": {
                "id": "resp_9", "model": "gpt-6-luna", "status": "completed",
                "output": [{"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done", "annotations": []}]}],
                "usage": usage(3, 0, 1)
            }}),
        ]);
        let r = parse_responses_stream(&body).unwrap();
        assert_eq!(r.text(), "done");
        assert_eq!(r.model, "gpt-6-luna");
    }

    #[test]
    fn failed_and_error_events_are_classified() {
        let failed = stream(&[
            created(),
            json!({"type": "response.failed", "response": {"id": "resp_1", "status": "failed", "error": {"code": "server_error", "message": "The model failed to generate a response."}, "usage": null}}),
        ]);
        assert!(parse_responses_stream(&failed).unwrap_err().is_transient());

        let quota = stream(&[
            json!({"type": "error", "code": "insufficient_quota", "message": "You exceeded your current quota", "param": null}),
        ]);
        assert!(matches!(
            parse_responses_stream(&quota),
            Err(ProviderError::QuotaExhausted(_))
        ));

        let other = stream(&[
            json!({"type": "error", "code": "ERR_SOMETHING", "message": "Something went wrong", "param": null}),
        ]);
        assert!(matches!(
            parse_responses_stream(&other),
            Err(ProviderError::Other(ref m)) if m.contains("ERR_SOMETHING")
        ));
    }

    #[test]
    fn truncated_stream_is_transient() {
        let body = stream(&[created()]);
        assert!(parse_responses_stream(&body).unwrap_err().is_transient());
    }

    #[test]
    fn delta_for_unknown_item_is_malformed() {
        let body = stream(&[
            json!({"type": "response.output_text.delta", "output_index": 3, "content_index": 0, "delta": "x"}),
        ]);
        assert!(matches!(
            parse_responses_stream(&body),
            Err(ProviderError::Other(_))
        ));
    }

    #[test]
    fn events_after_completion_are_ignored() {
        let mut body = stream(&[created(), completed(usage(1, 0, 1))]);
        body.extend_from_slice(b"event: error\ndata: {\"type\":\"error\",\"code\":\"server_error\",\"message\":\"x\"}\n\ndata: [DONE]\n\n");
        assert!(parse_responses_stream(&body).is_ok());
    }

    #[test]
    fn http_error_classification() {
        let c = |status, body: &str| {
            let (code, ty, msg) = parse_openai_error(body);
            classify_openai(Some(status), code.as_deref(), ty.as_deref(), &msg, None)
        };
        let quota = r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}"#;
        assert!(matches!(c(429, quota), ProviderError::QuotaExhausted(_)));
        let spend = r#"{"error":{"message":"spend limit","type":"insufficient_quota","param":null,"code":"project_spend_limit_exceeded"}}"#;
        assert!(matches!(c(429, spend), ProviderError::QuotaExhausted(_)));
        let rl = r#"{"error":{"message":"Rate limit reached for requests","type":"requests","param":null,"code":"rate_limit_exceeded"}}"#;
        assert!(c(429, rl).is_transient());
        assert!(
            c(
                429,
                r#"{"error":{"message":"Slow down","type":"rate_limit_error","code":"slow_down"}}"#
            )
            .is_transient()
        );
        assert!(c(503, r#"{"error":{"message":"overloaded","type":"service_unavailable_error","code":"server_is_overloaded"}}"#).is_transient());
        assert!(c(500, "upstream exploded").is_transient());
        let auth = r#"{"error":{"message":"Incorrect API key provided: sk-test-****cdef.","type":"invalid_request_error","param":null,"code":"invalid_api_key"}}"#;
        assert!(matches!(c(401, auth), ProviderError::Auth(_)));
        assert!(matches!(
            c(
                403,
                r#"{"error":{"message":"Country, region, or territory not supported","type":"request_forbidden","code":"unsupported_country_region_territory"}}"#
            ),
            ProviderError::Auth(_)
        ));
        let ctx = r#"{"error":{"message":"Your input exceeds the context window of this model.","type":"invalid_request_error","param":"input","code":"context_length_exceeded"}}"#;
        assert!(matches!(c(400, ctx), ProviderError::ContextTooLong(_)));
        let bad = r#"{"error":{"message":"Unknown parameter: 'foo'.","type":"invalid_request_error","param":"foo","code":"unknown_parameter"}}"#;
        assert!(
            matches!(c(400, bad), ProviderError::InvalidRequest(ref m) if m.contains("unknown_parameter"))
        );
    }
}
