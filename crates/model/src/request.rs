//! Messages request and its wire body (design D2, D3, D5).

use serde_json::{Map, Value, json};

use crate::{ProviderError, ProviderKind, catalog};

/// `anthropic-version` header sent to both providers. Bedrock accepts this
/// version for Claude 4.7 and later models.
pub const ANTHROPIC_VERSION: &str = "2026-10-21";

/// Content block type the agent loop stores in history in place of image
/// bytes: `{"type": "platform_image", "sha256", "media_type", "name",
/// "path"}` (agent-image-input D4). The loop replaces every such block with
/// an `image` block or a text placeholder before a request is built; one
/// that still reaches [`wire_body`] or the OpenAI conversion is sent as a
/// text placeholder, never as an unknown block type.
pub const PLATFORM_IMAGE_BLOCK: &str = "platform_image";

/// `anthropic-beta` value enabling `context_management` (context-editing D2).
pub const CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";

/// `anthropic-beta` value enabling on-demand compaction (conversation-
/// compaction D5). Required both on the compaction request and on every
/// later request whose `messages` carry a [`COMPACTION_BLOCK`].
pub const COMPACTION_BETA: &str = "compact-2026-09-04";

/// Content block type of a provider-generated conversation summary:
/// `{"type": "compaction", "content": "<summary>", "signature": "..."}`
/// (conversation-compaction D1). It is kept verbatim and sent back as the
/// first message's only block; the OpenAI conversion turns it into text.
pub const COMPACTION_BLOCK: &str = "compaction";

/// On-demand compaction parameters (conversation-compaction D5): the
/// request asks the provider to summarize `messages` into one
/// [`COMPACTION_BLOCK`] instead of answering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compaction {
    /// What the summary must keep; omitted from the wire body when empty.
    pub instructions: String,
}

impl Compaction {
    pub fn new(instructions: impl Into<String>) -> Self {
        Self {
            instructions: instructions.into(),
        }
    }

    /// The `compaction` request field.
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("type".into(), Value::String("summarize".into()));
        if !self.instructions.is_empty() {
            obj.insert(
                "instructions".into(),
                Value::String(self.instructions.clone()),
            );
        }
        Value::Object(obj)
    }
}

/// Context editing parameters (context-editing D1/D2): the provider clears
/// older tool results and thinking blocks before the model sees the prompt.
/// The conversation the platform stores and sends stays complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextEditing {
    /// `clear_tool_uses` trigger: prompt input tokens above this.
    pub trigger_input_tokens: u64,
    /// Most recent tool use/result pairs kept.
    pub keep_tool_uses: u64,
    /// Minimum input tokens each clearing must free.
    pub clear_at_least_input_tokens: u64,
    /// Also clear the tool call inputs, not only the results.
    pub clear_tool_inputs: bool,
    /// Most recent turns whose thinking blocks are kept. `None` keeps all
    /// thinking blocks (`keep: "all"`, idle-warm-compaction D7): clearing
    /// the oldest turn on every new user turn invalidates the cached prefix.
    pub keep_thinking_turns: Option<u64>,
}

impl ContextEditing {
    /// The `context_management` request field. `clear_thinking_20251015`
    /// must be listed first.
    pub fn to_json(&self) -> Value {
        let keep_thinking = match self.keep_thinking_turns {
            Some(n) => json!({"type": "thinking_turns", "value": n}),
            None => json!("all"),
        };
        json!({"edits": [
            {
                "type": "clear_thinking_20251015",
                "keep": keep_thinking
            },
            {
                "type": "clear_tool_uses_20250919",
                "trigger": {"type": "input_tokens", "value": self.trigger_input_tokens},
                "keep": {"type": "tool_uses", "value": self.keep_tool_uses},
                "clear_at_least": {
                    "type": "input_tokens",
                    "value": self.clear_at_least_input_tokens
                },
                "clear_tool_inputs": self.clear_tool_inputs
            }
        ]})
    }
}

/// Default `max_tokens`; requests are always streamed so a large value does
/// not risk HTTP timeouts.
pub const DEFAULT_MAX_TOKENS: u32 = 64_000;

