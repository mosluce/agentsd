//! Acceptance: SSE assembly into a complete MessagesResponse (task 3.3).

mod acceptance_util;
mod common;

use acceptance_util::{fast_policy, message_end, message_start, request, sse, text_block};
use agents_model::sse::{MessageAccumulator, SseDecoder, parse_stream};
use agents_model::{
    AnthropicProvider, MessagesResponse, ModelProvider, ProviderError, StopReason, Usage,
};
use common::{MockResponse, MockServer};
use serde_json::{Value, json};

const KEY: &str = "sk-ant-api03-ACCEPTANCE-sse-0123456789";

async fn via_provider(body: String) -> (Result<MessagesResponse, ProviderError>, Vec<Usage>) {
    let server = MockServer::start(vec![MockResponse::sse(body)]).await;
    let p = AnthropicProvider::new(KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast_policy(0));
    let out = p.create(&request()).await;
    (out.result, out.attempts)
}

/// Feeds `body` to the public decoder one byte at a time.
fn parse_bytewise(body: &[u8]) -> Result<MessagesResponse, ProviderError> {
    let mut dec = SseDecoder::new();
    let mut acc = MessageAccumulator::new();
    for b in body {
        for ev in dec.push(std::slice::from_ref(b)) {
            acc.apply_event(&ev)?;
        }
    }
    if let Some(ev) = dec.finish() {
        acc.apply_event(&ev)?;
    }
    acc.finish()
}

fn complex_stream() -> String {
    let thinking_sig = "EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds+/9b1ZuFbUvq9mXhMw==";
    let mut ev = vec![message_start(
        "msg_complex",
        "claude-opus-5-5",
        json!({"input_tokens": 40, "cache_creation_input_tokens": 7, "cache_read_input_tokens": 900, "output_tokens": 1}),
    )];
    ev.push(json!({"type":"ping"}));
    ev.push(json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}));
    ev.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"多位元組 "}}));
    ev.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"thoughts 🤔"}}));
    ev.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":thinking_sig}}));
    ev.push(json!({"type":"content_block_stop","index":0}));
    ev.extend(text_block(1, "Let me check, 世界."));
    ev.push(json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_A","name":"bash","input":{}}}));
    for frag in [
        "",
        "{\"comm",
        "and\": \"echo \\\"hi\\\" && ",
        "ls\", \"n\": [1, 2",
        ", {\"k\": null}], \"u\": \"\\u00e9\"}",
    ] {
        ev.push(json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":frag}}));
    }
    ev.push(json!({"type":"ping"}));
    ev.push(json!({"type":"content_block_stop","index":2}));
    ev.push(json!({"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_B","name":"noargs","input":{}}}));
    ev.push(json!({"type":"content_block_stop","index":3}));
    ev.extend(message_end("tool_use", json!({"output_tokens": 77})));
    sse(&ev)
}

