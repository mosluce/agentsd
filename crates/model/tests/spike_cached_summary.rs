//! Spike for idle-warm-compaction task 1.1 (design D1): does a summary
//! request built as "last request + its reply + a summary instruction" read
//! the conversation's cached prefix on Bedrock, with adaptive thinking and
//! the platform's context editing on? Ignored by default; it spends real
//! money (a few cents).
//!
//! Run (dev Bedrock, AWS default profile):
//!   AGENTS_TEST_BEDROCK_REGION=us-east-1 AGENTS_TEST_MODEL=claude-sonnet-5 \
//!   cargo test -p agents-model --test spike_cached_summary -- --ignored --nocapture

use agents_model::{
    BedrockProvider, ContextEditing, MessagesRequest, ModelProvider, StopReason, Usage,
};
use serde_json::{Value, json};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The platform's context editing defaults (core config defaults): all
/// thinking blocks kept (`keep: "all"`, idle-warm-compaction D7).
fn editing() -> ContextEditing {
    ContextEditing {
        trigger_input_tokens: 60_000,
        keep_tool_uses: 5,
        clear_at_least_input_tokens: 20_000,
        clear_tool_inputs: true,
        keep_thinking_turns: None,
    }
}

/// A deterministic document of roughly `lines * 12` tokens.
fn document(id: u32, lines: u32) -> String {
    (1..=lines)
        .map(|i| {
            format!(
                "Doc {id} line {i}: warehouse {} holds {} units of part P-{}-{} at cost {} TWD.\n",
                i % 17,
                (i * 37 + id) % 1000,
                id,
                i,
                (i * 113 + id * 7) % 5000
            )
        })
        .collect()
}

fn system() -> Vec<Value> {
    let mut text = String::from(
        "You are an operations assistant for a small trading company. Answer in Traditional Chinese. \
         Use the read_doc tool to read documents before answering questions about them.\n",
    );
    for i in 0..120 {
        text.push_str(&format!(
            "Policy {i}: when reporting stock, always quote the part number and the warehouse; \
             round costs to the nearest 10 TWD; never invent numbers.\n"
        ));
    }
    vec![json!({"type": "text", "text": text})]
}

fn tools() -> Vec<Value> {
    vec![json!({
        "name": "read_doc",
        "description": "Returns the full text of an internal document by its numeric id.",
        "input_schema": {
            "type": "object",
            "properties": {"id": {"type": "integer"}},
            "required": ["id"],
            "additionalProperties": false
        }
    })]
}

fn request(model: &str, messages: &[Value]) -> MessagesRequest {
    MessagesRequest::new(model.to_owned())
        .system(system())
        .tools(tools())
        .messages(messages.to_vec())
        .max_tokens(16_000)
        .effort("medium")
        .context_editing(editing())
}

fn prompt(u: &Usage) -> u64 {
    u.input_tokens + u.cache_read_input_tokens + u.cache_creation_input_tokens
}

fn show(label: &str, u: &Usage) {
    let p = prompt(u);
    eprintln!(
        "{label:<28} prompt={p:>6} input={:>6} cache_write={:>6} cache_read={:>6} read%={:>5.1} out={}",
        u.input_tokens,
        u.cache_creation_input_tokens,
        u.cache_read_input_tokens,
        100.0 * u.cache_read_input_tokens as f64 / p.max(1) as f64,
        u.output_tokens
    );
}

/// The summary instruction appended as a final user message (design D1).
const SUMMARY_INSTRUCTION: &str = "[平台指示] 請把到目前為止的對話整理成一份精簡摘要，之後會取代較早的訊息；\
     最近一次的使用者請求與你的處理會原樣保留，請著重在較早的部分。保留使用者的偏好、已做的決定、\
     尚未完成的事項，最後附上識別碼清單。目標約 2,000 token。不要呼叫任何工具，只輸出摘要。";