/// One Messages request as the agent loop sees it.
///
/// `system`, `messages` and `tools` are raw JSON so that content blocks the
/// platform does not model (for example `thinking`) round-trip unchanged.
#[derive(Debug, Clone, PartialEq)]
pub struct MessagesRequest {
    /// First-party model id (`claude-opus-5-5`); mapped through the catalog
    /// for the provider in use.
    pub model: String,
    /// System prompt blocks (`{"type": "text", "text": ...}`); omitted from
    /// the wire body when empty.
    pub system: Vec<Value>,
    /// Conversation messages (`{"role": ..., "content": ...}`).
    pub messages: Vec<Value>,
    /// Tool definitions; `tool_choice: auto` is sent only when non-empty.
    pub tools: Vec<Value>,
    pub max_tokens: u32,
    /// `output_config.effort` (`low` … `max`); omitted when `None`.
    pub effort: Option<String>,
    /// Context editing for Claude providers (`context_management` + beta
    /// header); omitted when `None`. Never carried by the OpenAI conversion.
    pub context_editing: Option<ContextEditing>,
    /// On-demand compaction (`compaction` + beta header, conversation-
    /// compaction D5). When set, `context_management` is never sent (the
    /// API rejects both together). Ignored by the OpenAI provider.
    pub compaction: Option<Compaction>,
    /// Top-level `cache_control` (automatic prompt caching); `false` for a
    /// one-off request whose prefix is never read again, such as a
    /// platform summary (compaction-platform-summary 3.6). Default `true`.
    pub cache_prompt: bool,
}

impl Default for MessagesRequest {
    fn default() -> Self {
        Self {
            model: String::new(),
            system: Vec::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            max_tokens: DEFAULT_MAX_TOKENS,
            effort: None,
            context_editing: None,
            compaction: None,
            cache_prompt: true,
        }
    }
}

impl MessagesRequest {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            ..Self::default()
        }
    }

    pub fn system(mut self, system: Vec<Value>) -> Self {
        self.system = system;
        self
    }

    pub fn messages(mut self, messages: Vec<Value>) -> Self {
        self.messages = messages;
        self
    }

    pub fn tools(mut self, tools: Vec<Value>) -> Self {
        self.tools = tools;
        self
    }

    pub fn max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn effort(mut self, effort: impl Into<String>) -> Self {
        self.effort = Some(effort.into());
        self
    }

    pub fn context_editing(mut self, editing: ContextEditing) -> Self {
        self.context_editing = Some(editing);
        self
    }

    /// Turns top-level prompt caching on or off (default on).
    pub fn cache_prompt(mut self, cache: bool) -> Self {
        self.cache_prompt = cache;
        self
    }

    pub fn compaction(mut self, compaction: Compaction) -> Self {
        self.compaction = Some(compaction);
        self
    }

    /// Whether any message carries a [`COMPACTION_BLOCK`] (a compacted
    /// conversation sent back), which requires [`COMPACTION_BETA`].
    pub fn carries_compaction_block(&self) -> bool {
        self.messages.iter().any(|m| {
            m.get("content")
                .and_then(Value::as_array)
                .is_some_and(|c| c.iter().any(is_compaction_block))
        })
    }

    /// Whether the Claude wire body carries `context_management`: context
    /// editing is set and this is not a compaction request.
    pub fn sends_context_management(&self) -> bool {
        self.context_editing.is_some() && self.compaction.is_none()
    }

    /// The `anthropic-beta` header value a Claude provider sends with this
    /// request, if any: [`CONTEXT_MANAGEMENT_BETA`] when the body carries
    /// `context_management`, [`COMPACTION_BETA`] when it asks for
    /// compaction or carries a [`COMPACTION_BLOCK`]; comma-joined in that
    /// order when both apply.
    pub fn anthropic_beta(&self) -> Option<String> {
        let mut betas = Vec::new();
        if self.sends_context_management() {
            betas.push(CONTEXT_MANAGEMENT_BETA);
        }
        if self.compaction.is_some() || self.carries_compaction_block() {
            betas.push(COMPACTION_BETA);
        }
        (!betas.is_empty()).then(|| betas.join(","))
    }
}

/// Whether `b` is a [`COMPACTION_BLOCK`].
pub fn is_compaction_block(b: &Value) -> bool {
    b.get("type").and_then(Value::as_str) == Some(COMPACTION_BLOCK)
}

