//! Helpers shared by the black-box acceptance tests.
#![allow(dead_code)]

use std::time::Duration;

use agents_model::{MessagesRequest, RetryPolicy};
use serde_json::{Value, json};

/// Builds an SSE body from stream events (`event:` taken from `type`).
pub fn sse(events: &[Value]) -> String {
    let mut out = String::new();
    for e in events {
        out.push_str(&format!(
            "event: {}\ndata: {}\n\n",
            e["type"].as_str().unwrap_or("unknown"),
            e
        ));
    }
    out
}

pub fn message_start(id: &str, model: &str, usage: Value) -> Value {
    json!({"type":"message_start","message":{
        "id": id, "type":"message", "role":"assistant", "model": model,
        "content": [], "stop_reason": null, "stop_sequence": null, "usage": usage
    }})
}

pub fn text_block(index: u64, text: &str) -> Vec<Value> {
    vec![
        json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":index}),
    ]
}

pub fn message_end(stop_reason: &str, usage: Value) -> Vec<Value> {
    vec![
        json!({"type":"message_delta","delta":{"stop_reason":stop_reason,"stop_sequence":null},"usage":usage}),
        json!({"type":"message_stop"}),
    ]
}

/// A complete, successful text response.
pub fn ok_text(text: &str, input: u64, output: u64) -> String {
    let mut ev = vec![message_start(
        "msg_ok",
        "claude-opus-5-5",
        json!({"input_tokens": input, "output_tokens": 1}),
    )];
    ev.extend(text_block(0, text));
    ev.extend(message_end("end_turn", json!({"output_tokens": output})));
    sse(&ev)
}

/// A stream that reports usage and then breaks with an SSE error event.
pub fn midstream_error(error_type: &str, message: &str, input: u64) -> String {
    let mut ev = vec![message_start(
        "msg_err",
        "claude-opus-5-5",
        json!({"input_tokens": input, "output_tokens": 1}),
    )];
    ev.push(
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
    );
    ev.push(
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Par"}}),
    );
    ev.push(json!({"type":"error","error":{"type":error_type,"message":message}}));
    sse(&ev)
}

pub fn fast_policy(max_retries: u32) -> RetryPolicy {
    RetryPolicy::deterministic(
        max_retries,
        Duration::from_millis(1),
        Duration::from_millis(5),
    )
}

pub fn request() -> MessagesRequest {
    MessagesRequest::new("claude-opus-5-5").messages(vec![json!({"role": "user", "content": "hi"})])
}
