//! `MessagesRequest` (Anthropic Messages shape) → OpenAI Responses API
//! request body (tenant-byok-providers design D1, D2, D5).
//!
//! Sources (developers.openai.com, read 2026-11-04):
//! - API reference "Create a model response" (`/api/reference/resources/
//!   responses/methods/create`): `instructions`, `input` items
//!   (`EasyInputMessage { role, content }` with `input_text` parts,
//!   `FunctionCall { call_id, name, arguments }`, `FunctionCallOutput
//!   { call_id, output }`, `Reasoning { id, summary, encrypted_content }`),
//!   `include: ["reasoning.encrypted_content"]`, `reasoning.effort`
//!   (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`; not every
//!   model supports every value), `max_output_tokens`, `store`,
//!   `parallel_tool_calls`.
//! - Guide "Function calling": function tools are `{type: "function", name,
//!   description, parameters, strict}`; the output of a call is a string
//!   whose format is up to the caller; strict mode requires every property
//!   to be `required` and `additionalProperties: false`, so this platform
//!   sends `strict: false` (D2) because its schemas have optional fields.
//! - Guide "Reasoning": in stateless use (`store: false`) the reasoning
//!   items returned with function calls should be passed back with the
//!   function call outputs; the API reference says to keep the item from
//!   `response.output_item.done` (the `encrypted_content` in
//!   `response.output_item.added` may be incomplete).
//! - Guide "Conversation state": earlier assistant turns are sent back as
//!   `{role: "assistant", content: "<text>"}` messages.
//!
//! Image input follows agent-image-input design D6: an `input_image`
//! content part `{type: "input_image", image_url, detail}` whose
//! `image_url` is a `data:<media_type>;base64,<data>` URL.
//!
//! Conversion rules:
//! - `system` text blocks → `instructions` (joined with a blank line).
//! - user `text` → `{type: "input_text", text}` and user `image` (base64
//!   source) → `{type: "input_image", image_url: "data:<media_type>;base64,
//!   <data>", detail: "auto"}` (a `url` source is passed as its URL); the
//!   parts of one user turn share one `{type: "message", role: "user",
//!   content: [...]}` in block order. A leftover `platform_image` reference
//!   (agent-image-input D4) becomes the `input_text` `[image omitted:
//!   <name>]`. Assistant `text` → `{type: "message", role: "assistant",
//!   content: text}`.
//! - `tool_use` → `function_call` (`arguments` is the JSON text of `input`,
//!   or `input` itself when it is the raw string kept for unparseable
//!   streamed arguments); `tool_result` → `function_call_output` (text
//!   content joined; `Error: ` prefixed when `is_error`). In a user turn
//!   the `function_call_output` items come first, right after the calls
//!   they answer, followed by the turn's message parts (text and images).
//! - `openai_reasoning` blocks → their stored `item`, unchanged.
//! - A `compaction` block (the summary of a compacted conversation,
//!   conversation-compaction D7) → a user message whose `input_text` is
//!   `先前對話摘要：\n<content>`; its `signature` is dropped. The request's
//!   `compaction` and `context_editing` fields are never sent.
//! - `thinking` / `redacted_thinking` blocks (Claude-only, D5) and other
//!   block types an OpenAI model cannot read are dropped.

use serde_json::{Map, Value, json};

use super::OPENAI_REASONING_BLOCK;
use crate::request::platform_image_placeholder;
use crate::{
    COMPACTION_BLOCK, MessagesRequest, PLATFORM_IMAGE_BLOCK, ProviderError, ProviderKind, catalog,
};

/// The Responses API body [`crate::OpenAiProvider`] sends for `req` (see
/// the module documentation for the conversion rules). Fails with
/// [`ProviderError::InvalidRequest`] for unknown models and unconvertible
/// tools, before any HTTP request.
pub fn openai_wire_body(req: &MessagesRequest) -> Result<Value, ProviderError> {
    request_body(req)
}