/// Builds the JSON body sent to `kind`'s Messages endpoint.
///
/// - `stream: true`, `thinking: {type: "adaptive"}`, top-level
///   `cache_control: {type: "ephemeral"}` (automatic caching of the
///   conversation tail).
/// - `output_config.effort` only when set; `tool_choice: {type: "auto"}`
///   only when tools are present (forced tool choice is rejected by current
///   models).
/// - For models without adaptive thinking in the catalog
///   ([`catalog::supports_adaptive_thinking`], e.g. `claude-haiku-4-5`)
///   neither `thinking` nor `output_config.effort` is sent
///   (compaction-platform-summary D3).
/// - Never `temperature` / `top_p` / `top_k` (rejected on `2026-10-21`).
/// - Content blocks of type [`crate::OPENAI_REASONING_BLOCK`] (OpenAI
///   reasoning items kept from an earlier OpenAI turn, tenant-byok-providers
///   design D5) are dropped; a message left without content is dropped and
///   same-role neighbours are merged so roles still alternate.
/// - `image` blocks (`{"type": "image", "source": {"type": "base64",
///   "media_type", "data"}}`) are native Messages content and pass through
///   unchanged; a leftover [`PLATFORM_IMAGE_BLOCK`] is sent as the text
///   `[image omitted: <name>]`, never as an unknown block type
///   (agent-image-input D6).
/// - `compaction: {type: "summarize", instructions}` when
///   [`MessagesRequest::compaction`] is set; `context_management` is then
///   omitted even with context editing set (conversation-compaction D5).
///   [`COMPACTION_BLOCK`]s in `messages` pass through unchanged.
/// - The model id is mapped through the catalog; unknown models fail with
///   [`ProviderError::InvalidRequest`] before any HTTP request is made.
///
/// Serialization is deterministic (object keys are sorted), so identical
/// inputs produce identical bytes — which prompt caching relies on.
pub fn wire_body(kind: ProviderKind, req: &MessagesRequest) -> Result<Value, ProviderError> {
    let model = catalog::resolve_model(kind, &req.model)
        .map_err(|e| ProviderError::InvalidRequest(e.to_string()))?;
    let mut body = Map::new();
    body.insert("model".into(), Value::String(model));
    body.insert("max_tokens".into(), json!(req.max_tokens));
    body.insert("stream".into(), Value::Bool(true));
    // Models without adaptive thinking (Claude Haiku 4.5) accept neither
    // the adaptive `thinking` object nor `output_config.effort`
    // (compaction-platform-summary D3); every other body is unchanged.
    let adaptive = catalog::supports_adaptive_thinking(&req.model);
    if adaptive {
        body.insert("thinking".into(), json!({"type": "adaptive"}));
    }
    // A compaction request's prefix is never read again (later turns start
    // with the summary), so writing it to the cache only adds the cache
    // write premium (conversation-compaction D5).
    if req.compaction.is_none() && req.cache_prompt {
        body.insert("cache_control".into(), json!({"type": "ephemeral"}));
    }
    if !req.system.is_empty() {
        body.insert("system".into(), Value::Array(req.system.clone()));
    }
    body.insert(
        "messages".into(),
        Value::Array(claude_messages(&req.messages)),
    );
    if !req.tools.is_empty() {
        body.insert("tools".into(), Value::Array(req.tools.clone()));
        body.insert("tool_choice".into(), json!({"type": "auto"}));
    }
    if let Some(effort) = req.effort.as_ref().filter(|_| adaptive) {
        body.insert("output_config".into(), json!({"effort": effort}));
    }
    if let Some(compaction) = &req.compaction {
        body.insert("compaction".into(), compaction.to_json());
    } else if let Some(editing) = &req.context_editing {
        body.insert("context_management".into(), editing.to_json());
    }
    Ok(Value::Object(body))
}