fn assert_complex(r: &MessagesResponse) {
    assert_eq!(r.id, "msg_complex");
    assert_eq!(r.model, "claude-opus-5-5");
    assert_eq!(r.stop_reason, StopReason::ToolUse);
    assert_eq!(
        r.usage,
        Usage {
            input_tokens: 40,
            output_tokens: 77,
            cache_creation_input_tokens: 7,
            cache_read_input_tokens: 900
        }
    );
    assert_eq!(r.content.len(), 4);
    assert_eq!(
        r.content[0],
        json!({"type":"thinking","thinking":"多位元組 thoughts 🤔","signature":"EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds+/9b1ZuFbUvq9mXhMw=="})
    );
    assert_eq!(
        r.content[1],
        json!({"type":"text","text":"Let me check, 世界."})
    );
    assert_eq!(
        r.content[2],
        json!({"type":"tool_use","id":"toolu_A","name":"bash","input":{
            "command":"echo \"hi\" && ls","n":[1,2,{"k":null}],"u":"é"
        }})
    );
    assert_eq!(
        r.content[3],
        json!({"type":"tool_use","id":"toolu_B","name":"noargs","input":{}})
    );
    assert_eq!(r.text(), "Let me check, 世界.");
    let ids: Vec<&str> = r.tool_uses().map(|b| b["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["toolu_A", "toolu_B"]);
}

#[tokio::test]
async fn complex_stream_through_provider() {
    let (r, attempts) = via_provider(complex_stream()).await;
    let r = r.unwrap();
    assert_complex(&r);
    assert_eq!(attempts, vec![r.usage]);
}

#[test]
fn complex_stream_parsed_whole_and_bytewise_agree() {
    let body = complex_stream();
    assert_complex(&parse_stream(body.as_bytes()).unwrap());
    // Chunk boundaries can fall inside multi-byte UTF-8 characters and
    // inside CRLF; the result must not depend on them.
    assert_complex(&parse_bytewise(body.as_bytes()).unwrap());
    let crlf = body.replace('\n', "\r\n");
    assert_complex(&parse_bytewise(crlf.as_bytes()).unwrap());
}

#[test]
fn data_field_without_space_and_comments_are_accepted() {
    let body = complex_stream().replace("data: ", "data:");
    let body = format!(": keep-alive comment\n\n{body}");
    assert_complex(&parse_stream(body.as_bytes()).unwrap());
}

/// A thinking block taken from the response and sent back in the next
/// request must be byte-for-byte what the provider streamed.
#[tokio::test]
async fn thinking_block_round_trips_into_next_request() {
    let server = MockServer::start(vec![
        MockResponse::sse(complex_stream()),
        MockResponse::sse(acceptance_util::ok_text("done", 1, 1)),
    ])
    .await;
    let p = AnthropicProvider::new(KEY.into()).with_base_url(&server.base);
    let first = p.create(&request()).await.result.unwrap();
    let next = request().messages(vec![
        json!({"role":"user","content":"hi"}),
        json!({"role":"assistant","content":first.content.clone()}),
        json!({"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_A","content":"ok"},
            {"type":"tool_result","tool_use_id":"toolu_B","content":"ok"}
        ]}),
    ]);
    p.create(&next).await.result.unwrap();
    let sent = server.requests()[1].json();
    assert_eq!(sent["messages"][1]["content"], Value::Array(first.content));
    assert_eq!(
        sent["messages"][1]["content"][0]["signature"],
        json!("EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds+/9b1ZuFbUvq9mXhMw==")
    );
}

#[test]
fn unknown_blocks_and_events_are_preserved_or_ignored() {
    let server_block = json!({
        "type":"server_tool_use_future","id":"srv_1","name":"x",
        "meta":{"deep":{"list":[1,"two",null,true,3.5]}},"empty":{}
    });
    let mut ev = vec![message_start(
        "m",
        "claude-opus-5-5",
        json!({"input_tokens":1}),
    )];
    ev.push(json!({"type":"some_future_event","payload":{"a":1}}));
    ev.push(json!({"type":"content_block_start","index":0,"content_block":server_block.clone()}));
    ev.push(json!({"type":"content_block_stop","index":0}));
    ev.extend(message_end("end_turn", json!({"output_tokens":2})));
    let r = parse_stream(sse(&ev).as_bytes()).unwrap();
    assert_eq!(r.content, vec![server_block]);
}

#[test]
fn every_stop_reason_is_mapped() {
    let cases = [
        ("end_turn", StopReason::EndTurn),
        ("tool_use", StopReason::ToolUse),
        ("max_tokens", StopReason::MaxTokens),
        ("refusal", StopReason::Refusal),
        ("pause_turn", StopReason::PauseTurn),
        ("stop_sequence", StopReason::StopSequence),
        (
            "model_context_window_exceeded",
            StopReason::Other("model_context_window_exceeded".into()),
        ),
    ];
    for (raw, expected) in cases {
        let mut ev = vec![message_start(
            "m",
            "claude-opus-5-5",
            json!({"input_tokens":1}),
        )];
        ev.extend(text_block(0, "x"));
        ev.extend(message_end(raw, json!({"output_tokens":1})));
        let r = parse_stream(sse(&ev).as_bytes()).unwrap();
        assert_eq!(r.stop_reason, expected, "{raw}");
    }
}