/// The OpenAI function tool an Anthropic-shaped tool definition becomes
/// (D2); exposed so tool implementations can check the schema they are
/// offered under.
pub fn openai_tool_definition(def: &Value) -> Result<Value, ProviderError> {
    tool_definition(def)
}

/// Anthropic-defined bash client tool type (`tools/bash.rs`).
pub(crate) const BASH_TOOL_TYPE: &str = "bash_20250124";
/// Anthropic-defined text editor client tool type (`tools/text_editor.rs`).
pub(crate) const TEXT_EDITOR_TOOL_TYPE: &str = "text_editor_20250728";

/// Builds the Responses API body for `req`. Fails with
/// [`ProviderError::InvalidRequest`] (before any HTTP request) for unknown
/// models and for Anthropic built-in tool types this provider cannot map.
///
/// Serialization is deterministic (object keys are sorted), so identical
/// inputs produce identical bytes, which prompt caching relies on.
pub(crate) fn request_body(req: &MessagesRequest) -> Result<Value, ProviderError> {
    let model = catalog::resolve_model(ProviderKind::OpenAi, &req.model)
        .map_err(|e| ProviderError::InvalidRequest(e.to_string()))?;
    let tools = req
        .tools
        .iter()
        .map(tool_definition)
        .collect::<Result<Vec<_>, _>>()?;

    let mut body = Map::new();
    body.insert("model".into(), Value::String(model));
    body.insert("stream".into(), Value::Bool(true));
    body.insert("store".into(), Value::Bool(false));
    body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    body.insert("max_output_tokens".into(), json!(req.max_tokens));
    let instructions = instructions(&req.system);
    if !instructions.is_empty() {
        body.insert("instructions".into(), Value::String(instructions));
    }
    body.insert("input".into(), Value::Array(input_items(&req.messages)));
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), Value::String("auto".into()));
        body.insert("parallel_tool_calls".into(), Value::Bool(true));
    }
    if let Some(effort) = &req.effort {
        body.insert("reasoning".into(), json!({"effort": effort}));
    }
    Ok(Value::Object(body))
}

fn block_type(b: &Value) -> &str {
    b.get("type").and_then(Value::as_str).unwrap_or("")
}

fn instructions(system: &[Value]) -> String {
    system
        .iter()
        .filter_map(|b| match b {
            Value::String(s) => Some(s.as_str()),
            _ if block_type(b) == "text" => b.get("text").and_then(Value::as_str),
            _ => None,
        })
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Converts the conversation into Responses `input` items, in order.
pub(crate) fn input_items(messages: &[Value]) -> Vec<Value> {
    let mut items = Vec::new();
    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let blocks: Vec<Value> = match m.get("content") {
            Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        if role == "assistant" {
            assistant_items(&blocks, &mut items);
        } else {
            user_items(&blocks, &mut items);
        }
    }
    items
}

/// One user turn: `function_call_output` items first (each must follow the
/// assistant's `function_call` items it answers), then one user message
/// holding the turn's text and image parts in block order.
fn user_items(blocks: &[Value], items: &mut Vec<Value>) {
    let mut parts: Vec<Value> = Vec::new();
    for b in blocks {
        match block_type(b) {
            "text" => {
                if let Some(t) = b
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    parts.push(json!({"type": "input_text", "text": t}));
                }
            }
            "image" => match input_image(b) {
                Some(part) => parts.push(part),
                None => tracing::debug!("dropping image block without a usable source"),
            },
            PLATFORM_IMAGE_BLOCK => {
                parts.push(json!({"type": "input_text", "text": platform_image_placeholder(b)}));
            }
            "tool_result" => {
                let call_id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                let mut output = tool_result_text(b.get("content"));
                if b.get("is_error").and_then(Value::as_bool) == Some(true) {
                    output = format!("Error: {output}");
                }
                items.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
            }
            other => tracing::debug!(
                block_type = other,
                "dropping user content block the OpenAI provider cannot send"
            ),
        }
    }
    if !parts.is_empty() {
        items.push(json!({"type": "message", "role": "user", "content": parts}));
    }
}