/// `messages` as a Claude provider accepts them:
/// - content blocks only an OpenAI model can use are dropped (D5); a message
///   left without content is dropped and same-role neighbours are merged;
/// - a leftover [`PLATFORM_IMAGE_BLOCK`] (one the agent loop did not expand)
///   becomes a text placeholder (agent-image-input D6), also inside
///   `tool_result` content;
/// - every other block, including `image` and [`COMPACTION_BLOCK`]s,
///   passes through unchanged.
///
/// Copied unchanged when there is nothing to rewrite, so the common Claude
/// path produces the same bytes as before.
fn claude_messages(messages: &[Value]) -> Vec<Value> {
    let is_foreign =
        |b: &Value| b.get("type").and_then(Value::as_str) == Some(crate::OPENAI_REASONING_BLOCK);
    let needs_rewrite = messages.iter().any(|m| {
        m.get("content")
            .and_then(Value::as_array)
            .is_some_and(|c| c.iter().any(|b| is_foreign(b) || has_platform_image(b)))
    });
    if !needs_rewrite {
        return messages.to_vec();
    }
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for m in messages {
        let mut m = m.clone();
        if let Some(Value::Array(blocks)) = m.get_mut("content") {
            blocks.retain(|b| !is_foreign(b));
            if blocks.is_empty() {
                continue;
            }
            blocks.iter_mut().for_each(replace_platform_images);
        }
        let role = m.get("role").cloned();
        match out.last_mut() {
            Some(prev) if prev.get("role") == role.as_ref() && role.is_some() => {
                let mut merged = content_blocks(prev.get("content"));
                merged.extend(content_blocks(m.get("content")));
                prev["content"] = Value::Array(merged);
            }
            _ => out.push(m),
        }
    }
    out
}

fn is_platform_image(b: &Value) -> bool {
    b.get("type").and_then(Value::as_str) == Some(PLATFORM_IMAGE_BLOCK)
}

/// Whether `b` is, or (as a `tool_result`) contains, a
/// [`PLATFORM_IMAGE_BLOCK`].
fn has_platform_image(b: &Value) -> bool {
    is_platform_image(b)
        || b.get("content")
            .and_then(Value::as_array)
            .is_some_and(|c| c.iter().any(is_platform_image))
}

/// Replaces `b`, or the blocks of its `tool_result` content, with a text
/// placeholder where it is a [`PLATFORM_IMAGE_BLOCK`].
fn replace_platform_images(b: &mut Value) {
    if is_platform_image(b) {
        *b = json!({"type": "text", "text": platform_image_placeholder(b)});
    } else if let Some(Value::Array(inner)) = b.get_mut("content") {
        for c in inner.iter_mut().filter(|c| is_platform_image(c)) {
            *c = json!({"type": "text", "text": platform_image_placeholder(c)});
        }
    }
}

/// Text sent in place of a [`PLATFORM_IMAGE_BLOCK`] that reached a provider
/// conversion unexpanded: `[image omitted: <name>]` (`image` when the block
/// has no name).
pub(crate) fn platform_image_placeholder(block: &Value) -> String {
    let name = block
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
        .unwrap_or("image");
    format!("[image omitted: {name}]")
}