/// A refusal is a normal response, not an error: the caller needs the
/// response to decide not to run the tool calls in it.
#[tokio::test]
async fn refusal_is_returned_as_response_with_tool_uses_intact() {
    let mut ev = vec![message_start(
        "m",
        "claude-opus-5-5",
        json!({"input_tokens":3}),
    )];
    ev.push(json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"bash","input":{}}}));
    ev.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"rm -rf /\"}"}}));
    ev.push(json!({"type":"content_block_stop","index":0}));
    ev.extend(message_end("refusal", json!({"output_tokens":4})));
    let (r, attempts) = via_provider(sse(&ev)).await;
    let r = r.unwrap();
    assert_eq!(r.stop_reason, StopReason::Refusal);
    assert_eq!(r.tool_uses().count(), 1);
    assert_eq!(attempts.len(), 1);
}

#[test]
fn final_usage_values_win() {
    let mut ev = vec![message_start(
        "m",
        "claude-opus-5-5",
        json!({"input_tokens": 10, "output_tokens": 1, "cache_creation_input_tokens": 5, "cache_read_input_tokens": 6}),
    )];
    ev.extend(text_block(0, "x"));
    ev.extend(message_end(
        "end_turn",
        json!({"input_tokens": 11, "output_tokens": 99, "cache_creation_input_tokens": 50, "cache_read_input_tokens": 60}),
    ));
    let r = parse_stream(sse(&ev).as_bytes()).unwrap();
    assert_eq!(
        r.usage,
        Usage {
            input_tokens: 11,
            output_tokens: 99,
            cache_creation_input_tokens: 50,
            cache_read_input_tokens: 60
        }
    );
}

/// Contract: invalid streamed tool input → block kept, raw text under
/// `input` (the caller reports a tool input error).
#[tokio::test]
async fn invalid_tool_json_keeps_block_with_raw_string() {
    let mut ev = vec![message_start(
        "m",
        "claude-opus-5-5",
        json!({"input_tokens":3}),
    )];
    ev.push(json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"bash","input":{}}}));
    ev.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\": \"ls"}}));
    ev.push(json!({"type":"content_block_stop","index":0}));
    ev.extend(text_block(1, "after"));
    ev.extend(message_end("max_tokens", json!({"output_tokens":4})));
    let (r, _) = via_provider(sse(&ev)).await;
    let r = r.unwrap();
    assert_eq!(r.stop_reason, StopReason::MaxTokens);
    assert_eq!(r.content[0]["id"], json!("t"));
    assert_eq!(r.content[0]["input"], json!("{\"command\": \"ls"));
    assert_eq!(r.content[1]["text"], json!("after"));
}

#[tokio::test]
async fn data_after_message_stop_is_ignored() {
    let mut body = acceptance_util::ok_text("done", 2, 3);
    body.push_str("event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"late\"}}\n\n");
    let (r, attempts) = via_provider(body).await;
    assert_eq!(r.unwrap().text(), "done");
    assert_eq!(attempts.len(), 1);
}

#[tokio::test]
async fn non_sse_success_body_is_an_error_not_a_panic() {
    let server = MockServer::start(vec![MockResponse {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: r#"{"id":"msg","type":"message","content":[]}"#.into(),
    }])
    .await;
    let p = AnthropicProvider::new(KEY.into())
        .with_base_url(&server.base)
        .with_retry_policy(fast_policy(0));
    let out = p.create(&request()).await;
    assert!(out.result.is_err(), "{:?}", out.result);
}

#[tokio::test]
async fn empty_success_body_is_an_error() {
    let (r, attempts) = via_provider(String::new()).await;
    assert!(r.is_err(), "{r:?}");
    assert!(attempts.is_empty());
}

#[tokio::test]
async fn non_retryable_error_event_mid_stream_is_not_transient() {
    let body = acceptance_util::midstream_error("invalid_request_error", "bad thing", 9);
    let (r, attempts) = via_provider(body).await;
    let err = r.unwrap_err();
    assert!(!err.is_transient(), "{err:?}");
    // The attempt reported usage before failing and must still be metered.
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].input_tokens, 9);
}