/// The `input_image` part for an Anthropic `image` block: a base64 source
/// becomes a `data:` URL, a `url` source is passed through. `None` when the
/// source is missing or malformed.
fn input_image(b: &Value) -> Option<Value> {
    let source = b.get("source")?;
    let str_field = |k: &str| {
        source
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let image_url = match str_field("type")? {
        "base64" => format!(
            "data:{};base64,{}",
            str_field("media_type")?,
            str_field("data")?
        ),
        "url" => str_field("url")?.to_string(),
        _ => return None,
    };
    Some(json!({"type": "input_image", "image_url": image_url, "detail": IMAGE_DETAIL}))
}

/// `detail` sent with every `input_image` (design D6, open question: may
/// become `high` after E2E comparison).
const IMAGE_DETAIL: &str = "auto";

fn tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| block_type(b) == "text")
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Text placed before a [`COMPACTION_BLOCK`]'s summary when it is sent to an
/// OpenAI model (model-provider spec「已壓縮的對話換到 OpenAI」).
pub(crate) const COMPACTION_SUMMARY_PREFIX: &str = "先前對話摘要：\n";

fn assistant_items(blocks: &[Value], items: &mut Vec<Value>) {
    for b in blocks {
        match block_type(b) {
            "text" => {
                if let Some(t) = b
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    items.push(json!({"type": "message", "role": "assistant", "content": t}));
                }
            }
            "tool_use" => {
                let arguments = match b.get("input") {
                    // Raw text kept for arguments that were not valid JSON.
                    Some(Value::String(raw)) => raw.clone(),
                    Some(v) if !v.is_null() => v.to_string(),
                    _ => "{}".to_string(),
                };
                items.push(json!({
                    "type": "function_call",
                    "call_id": b.get("id").and_then(Value::as_str).unwrap_or(""),
                    "name": b.get("name").and_then(Value::as_str).unwrap_or(""),
                    "arguments": arguments,
                }));
            }
            // A compacted conversation's summary (conversation-compaction
            // D7): its text becomes a user message, its signature (Claude
            // only) is dropped.
            COMPACTION_BLOCK => {
                if let Some(summary) = b
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": [{
                            "type": "input_text",
                            "text": format!("{COMPACTION_SUMMARY_PREFIX}{summary}"),
                        }],
                    }));
                }
            }
            t if t == OPENAI_REASONING_BLOCK => {
                if let Some(item) = b.get("item").filter(|i| i.is_object()) {
                    items.push(item.clone());
                }
            }
            // `thinking` / `redacted_thinking` belong to Claude (D5).
            other => tracing::debug!(
                block_type = other,
                "dropping assistant content block the OpenAI provider cannot send"
            ),
        }
    }
}

/// Converts one Anthropic-shaped tool definition into an OpenAI function
/// tool (D2). Anthropic built-in client tools become function tools with
/// the parameters the platform's implementations accept; other built-in
/// types fail.
pub(crate) fn tool_definition(def: &Value) -> Result<Value, ProviderError> {
    let name = def
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| ProviderError::InvalidRequest("tool definition without a name".into()))?;
    match def.get("type").and_then(Value::as_str) {
        None | Some("custom") => {
            let mut tool = Map::new();
            tool.insert("type".into(), json!("function"));
            tool.insert("name".into(), json!(name));
            if let Some(d) = def.get("description").and_then(Value::as_str) {
                tool.insert("description".into(), json!(d));
            }
            let parameters = def
                .get("input_schema")
                .filter(|s| s.is_object())
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            tool.insert("parameters".into(), parameters);
            tool.insert("strict".into(), Value::Bool(false));
            Ok(Value::Object(tool))
        }
        Some(BASH_TOOL_TYPE) => Ok(function(name, BASH_DESCRIPTION, bash_parameters())),
        Some(TEXT_EDITOR_TOOL_TYPE) => Ok(function(
            name,
            TEXT_EDITOR_DESCRIPTION,
            text_editor_parameters(),
        )),
        Some(other) => Err(ProviderError::InvalidRequest(format!(
            "tool `{name}` has built-in type `{other}`, which the OpenAI provider cannot convert"
        ))),
    }
}