#[tokio::test]
#[ignore = "calls real Claude in Amazon Bedrock; needs AGENTS_TEST_BEDROCK_REGION and AWS credentials"]
async fn summary_request_reads_the_conversation_cache() {
    let Some(region) = env("AGENTS_TEST_BEDROCK_REGION") else {
        eprintln!("AGENTS_TEST_BEDROCK_REGION not set; skipping");
        return;
    };
    let model = env("AGENTS_TEST_MODEL").unwrap_or_else(|| "claude-sonnet-5".into());
    let p = BedrockProvider::sigv4_from_env(region)
        .await
        .expect("AWS credentials provider");

    // Three runs, each: a question, a read_doc call, a final answer.
    let mut messages: Vec<Value> = Vec::new();
    let mut last: Option<(MessagesRequest, Vec<Value>)> = None;
    for run in 1..=3u32 {
        messages.push(json!({
            "role": "user",
            "content": format!("第 {run} 個問題：請讀文件 {run}，告訴我成本最高的三個零件與其倉庫。")
        }));
        for call in 1..=4 {
            let req = request(&model, &messages);
            let out = p.create(&req).await;
            let resp = out.result.expect("turn failed");
            show(&format!("run {run} call {call}"), &resp.usage);
            messages.push(json!({"role": "assistant", "content": resp.content}));
            if resp.stop_reason == StopReason::ToolUse {
                let results: Vec<Value> = resp
                    .tool_uses()
                    .map(|c| {
                        let id = c["input"]["id"].as_u64().unwrap_or(1) as u32;
                        json!({"type": "tool_result", "tool_use_id": c["id"], "content": document(id, 600)})
                    })
                    .collect();
                messages.push(json!({"role": "user", "content": results}));
                continue;
            }
            last = Some((req, resp.content.clone()));
            break;
        }
    }
    let (last_req, last_reply) = last.expect("no final answer");

    // Control: the same last request again must read (almost) everything.
    let control = p.create(&last_req).await.result.expect("control failed");
    show("control: same request", &control.usage);

    // Summary request: last request + its reply + the instruction.
    let mut summary_messages = last_req.messages.clone();
    summary_messages.push(json!({"role": "assistant", "content": last_reply}));
    summary_messages.push(json!({"role": "user", "content": SUMMARY_INSTRUCTION}));
    let mut summary_req = last_req.clone();
    summary_req.messages = summary_messages;
    let out = p.create(&summary_req).await;
    let summary = out.result.expect("summary request failed");
    show("summary request", &summary.usage);
    eprintln!(
        "summary stop={:?} tool_uses={} chars={}",
        summary.stop_reason,
        summary.tool_uses().count(),
        summary.text().chars().count()
    );

    let read_share =
        summary.usage.cache_read_input_tokens as f64 / prompt(&control.usage).max(1) as f64;
    eprintln!(
        "summary cache_read / control prompt = {:.1}%",
        read_share * 100.0
    );

    // (b) The reply without its thinking blocks.
    let no_thinking: Vec<Value> = last_reply
        .iter()
        .filter(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
        .cloned()
        .collect();
    let mut b_messages = last_req.messages.clone();
    b_messages.push(json!({"role": "assistant", "content": no_thinking}));
    b_messages.push(json!({"role": "user", "content": SUMMARY_INSTRUCTION}));
    let mut b_req = last_req.clone();
    b_req.messages = b_messages;
    let b = p.create(&b_req).await.result.expect("variant b failed");
    show("(b) reply w/o thinking", &b.usage);
    eprintln!(
        "(b) stop={:?} tool_uses={}",
        b.stop_reason,
        b.tool_uses().count()
    );

    // (c) No reply: the instruction is appended to the last user message.
    let mut c_messages = last_req.messages.clone();
    let tail = c_messages.last_mut().expect("messages");
    let mut blocks = match &tail["content"] {
        Value::Array(a) => a.clone(),
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        _ => Vec::new(),
    };
    blocks.push(json!({"type": "text", "text": SUMMARY_INSTRUCTION}));
    tail["content"] = Value::Array(blocks);
    let mut c_req = last_req.clone();
    c_req.messages = c_messages;
    let c = p.create(&c_req).await.result.expect("variant c failed");
    show("(c) instruction in last user", &c.usage);
    eprintln!(
        "(c) stop={:?} tool_uses={} chars={}",
        c.stop_reason,
        c.tool_uses().count(),
        c.text().chars().count()
    );
}
