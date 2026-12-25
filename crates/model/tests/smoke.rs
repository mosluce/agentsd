//! Smoke tests against the real providers (task 3.6). Ignored by default;
//! they spend real money. See docs/model-provider.md for how to run them.
//!
//! - Anthropic API: `ANTHROPIC_API_KEY`
//! - Bedrock: `AGENTS_TEST_BEDROCK_REGION` plus AWS credentials from the
//!   standard chain, or `AWS_BEARER_TOKEN_BEDROCK`
//! - Optional `AGENTS_TEST_MODEL` (default `claude-haiku-5-5`)

use agents_model::{
    AnthropicProvider, BedrockProvider, MessagesRequest, ModelProvider, StopReason,
};
use serde_json::{Value, json};

fn model() -> String {
    std::env::var("AGENTS_TEST_MODEL").unwrap_or_else(|_| "claude-haiku-5-5".into())
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

async fn plain_text_turn(p: &dyn ModelProvider) {
    let req = MessagesRequest::new(model())
        .max_tokens(2000)
        .effort("low")
        .messages(vec![json!({
            "role": "user",
            "content": "Reply with exactly the word: pong"
        })]);
    let out = p.create(&req).await;
    let resp = out.result.expect("plain text turn failed");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);
    assert!(
        resp.text().to_lowercase().contains("pong"),
        "unexpected reply: {}",
        resp.text()
    );
    assert!(resp.usage.input_tokens > 0 && resp.usage.output_tokens > 0);
    assert!(!out.attempts.is_empty());
    eprintln!(
        "[{}] plain text ok: {:?} usage={:?}",
        p.kind().as_str(),
        resp.text(),
        resp.usage
    );
}

async fn tool_round_trip(p: &dyn ModelProvider) {
    let tools = vec![json!({
        "name": "get_secret_number",
        "description": "Returns the secret number for a given label.",
        "input_schema": {
            "type": "object",
            "properties": {"label": {"type": "string"}},
            "required": ["label"],
            "additionalProperties": false
        }
    })];
    let mut messages = vec![json!({
        "role": "user",
        "content": "Use the get_secret_number tool with label \"alpha\", then tell me the number."
    })];
    let first = p
        .create(
            &MessagesRequest::new(model())
                .max_tokens(4000)
                .effort("low")
                .tools(tools.clone())
                .messages(messages.clone()),
        )
        .await
        .result
        .expect("tool request failed");
    assert_eq!(
        first.stop_reason,
        StopReason::ToolUse,
        "{:?}",
        first.content
    );
    let call = first.tool_uses().next().expect("no tool_use block").clone();
    assert_eq!(call["name"], "get_secret_number");
    assert_eq!(call["input"]["label"], "alpha");

    // Append the assistant content unchanged (thinking blocks included) and
    // answer every tool call in one user message.
    messages.push(json!({"role": "assistant", "content": first.content}));
    let results: Vec<Value> = first
        .tool_uses()
        .map(|c| json!({"type": "tool_result", "tool_use_id": c["id"], "content": "73519"}))
        .collect();
    messages.push(json!({"role": "user", "content": results}));

    let second = p
        .create(
            &MessagesRequest::new(model())
                .max_tokens(4000)
                .effort("low")
                .tools(tools)
                .messages(messages),
        )
        .await
        .result
        .expect("tool result request failed");
    assert_eq!(second.stop_reason, StopReason::EndTurn);
    assert!(second.text().contains("73519"), "reply: {}", second.text());
    eprintln!(
        "[{}] tool round trip ok: {:?}",
        p.kind().as_str(),
        second.text()
    );
}

#[tokio::test]
#[ignore = "calls the real Anthropic API; needs ANTHROPIC_API_KEY"]
async fn anthropic_smoke() {
    let Some(key) = env("ANTHROPIC_API_KEY") else {
        eprintln!("ANTHROPIC_API_KEY not set; skipping");
        return;
    };
    let p = AnthropicProvider::new(key);
    plain_text_turn(&p).await;
    tool_round_trip(&p).await;
}

#[tokio::test]
#[ignore = "calls real Claude in Amazon Bedrock; needs AGENTS_TEST_BEDROCK_REGION and AWS credentials"]
async fn bedrock_smoke() {
    let Some(region) = env("AGENTS_TEST_BEDROCK_REGION") else {
        eprintln!("AGENTS_TEST_BEDROCK_REGION not set; skipping");
        return;
    };
    let p = match env("AWS_BEARER_TOKEN_BEDROCK") {
        Some(token) => BedrockProvider::bearer(region, token),
        None => BedrockProvider::sigv4_from_env(region)
            .await
            .expect("AWS credentials provider"),
    };
    p.check_credentials().await.expect("AWS credentials");
    plain_text_turn(&p).await;
    tool_round_trip(&p).await;
}