fn function(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "name": name,
        "description": description,
        "parameters": parameters,
        "strict": false,
    })
}

const BASH_DESCRIPTION: &str = "Run a shell command in the sandbox. Every call runs in a fresh \
`sh -c` in /workspace: working directory changes and environment variables do not carry over \
between calls, while files in /workspace and /tmp persist for the rest of the run. Returns \
stdout, stderr and the exit status. Long output is truncated.";

/// Parameters accepted by `crates/agent-loop/src/tools/bash.rs`
/// (`command`, or `restart: true`).
fn bash_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "string",
                "description": "The shell command to run."
            },
            "restart": {
                "type": "boolean",
                "description": "Set to true to restart the shell instead of running a command (there is no persistent shell, so this only explains that)."
            }
        },
        "additionalProperties": false
    })
}

const TEXT_EDITOR_DESCRIPTION: &str = "View, create and edit files under /workspace. Commands: \
`view` (a file with line numbers, or a directory listing; optional `view_range`), `create` \
(write `file_text` to a new or existing file), `str_replace` (replace the single exact \
occurrence of `old_str` with `new_str`), `insert` (insert `insert_text` after line \
`insert_line`, 0 for the beginning). `path` must be an absolute path under /workspace.";

/// Parameters accepted by `crates/agent-loop/src/tools/text_editor.rs`
/// (same names as Anthropic's `text_editor_20250728`; `undo_edit` is not
/// supported by the implementation and is not offered).
fn text_editor_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "string",
                "enum": ["view", "create", "str_replace", "insert"],
                "description": "The operation to perform."
            },
            "path": {
                "type": "string",
                "description": "Absolute path of the file or directory under /workspace, e.g. /workspace/notes.txt."
            },
            "file_text": {
                "type": "string",
                "description": "`create`: the full content of the file."
            },
            "old_str": {
                "type": "string",
                "description": "`str_replace`: the exact text to replace; it must occur exactly once."
            },
            "new_str": {
                "type": "string",
                "description": "`str_replace`: the replacement text (empty or omitted deletes old_str)."
            },
            "insert_line": {
                "type": "integer",
                "minimum": 0,
                "description": "`insert`: the line after which to insert (0 inserts at the beginning)."
            },
            "insert_text": {
                "type": "string",
                "description": "`insert`: the text to insert."
            },
            "view_range": {
                "type": "array",
                "items": {"type": "integer"},
                "minItems": 2,
                "maxItems": 2,
                "description": "`view`: [start_line, end_line], 1-based and inclusive; end_line -1 means the end of the file."
            }
        },
        "required": ["command", "path"],
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> MessagesRequest {
        MessagesRequest::new("gpt-6.1-sol")
    }

    #[test]
    fn minimal_body() {
        let r = req().messages(vec![json!({"role": "user", "content": "hi"})]);
        assert_eq!(
            request_body(&r).unwrap(),
            json!({
                "model": "gpt-6.1-sol",
                "stream": true,
                "store": false,
                "include": ["reasoning.encrypted_content"],
                "max_output_tokens": 64000,
                "input": [
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
                ]
            })
        );
    }

    #[test]
    fn full_body() {
        let r = req()
            .system(vec![
                json!({"type": "text", "text": "You are helpful.", "cache_control": {"type": "ephemeral"}}),
                json!({"type": "text", "text": "Be brief."}),
            ])
            .messages(vec![json!({"role": "user", "content": "hi"})])
            .tools(vec![json!({
                "name": "list_schedules",
                "description": "List schedules",
                "input_schema": {"type": "object", "properties": {"limit": {"type": "integer"}}}
            })])
            .max_tokens(1000)
            .effort("high");
        let body = request_body(&r).unwrap();
        assert_eq!(body["instructions"], "You are helpful.\n\nBe brief.");
        assert_eq!(body["max_output_tokens"], 1000);
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "name": "list_schedules",
                "description": "List schedules",
                "parameters": {"type": "object", "properties": {"limit": {"type": "integer"}}},
                "strict": false
            }])
        );
        for banned in [
            "previous_response_id",
            "temperature",
            "top_p",
            "thinking",
            "cache_control",
            "messages",
            "system",
            "max_tokens",
        ] {
            assert!(body.get(banned).is_none(), "{banned}");
        }
    }

    #[test]
    fn every_content_block_kind() {
        let r = req().messages(vec![
            json!({"role": "user", "content": [
                {"type": "text", "text": "[context] time"},
                {"type": "text", "text": "list files", "cache_control": {"type": "ephemeral"}}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                {"type": "redacted_thinking", "data": "xyz"},
                {"type": "text", "text": "Let me look."},
                {"type": "tool_use", "id": "call_1", "name": "bash", "input": {"command": "ls"}},
                {"type": "tool_use", "id": "call_2", "name": "bash", "input": "{\"command\": \"ca"}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "a.txt", "is_error": false},
                {"type": "tool_result", "tool_use_id": "call_2", "content": [{"type": "text", "text": "bad"}, {"type": "text", "text": "input"}], "is_error": true},
                {"type": "text", "text": "thanks"}
            ]}),
        ]);
        let body = request_body(&r).unwrap();
        assert_eq!(
            body["input"],
            json!([
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "[context] time"},
                    {"type": "input_text", "text": "list files"}
                ]},
                {"type": "message", "role": "assistant", "content": "Let me look."},
                {"type": "function_call", "call_id": "call_1", "name": "bash", "arguments": "{\"command\":\"ls\"}"},
                {"type": "function_call", "call_id": "call_2", "name": "bash", "arguments": "{\"command\": \"ca"},
                {"type": "function_call_output", "call_id": "call_1", "output": "a.txt"},
                {"type": "function_call_output", "call_id": "call_2", "output": "Error: bad\ninput"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "thanks"}]}
            ])
        );
        let text = body.to_string();
        assert!(
            !text.contains("thinking") && !text.contains("sig"),
            "{text}"
        );
    }

    #[test]
    fn openai_reasoning_is_restored_unchanged() {
        let item = json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [],
            "encrypted_content": "gAAAAB-opaque",
            "status": "completed"
        });
        let r = req().messages(vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": [
                {"type": OPENAI_REASONING_BLOCK, "item": item},
                {"type": "tool_use", "id": "call_1", "name": "bash", "input": {}}
            ]}),
        ]);
        let body = request_body(&r).unwrap();
        assert_eq!(body["input"][1], item);
        assert_eq!(body["input"][2]["arguments"], "{}");
    }

    #[test]
    fn builtin_tools_become_functions() {
        let r = req().tools(vec![
            json!({"type": "bash_20250124", "name": "bash"}),
            json!({"type": "text_editor_20250728", "name": "str_replace_based_edit_tool"}),
        ]);
        let body = request_body(&r).unwrap();
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["name"], "bash");
        assert_eq!(tools[0]["strict"], false);
        assert_eq!(
            tools[0]["parameters"]["properties"]["command"]["type"],
            "string"
        );
        assert_eq!(
            tools[0]["parameters"]["properties"]["restart"]["type"],
            "boolean"
        );
        assert_eq!(tools[1]["name"], "str_replace_based_edit_tool");
        let p = &tools[1]["parameters"];
        assert_eq!(p["required"], json!(["command", "path"]));
        assert_eq!(
            p["properties"]["command"]["enum"],
            json!(["view", "create", "str_replace", "insert"])
        );
        for k in [
            "file_text",
            "old_str",
            "new_str",
            "insert_line",
            "insert_text",
            "view_range",
        ] {
            assert!(p["properties"].get(k).is_some(), "{k}");
        }
        assert!(tools.iter().all(|t| t["description"].as_str().is_some()));
    }

    #[test]
    fn unknown_builtin_tool_is_invalid_request() {
        for t in [
            json!({"type": "computer_20250124", "name": "computer"}),
            json!({"type": "bash_20241022", "name": "bash"}),
            json!({"type": "web_search_20250305", "name": "web_search"}),
        ] {
            let err = request_body(&req().tools(vec![t.clone()])).unwrap_err();
            assert!(
                matches!(err, ProviderError::InvalidRequest(ref m) if m.contains(t["type"].as_str().unwrap())),
                "{err:?}"
            );
        }
        assert!(matches!(
            request_body(&req().tools(vec![json!({"description": "x"})])),
            Err(ProviderError::InvalidRequest(_))
        ));
    }

    #[test]
    fn unknown_and_claude_models_are_invalid_request() {
        for m in ["claude-opus-5-5", "gpt-nope"] {
            let err = request_body(&MessagesRequest::new(m)).unwrap_err();
            assert!(matches!(err, ProviderError::InvalidRequest(ref msg) if msg.contains(m)));
        }
    }

    #[test]
    fn serialization_is_byte_stable() {
        let r = req()
            .tools(vec![json!({"name": "b", "input_schema": {"z": 1, "a": 2}})])
            .messages(vec![json!({"role": "user", "content": "x"})]);
        let a = serde_json::to_vec(&request_body(&r).unwrap()).unwrap();
        let b = serde_json::to_vec(&request_body(&r).unwrap()).unwrap();
        assert_eq!(a, b);
    }

    fn image(media_type: &str, data: &str) -> Value {
        json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
    }

    fn input_image(url: &str) -> Value {
        json!({"type": "input_image", "image_url": url, "detail": "auto"})
    }

    #[test]
    fn image_only_user_turn() {
        let r = req().messages(vec![json!({"role": "user", "content": [
            image("image/jpeg", "/9j/4AAQ")
        ]})]);
        assert_eq!(
            request_body(&r).unwrap()["input"],
            json!([{"type": "message", "role": "user", "content": [
                input_image("data:image/jpeg;base64,/9j/4AAQ")
            ]}])
        );
    }

    #[test]
    fn text_and_images_interleaved_keep_order_in_one_message() {
        let r = req().messages(vec![
            json!({"role": "user", "content": [
                {"type": "text", "text": "[context]"},
                image("image/png", "iVBORw0K"),
                {"type": "text", "text": "and"},
                image("image/webp", "UklGR"),
                {"type": "text", "text": "what are these?"}
            ]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "two cats"}]}),
        ]);
        assert_eq!(
            request_body(&r).unwrap()["input"],
            json!([
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "[context]"},
                    input_image("data:image/png;base64,iVBORw0K"),
                    {"type": "input_text", "text": "and"},
                    input_image("data:image/webp;base64,UklGR"),
                    {"type": "input_text", "text": "what are these?"}
                ]},
                {"type": "message", "role": "assistant", "content": "two cats"}
            ])
        );
    }

    #[test]
    fn image_next_to_tool_results() {
        let r = req().messages(vec![
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_1", "name": "bash", "input": {"command": "ls"}},
                {"type": "tool_use", "id": "call_2", "name": "bash", "input": {"command": "pwd"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "a.png"},
                image("image/png", "AAAA"),
                {"type": "tool_result", "tool_use_id": "call_2", "content": "/workspace"},
                {"type": "text", "text": "look"}
            ]}),
        ]);
        assert_eq!(
            request_body(&r).unwrap()["input"],
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
                {"type": "function_call", "call_id": "call_1", "name": "bash", "arguments": "{\"command\":\"ls\"}"},
                {"type": "function_call", "call_id": "call_2", "name": "bash", "arguments": "{\"command\":\"pwd\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "a.png"},
                {"type": "function_call_output", "call_id": "call_2", "output": "/workspace"},
                {"type": "message", "role": "user", "content": [
                    input_image("data:image/png;base64,AAAA"),
                    {"type": "input_text", "text": "look"}
                ]}
            ])
        );
    }

    #[test]
    fn leftover_platform_image_becomes_placeholder_text() {
        let r = req().messages(vec![json!({"role": "user", "content": [
            {"type": PLATFORM_IMAGE_BLOCK, "sha256": "ab", "media_type": "image/jpeg",
             "name": "photo.jpg", "path": "/workspace/inbox/1/photo.jpg"},
            {"type": "text", "text": "what is this?"}
        ]})]);
        let body = request_body(&r).unwrap();
        assert_eq!(
            body["input"],
            json!([{"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "[image omitted: photo.jpg]"},
                {"type": "input_text", "text": "what is this?"}
            ]}])
        );
        assert!(!body.to_string().contains("sha256"));
    }

    #[test]
    fn url_source_and_malformed_images() {
        let r = req().messages(vec![json!({"role": "user", "content": [
            {"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png"}},
            {"type": "image"},
            {"type": "text", "text": "x"}
        ]})]);
        assert_eq!(
            request_body(&r).unwrap()["input"],
            json!([{"type": "message", "role": "user", "content": [
                input_image("https://example.com/a.png"),
                {"type": "input_text", "text": "x"}
            ]}])
        );
    }

    #[test]
    fn image_serialization_is_byte_stable() {
        let r = req().messages(vec![json!({"role": "user", "content": [
            {"type": "text", "text": "a"},
            image("image/jpeg", "/9j/4AAQSkZJRg"),
            {"type": "tool_result", "tool_use_id": "c", "content": "o"}
        ]})]);
        let a = serde_json::to_vec(&request_body(&r).unwrap()).unwrap();
        let b = serde_json::to_vec(&request_body(&r).unwrap()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn context_editing_is_never_carried() {
        let base = req().messages(vec![json!({"role": "user", "content": "hi"})]);
        let with = base.clone().context_editing(crate::ContextEditing {
            trigger_input_tokens: 60_000,
            keep_tool_uses: 5,
            clear_at_least_input_tokens: 20_000,
            clear_tool_inputs: true,
            keep_thinking_turns: Some(2),
        });
        let body = request_body(&with).unwrap();
        assert_eq!(body, request_body(&base).unwrap());
        assert!(!body.to_string().contains("context_management"));
    }

    #[test]
    fn leading_compaction_block_becomes_summary_text() {
        let r = req().messages(vec![
            json!({"role": "assistant", "content": [
                {"type": "compaction", "content": "使用者偏好繁體中文；Drive 檔案 ID abc123", "signature": "SIG_SECRET"}
            ]}),
            json!({"role": "user", "content": [{"type": "text", "text": "那個檔案呢？"}]}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "c1", "name": "bash", "input": {"command": "ls"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "c1", "content": "a.txt"}
            ]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "找到了"}]}),
        ]);
        let body = request_body(&r).unwrap();
        assert_eq!(
            body["input"],
            json!([
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "先前對話摘要：\n使用者偏好繁體中文；Drive 檔案 ID abc123"}
                ]},
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "那個檔案呢？"}
                ]},
                {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"ls\"}"},
                {"type": "function_call_output", "call_id": "c1", "output": "a.txt"},
                {"type": "message", "role": "assistant", "content": "找到了"}
            ])
        );
        let text = body.to_string();
        assert!(!text.contains("SIG_SECRET"), "{text}");
        assert!(!text.contains("signature"), "{text}");
        assert!(!text.contains("\"compaction\""), "{text}");
    }

    #[test]
    fn compaction_request_field_is_never_carried() {
        let base = req().messages(vec![json!({"role": "user", "content": "hi"})]);
        let with = base.clone().compaction(crate::Compaction::new("keep ids"));
        assert_eq!(request_body(&with).unwrap(), request_body(&base).unwrap());
    }

    #[test]
    fn empty_compaction_block_is_dropped() {
        let r = req().messages(vec![
            json!({"role": "assistant", "content": [
                {"type": "compaction", "content": "", "signature": "s"}
            ]}),
            json!({"role": "user", "content": "hi"}),
        ]);
        assert_eq!(
            request_body(&r).unwrap()["input"],
            json!([{"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "hi"}
            ]}])
        );
    }
}