fn content_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::Array(a)) => a.clone(),
        Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
        Some(other) => vec![other.clone()],
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_max_tokens_is_64000() {
        assert_eq!(MessagesRequest::default().max_tokens, 64_000);
        assert_eq!(MessagesRequest::new("claude-opus-5-5").max_tokens, 64_000);
    }

    #[test]
    fn minimal_body() {
        let req = MessagesRequest::new("claude-opus-5-5")
            .messages(vec![json!({"role": "user", "content": "hi"})]);
        let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
        assert_eq!(
            body,
            json!({
                "model": "claude-opus-5-5",
                "max_tokens": 64000,
                "stream": true,
                "thinking": {"type": "adaptive"},
                "cache_control": {"type": "ephemeral"},
                "messages": [{"role": "user", "content": "hi"}]
            })
        );
    }

    #[test]
    fn full_body_for_bedrock() {
        let req = MessagesRequest::new("claude-sonnet-5-5")
            .system(vec![
                json!({"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}),
            ])
            .messages(vec![json!({"role": "user", "content": "hi"})])
            .tools(vec![json!({"type": "bash_20250124", "name": "bash"})])
            .max_tokens(1000)
            .effort("medium");
        let body = wire_body(ProviderKind::Bedrock, &req).unwrap();
        assert_eq!(
            body,
            json!({
                "model": "anthropic.claude-sonnet-5-5",
                "max_tokens": 1000,
                "stream": true,
                "thinking": {"type": "adaptive"},
                "cache_control": {"type": "ephemeral"},
                "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "bash_20250124", "name": "bash"}],
                "tool_choice": {"type": "auto"},
                "output_config": {"effort": "medium"}
            })
        );
        for banned in ["temperature", "top_p", "top_k"] {
            assert!(body.get(banned).is_none());
        }
    }

    #[test]
    fn haiku_4_5_body_has_no_thinking_or_effort() {
        let req = MessagesRequest::new("claude-haiku-4-5")
            .system(vec![json!({"type": "text", "text": "sys"})])
            .messages(vec![json!({"role": "user", "content": "hi"})])
            .max_tokens(8192)
            .effort("low");
        let body = wire_body(ProviderKind::Bedrock, &req).unwrap();
        assert_eq!(
            body,
            json!({
                "model": "anthropic.claude-haiku-4-5",
                "max_tokens": 8192,
                "stream": true,
                "cache_control": {"type": "ephemeral"},
                "system": [{"type": "text", "text": "sys"}],
                "messages": [{"role": "user", "content": "hi"}]
            })
        );
        let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
        assert_eq!(body["model"], "claude-haiku-4-5");
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn adaptive_models_keep_thinking_and_effort_bytes() {
        // Every other catalog Claude model still gets the exact same bytes
        // as before the adaptive_thinking flag existed.
        for m in catalog::family_models(catalog::ModelFamily::Claude) {
            if m == "claude-haiku-4-5" {
                continue;
            }
            let req = MessagesRequest::new(m)
                .messages(vec![json!({"role": "user", "content": "hi"})])
                .max_tokens(1000)
                .effort("medium");
            let bytes =
                serde_json::to_string(&wire_body(ProviderKind::Anthropic, &req).unwrap()).unwrap();
            assert_eq!(
                bytes,
                format!(
                    r#"{{"cache_control":{{"type":"ephemeral"}},"max_tokens":1000,"messages":[{{"content":"hi","role":"user"}}],"model":"{m}","output_config":{{"effort":"medium"}},"stream":true,"thinking":{{"type":"adaptive"}}}}"#
                ),
                "{m}"
            );
        }
    }

    #[test]
    fn unknown_model_is_invalid_request() {
        let err = wire_body(ProviderKind::Anthropic, &MessagesRequest::new("nope")).unwrap_err();
        assert!(matches!(err, ProviderError::InvalidRequest(ref m) if m.contains("nope")));
    }

    #[test]
    fn serialization_is_byte_stable() {
        let req = MessagesRequest::new("claude-opus-5-5")
            .tools(vec![json!({"name": "b", "input_schema": {"z": 1, "a": 2}})])
            .messages(vec![json!({"role": "user", "content": "x"})]);
        let a = serde_json::to_vec(&wire_body(ProviderKind::Anthropic, &req).unwrap()).unwrap();
        let b = serde_json::to_vec(&wire_body(ProviderKind::Anthropic, &req).unwrap()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn openai_reasoning_blocks_are_dropped_for_claude() {
        let req = MessagesRequest::new("claude-sonnet-5-5").messages(vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": [
                {"type": "openai_reasoning", "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "gAAA"}},
                {"type": "text", "text": "hello"},
                {"type": "tool_use", "id": "call_1", "name": "bash", "input": {"command": "ls"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "a.txt", "is_error": false}
            ]}),
        ]);
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            let body = wire_body(kind, &req).unwrap();
            assert_eq!(
                body["messages"][1]["content"],
                json!([
                    {"type": "text", "text": "hello"},
                    {"type": "tool_use", "id": "call_1", "name": "bash", "input": {"command": "ls"}}
                ])
            );
            assert_eq!(body["messages"][2], req.messages[2]);
        }
    }

    #[test]
    fn message_left_empty_is_dropped_and_neighbours_merged() {
        let req = MessagesRequest::new("claude-opus-5-5").messages(vec![
            json!({"role": "user", "content": "first"}),
            json!({"role": "assistant", "content": [
                {"type": "openai_reasoning", "item": {"type": "reasoning", "id": "rs_1"}}
            ]}),
            json!({"role": "user", "content": [{"type": "text", "text": "second"}]}),
        ]);
        let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": [
                {"type": "text", "text": "first"},
                {"type": "text", "text": "second"}
            ]}])
        );
    }

    #[test]
    fn thinking_blocks_are_kept_for_claude() {
        let msgs = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "text", "text": "hello"}
            ]}),
        ];
        let req = MessagesRequest::new("claude-opus-5-5").messages(msgs.clone());
        let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
        assert_eq!(body["messages"], Value::Array(msgs));
    }

    fn image(media_type: &str, data: &str) -> Value {
        json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
    }

    fn platform_image(name: &str) -> Value {
        json!({
            "type": PLATFORM_IMAGE_BLOCK,
            "sha256": "ab".repeat(32),
            "media_type": "image/jpeg",
            "name": name,
            "path": format!("/workspace/inbox/1/{name}")
        })
    }

    #[test]
    fn image_blocks_pass_through_unchanged() {
        let msgs = vec![
            json!({"role": "user", "content": [
                {"type": "text", "text": "[context]"},
                image("image/jpeg", "/9j/4AAQ"),
                {"type": "text", "text": "what is this?"}
            ]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "a cat"}]}),
            json!({"role": "user", "content": [
                image("image/png", "iVBORw0K"),
                {"type": "text", "text": "and this?"}
            ]}),
        ];
        let req = MessagesRequest::new("claude-sonnet-5").messages(msgs.clone());
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            let body = wire_body(kind, &req).unwrap();
            assert_eq!(body["messages"], Value::Array(msgs.clone()), "{kind:?}");
        }
    }

    #[test]
    fn image_blocks_survive_reasoning_merge_path() {
        let req = MessagesRequest::new("claude-opus-5-5").messages(vec![
            json!({"role": "user", "content": [
                image("image/webp", "UklGR"),
                {"type": "text", "text": "first"}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "openai_reasoning", "item": {"type": "reasoning", "id": "rs_1"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "text", "text": "second"},
                image("image/gif", "R0lGOD")
            ]}),
        ]);
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            let body = wire_body(kind, &req).unwrap();
            assert_eq!(
                body["messages"],
                json!([{"role": "user", "content": [
                    image("image/webp", "UklGR"),
                    {"type": "text", "text": "first"},
                    {"type": "text", "text": "second"},
                    image("image/gif", "R0lGOD")
                ]}]),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn leftover_platform_image_becomes_placeholder_text() {
        let req = MessagesRequest::new("claude-sonnet-5-5").messages(vec![
            json!({"role": "user", "content": [
                platform_image("photo.jpg"),
                image("image/jpeg", "/9j/"),
                {"type": "text", "text": "compare"}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "ls"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": [
                    {"type": "text", "text": "out"},
                    platform_image("shot.png")
                ]}
            ]}),
        ]);
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            let body = wire_body(kind, &req).unwrap();
            assert_eq!(
                body["messages"][0]["content"],
                json!([
                    {"type": "text", "text": "[image omitted: photo.jpg]"},
                    image("image/jpeg", "/9j/"),
                    {"type": "text", "text": "compare"}
                ])
            );
            assert_eq!(body["messages"][1], req.messages[1]);
            assert_eq!(
                body["messages"][2]["content"][0]["content"],
                json!([
                    {"type": "text", "text": "out"},
                    {"type": "text", "text": "[image omitted: shot.png]"}
                ])
            );
            let text = body.to_string();
            assert!(!text.contains(PLATFORM_IMAGE_BLOCK), "{text}");
            assert!(!text.contains("sha256"), "{text}");
        }
    }

    #[test]
    fn platform_image_without_name_uses_generic_placeholder() {
        let req = MessagesRequest::new("claude-opus-5-5").messages(vec![json!({
            "role": "user",
            "content": [{"type": PLATFORM_IMAGE_BLOCK, "sha256": "00", "media_type": "image/png"}]
        })]);
        let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([{"type": "text", "text": "[image omitted: image]"}])
        );
    }

    #[test]
    fn image_request_serialization_is_byte_stable() {
        let req = MessagesRequest::new("claude-sonnet-5").messages(vec![
            json!({"role": "user", "content": [
                platform_image("a.jpg"),
                image("image/jpeg", "/9j/4AAQSkZJRg"),
                {"type": "text", "text": "hi"}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "openai_reasoning", "item": {"type": "reasoning", "id": "rs_1"}},
                {"type": "text", "text": "ok"}
            ]}),
        ]);
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            let a = serde_json::to_vec(&wire_body(kind, &req).unwrap()).unwrap();
            let b = serde_json::to_vec(&wire_body(kind, &req).unwrap()).unwrap();
            assert_eq!(a, b);
        }
    }

    fn editing() -> ContextEditing {
        ContextEditing {
            trigger_input_tokens: 60_000,
            keep_tool_uses: 5,
            clear_at_least_input_tokens: 20_000,
            clear_tool_inputs: true,
            keep_thinking_turns: Some(2),
        }
    }

    #[test]
    fn context_editing_keeps_all_thinking_by_default() {
        let all = ContextEditing {
            keep_thinking_turns: None,
            ..editing()
        };
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            let req = MessagesRequest::new("claude-opus-5-5")
                .messages(vec![json!({"role": "user", "content": "hi"})])
                .context_editing(all);
            let body = wire_body(kind, &req).unwrap();
            let edits = &body["context_management"]["edits"];
            assert_eq!(
                edits[0],
                json!({"type": "clear_thinking_20251015", "keep": "all"})
            );
            assert_eq!(edits[1]["type"], "clear_tool_uses_20250919");
            assert_eq!(edits.as_array().unwrap().len(), 2);
        }
    }

    #[test]
    fn context_editing_none_leaves_body_unchanged() {
        let req = MessagesRequest::new("claude-opus-5-5")
            .messages(vec![json!({"role": "user", "content": "hi"})]);
        let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
        assert!(body.get("context_management").is_none());
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            r#"{"cache_control":{"type":"ephemeral"},"max_tokens":64000,"messages":[{"content":"hi","role":"user"}],"model":"claude-opus-5-5","stream":true,"thinking":{"type":"adaptive"}}"#
        );
    }

    #[test]
    fn context_editing_body_lists_thinking_edit_first() {
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            let req = MessagesRequest::new("claude-opus-5-5")
                .messages(vec![json!({"role": "user", "content": "hi"})])
                .context_editing(editing());
            let body = wire_body(kind, &req).unwrap();
            assert_eq!(
                body["context_management"],
                json!({"edits": [
                    {"type": "clear_thinking_20251015",
                     "keep": {"type": "thinking_turns", "value": 2}},
                    {"type": "clear_tool_uses_20250919",
                     "trigger": {"type": "input_tokens", "value": 60000},
                     "keep": {"type": "tool_uses", "value": 5},
                     "clear_at_least": {"type": "input_tokens", "value": 20000},
                     "clear_tool_inputs": true}
                ]})
            );
            // Everything else is unchanged.
            let mut without = body.clone();
            without
                .as_object_mut()
                .unwrap()
                .remove("context_management");
            let plain = MessagesRequest::new("claude-opus-5-5")
                .messages(vec![json!({"role": "user", "content": "hi"})]);
            assert_eq!(without, wire_body(kind, &plain).unwrap());
        }
    }

    #[test]
    fn context_editing_serialization_is_deterministic() {
        let req = MessagesRequest::new("claude-opus-5-5")
            .messages(vec![json!({"role": "user", "content": "hi"})])
            .context_editing(editing());
        let a = serde_json::to_vec(&wire_body(ProviderKind::Anthropic, &req).unwrap()).unwrap();
        let b = serde_json::to_vec(&wire_body(ProviderKind::Anthropic, &req).unwrap()).unwrap();
        assert_eq!(a, b);
    }

    fn compaction_block() -> Value {
        json!({"type": "compaction", "content": "summary of earlier turns", "signature": "c2ln"})
    }

    fn compacted_messages() -> Vec<Value> {
        vec![
            json!({"role": "assistant", "content": [compaction_block()]}),
            json!({"role": "user", "content": [{"type": "text", "text": "next"}]}),
        ]
    }

    #[test]
    fn cache_prompt_false_leaves_out_cache_control_only() {
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            let base = MessagesRequest::new("claude-sonnet-5")
                .system(vec![json!({"type": "text", "text": "sys"})])
                .messages(vec![json!({"role": "user", "content": "hi"})]);
            let cached = wire_body(kind, &base).unwrap();
            assert_eq!(cached["cache_control"], json!({"type": "ephemeral"}));
            let off = wire_body(kind, &base.clone().cache_prompt(false)).unwrap();
            assert!(off.get("cache_control").is_none());
            let mut without = cached.clone();
            without.as_object_mut().unwrap().remove("cache_control");
            assert_eq!(off, without, "nothing else changes");
        }
        assert!(MessagesRequest::new("m").cache_prompt, "default on");
    }

    #[test]
    fn compaction_request_body_has_compaction_and_no_context_management() {
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            let req = MessagesRequest::new("claude-sonnet-5")
                .messages(vec![json!({"role": "user", "content": "hi"})])
                .context_editing(editing())
                .compaction(Compaction::new("keep ids"));
            let body = wire_body(kind, &req).unwrap();
            assert_eq!(
                body["compaction"],
                json!({"type": "summarize", "instructions": "keep ids"})
            );
            assert!(body.get("context_management").is_none());
            // No top-level cache_control: the prefix is never read again (D5).
            assert!(body.get("cache_control").is_none());
            // Everything else equals the plain body.
            let mut without = body.clone();
            without.as_object_mut().unwrap().remove("compaction");
            without
                .as_object_mut()
                .unwrap()
                .insert("cache_control".into(), json!({"type": "ephemeral"}));
            let plain = MessagesRequest::new("claude-sonnet-5")
                .messages(vec![json!({"role": "user", "content": "hi"})]);
            assert_eq!(without, wire_body(kind, &plain).unwrap());
        }
    }

    #[test]
    fn compaction_without_instructions_sends_type_only() {
        let req = MessagesRequest::new("claude-sonnet-5")
            .messages(vec![json!({"role": "user", "content": "hi"})])
            .compaction(Compaction::new(""));
        let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
        assert_eq!(body["compaction"], json!({"type": "summarize"}));
    }

    #[test]
    fn compaction_request_bytes_are_deterministic() {
        let req = MessagesRequest::new("claude-sonnet-5")
            .messages(compacted_messages())
            .compaction(Compaction::new("keep ids"));
        let a = serde_json::to_string(&wire_body(ProviderKind::Anthropic, &req).unwrap()).unwrap();
        let b = serde_json::to_string(&wire_body(ProviderKind::Anthropic, &req).unwrap()).unwrap();
        assert_eq!(a, b);
        assert_eq!(
            a,
            r#"{"compaction":{"instructions":"keep ids","type":"summarize"},"max_tokens":64000,"messages":[{"content":[{"content":"summary of earlier turns","signature":"c2ln","type":"compaction"}],"role":"assistant"},{"content":[{"text":"next","type":"text"}],"role":"user"}],"model":"claude-sonnet-5","stream":true,"thinking":{"type":"adaptive"}}"#
        );
    }

    #[test]
    fn compaction_block_passes_through_with_context_management() {
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            let req = MessagesRequest::new("claude-sonnet-5")
                .messages(compacted_messages())
                .context_editing(editing());
            let body = wire_body(kind, &req).unwrap();
            assert_eq!(body["messages"], Value::Array(compacted_messages()));
            assert!(body.get("context_management").is_some());
            assert!(body.get("compaction").is_none());
        }
    }

    #[test]
    fn compaction_block_survives_rewrite_path() {
        let mut msgs = compacted_messages();
        msgs.push(json!({"role": "assistant", "content": [
            {"type": "openai_reasoning", "item": {"type": "reasoning", "id": "rs_1"}},
            {"type": "text", "text": "ok"}
        ]}));
        let req = MessagesRequest::new("claude-sonnet-5").messages(msgs);
        let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
        assert_eq!(body["messages"][0], compacted_messages()[0]);
        assert_eq!(
            body["messages"][2]["content"],
            json!([{"type": "text", "text": "ok"}])
        );
    }

    #[test]
    fn anthropic_beta_combinations() {
        let plain = MessagesRequest::new("claude-sonnet-5")
            .messages(vec![json!({"role": "user", "content": "hi"})]);
        assert_eq!(plain.anthropic_beta(), None);
        assert!(!plain.carries_compaction_block());
        assert_eq!(
            plain.clone().context_editing(editing()).anthropic_beta(),
            Some(CONTEXT_MANAGEMENT_BETA.to_string())
        );
        // A compaction request never sends context_management.
        assert_eq!(
            plain
                .clone()
                .context_editing(editing())
                .compaction(Compaction::new("x"))
                .anthropic_beta(),
            Some(COMPACTION_BETA.to_string())
        );
        let carrying = plain.clone().messages(compacted_messages());
        assert!(carrying.carries_compaction_block());
        assert_eq!(carrying.anthropic_beta(), Some(COMPACTION_BETA.to_string()));
        assert_eq!(
            carrying.context_editing(editing()).anthropic_beta(),
            Some("context-management-2025-06-27,compact-2026-09-04".to_string())
        );
    }
}
