//! Blind acceptance tests for the OpenAI provider (tenant-byok-providers).
//!
//! Derived only from the change's specs and design (model-provider
//! "OpenAI provider", "更換模型家族後延續對話", "模型憑證不離開平台",
//! "暫時性錯誤重試", "模型拒答"; usage-metering "OpenAI 的 cache 用量";
//! design D1/D2/D5/D8/D9) and the public Responses API event shapes. A local
//! axum fake (tests/common) serves Responses SSE streams and records the
//! requests. No network access; the key is obviously fake.

mod common;

use std::time::{Duration, Instant};

use agents_model::{
    MessagesRequest, ModelProvider, OPENAI_REASONING_BLOCK, OpenAiProvider, ProviderError,
    ProviderKind, RetryPolicy, StopReason, Usage, resolve_model, wire_body,
};
use common::{MockResponse, MockServer};
use serde_json::{Value, json};

const KEY: &str = "sk-test-FAKE-0123456789abcdef";
const MODEL: &str = "gpt-6.1-sol";

// ---------------------------------------------------------------- helpers

fn policy(max_retries: u32) -> RetryPolicy {
    RetryPolicy::deterministic(
        max_retries,
        Duration::from_millis(1),
        Duration::from_millis(5),
    )
}

fn provider(server: &MockServer) -> OpenAiProvider {
    OpenAiProvider::new(KEY.to_string())
        .with_base_url(server.base.clone())
        .with_retry_policy(policy(3))
}

fn base_request() -> MessagesRequest {
    MessagesRequest::new(MODEL)
        .system(vec![
            json!({"type": "text", "text": "You are a helpful agent."}),
        ])
        .messages(vec![json!({"role": "user", "content": "hello"})])
}

fn tools() -> Vec<Value> {
    vec![
        json!({"type": "bash_20250124", "name": "bash"}),
        json!({"type": "text_editor_20250728", "name": "str_replace_based_edit_tool"}),
        json!({
            "name": "create_schedule",
            "description": "Create a scheduled run",
            "input_schema": {
                "type": "object",
                "properties": {
                    "cron": {"type": "string"},
                    "prompt": {"type": "string"},
                    "timezone": {"type": "string"}
                },
                "required": ["cron", "prompt"]
            }
        }),
    ]
}

fn usage_json(input: u64, cached: u64, output: u64) -> Value {
    json!({
        "input_tokens": input,
        "input_tokens_details": {"cached_tokens": cached},
        "output_tokens": output,
        "output_tokens_details": {"reasoning_tokens": 0},
        "total_tokens": input + output
    })
}

fn response_obj(status: &str, output: &[Value], usage: Value, incomplete: Option<&str>) -> Value {
    json!({
        "id": "resp_acc_1",
        "object": "response",
        "created_at": 1_790_000_000,
        "status": status,
        "model": "gpt-6.1-sol-2026-10-01",
        "output": output,
        "incomplete_details": incomplete.map(|r| json!({"reason": r})),
        "error": null,
        "store": false,
        "usage": usage
    })
}

/// Serializes events as `event: <type>\ndata: <json>\n\n`.
fn sse(events: &[Value]) -> String {
    let mut s = String::new();
    for e in events {
        s.push_str(&format!(
            "event: {}\ndata: {}\n\n",
            e["type"].as_str().unwrap(),
            e
        ));
    }
    s
}

/// Builds a realistic Responses stream for the given final output items:
/// created / in_progress, per-item added + deltas + done, then the terminal
/// event (`response.completed` or `response.incomplete`).
fn stream(output: &[Value], usage: Value, incomplete: Option<&str>) -> String {
    let mut seq = 0u64;
    let mut ev = |mut v: Value| {
        v["sequence_number"] = json!(seq);
        seq += 1;
        v
    };
    let mut events = vec![
        ev(json!({"type": "response.created",
            "response": response_obj("in_progress", &[], Value::Null, None)})),
        ev(json!({"type": "response.in_progress",
            "response": response_obj("in_progress", &[], Value::Null, None)})),
    ];
    for (i, item) in output.iter().enumerate() {
        let ty = item["type"].as_str().unwrap();
        let mut added = item.clone();
        match ty {
            "message" => {
                added["content"] = json!([]);
                added["status"] = json!("in_progress");
                events.push(ev(json!({"type": "response.output_item.added",
                    "output_index": i, "item": added})));
                for (ci, part) in item["content"].as_array().unwrap().iter().enumerate() {
                    let pty = part["type"].as_str().unwrap();
                    let empty = if pty == "refusal" {
                        json!({"type": "refusal", "refusal": ""})
                    } else {
                        json!({"type": "output_text", "text": "", "annotations": []})
                    };
                    events.push(ev(json!({"type": "response.content_part.added",
                        "item_id": item["id"], "output_index": i, "content_index": ci,
                        "part": empty})));
                    if pty == "refusal" {
                        let t = part["refusal"].as_str().unwrap();
                        events.push(ev(json!({"type": "response.refusal.delta",
                            "item_id": item["id"], "output_index": i, "content_index": ci,
                            "delta": t})));
                        events.push(ev(json!({"type": "response.refusal.done",
                            "item_id": item["id"], "output_index": i, "content_index": ci,
                            "refusal": t})));
                    } else {
                        let t = part["text"].as_str().unwrap();
                        let mid = t
                            .char_indices()
                            .nth(t.chars().count() / 2)
                            .map_or(0, |x| x.0);
                        for d in [&t[..mid], &t[mid..]] {
                            events.push(ev(json!({"type": "response.output_text.delta",
                                "item_id": item["id"], "output_index": i,
                                "content_index": ci, "delta": d, "logprobs": []})));
                        }
                        events.push(ev(json!({"type": "response.output_text.done",
                            "item_id": item["id"], "output_index": i, "content_index": ci,
                            "text": t, "logprobs": []})));
                    }
                    events.push(ev(json!({"type": "response.content_part.done",
                        "item_id": item["id"], "output_index": i, "content_index": ci,
                        "part": part})));
                }
            }
            "function_call" => {
                added["arguments"] = json!("");
                added["status"] = json!("in_progress");
                events.push(ev(json!({"type": "response.output_item.added",
                    "output_index": i, "item": added})));
                let args = item["arguments"].as_str().unwrap();
                let mid = args.len() / 2;
                for d in [&args[..mid], &args[mid..]] {
                    events.push(ev(json!({"type": "response.function_call_arguments.delta",
                        "item_id": item["id"], "output_index": i, "delta": d})));
                }
                events.push(ev(json!({"type": "response.function_call_arguments.done",
                    "item_id": item["id"], "output_index": i, "arguments": args})));
            }
            _ => {
                events.push(ev(json!({"type": "response.output_item.added",
                    "output_index": i, "item": added})));
            }
        }
        events.push(ev(json!({"type": "response.output_item.done",
            "output_index": i, "item": item})));
    }
    match incomplete {
        None => events.push(ev(json!({"type": "response.completed",
            "response": response_obj("completed", output, usage, None)}))),
        Some(reason) => events.push(ev(json!({"type": "response.incomplete",
            "response": response_obj("incomplete", output, usage, Some(reason))}))),
    }
    sse(&events)
}

fn msg_item(text: &str) -> Value {
    json!({"type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
        "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

fn refusal_item(text: &str) -> Value {
    json!({"type": "message", "id": "msg_r", "status": "completed", "role": "assistant",
        "content": [{"type": "refusal", "refusal": text}]})
}

fn call_item(id: &str, call_id: &str, name: &str, args: Value) -> Value {
    json!({"type": "function_call", "id": id, "call_id": call_id, "name": name,
        "arguments": args.to_string(), "status": "completed"})
}

fn reasoning_item(enc: &str) -> Value {
    json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": enc})
}

fn openai_error(status: u16, ty: &str, code: &str, message: &str) -> MockResponse {
    MockResponse {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: json!({"error": {"message": message, "type": ty, "param": null, "code": code}})
            .to_string(),
    }
}

fn input_items(body: &Value) -> Vec<Value> {
    body["input"].as_array().expect("input is an array").clone()
}

fn items_of<'a>(items: &'a [Value], ty: &str) -> Vec<&'a Value> {
    items
        .iter()
        .filter(|i| i["type"].as_str() == Some(ty))
        .collect()
}

fn assert_no_key<T: std::fmt::Debug + std::fmt::Display>(e: &T) {
    let d = format!("{e}");
    let g = format!("{e:?}");
    assert!(!d.contains(KEY), "key leaked into Display: {d}");
    assert!(!g.contains(KEY), "key leaked into Debug: {g}");
    assert!(
        !d.contains("0123456789abcdef"),
        "key fragment in Display: {d}"
    );
}

// ------------------------------------------------------------ request shape

/// OpenAI provider: full conversation sent each call, no provider state.
#[tokio::test]
async fn request_body_shape() {
    let server = MockServer::start(vec![MockResponse::sse(stream(
        &[msg_item("hi")],
        usage_json(10, 0, 2),
        None,
    ))])
    .await;
    let p = provider(&server);
    assert_eq!(p.kind(), ProviderKind::OpenAi);
    let req = base_request()
        .tools(tools())
        .effort("high")
        .max_tokens(4096);
    let out = p.create(&req).await;
    out.result.expect("ok");

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/v1/responses");
    assert_eq!(
        r.header("authorization"),
        Some(format!("Bearer {KEY}").as_str())
    );
    let body = r.json();
    assert_eq!(
        body["model"],
        json!(resolve_model(ProviderKind::OpenAi, MODEL).unwrap())
    );
    assert_eq!(body["store"], json!(false));
    assert_eq!(body["stream"], json!(true));
    assert!(body.get("previous_response_id").is_none());
    assert!(
        body["instructions"]
            .as_str()
            .unwrap()
            .contains("You are a helpful agent.")
    );
    assert_eq!(body["reasoning"]["effort"], json!("high"));
    assert_eq!(body["tool_choice"], json!("auto"));
    assert_eq!(body["parallel_tool_calls"], json!(true));
    assert_eq!(body["max_output_tokens"], json!(4096));
    assert!(
        body["include"]
            .as_array()
            .unwrap()
            .contains(&json!("reasoning.encrypted_content"))
    );
    // Anthropic-only fields must not leak into the Responses body.
    for k in [
        "system",
        "messages",
        "max_tokens",
        "thinking",
        "output_config",
    ] {
        assert!(body.get(k).is_none(), "unexpected field {k}");
    }

    let items = input_items(&body);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["role"], "user");
    assert_eq!(
        items[0]["content"],
        json!([{"type": "input_text", "text": "hello"}])
    );
}

/// D2: built-in Anthropic tools become function tools with platform schemas.
#[tokio::test]
async fn tools_become_function_tools() {
    let server = MockServer::start(vec![MockResponse::sse(stream(
        &[msg_item("ok")],
        usage_json(1, 0, 1),
        None,
    ))])
    .await;
    provider(&server)
        .create(&base_request().tools(tools()))
        .await
        .result
        .unwrap();
    let body = server.requests()[0].json();
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    for t in tools {
        assert_eq!(t["type"], "function");
    }
    let by = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap().clone();

    let bash = by("bash");
    let props = &bash["parameters"]["properties"];
    assert!(props.get("command").is_some());
    assert!(props.get("restart").is_some());
    assert!(
        bash["parameters"]["required"]
            .as_array()
            .map(|r| !r.contains(&json!("restart")))
            .unwrap_or(true)
    );

    let ed = by("str_replace_based_edit_tool");
    let p = &ed["parameters"]["properties"];
    for f in [
        "command",
        "path",
        "file_text",
        "old_str",
        "new_str",
        "insert_line",
        "view_range",
    ] {
        assert!(p.get(f).is_some(), "editor schema missing {f}");
    }
    let cmds = p["command"]["enum"].as_array().expect("command enum");
    for c in ["view", "create", "str_replace", "insert"] {
        assert!(cmds.contains(&json!(c)), "editor command enum missing {c}");
    }
    let req = ed["parameters"]["required"].as_array().unwrap();
    assert!(req.contains(&json!("command")) && req.contains(&json!("path")));

    let sched = by("create_schedule");
    assert_eq!(sched["description"], "Create a scheduled run");
    assert_eq!(sched["strict"], json!(false));
    assert_eq!(sched["parameters"], tools_input_schema());
}

fn tools_input_schema() -> Value {
    tools()[2]["input_schema"].clone()
}

/// D2: an unknown Anthropic built-in tool fails before any HTTP request.
#[tokio::test]
async fn unknown_builtin_tool_rejected_before_send() {
    let server = MockServer::start(vec![]).await;
    let out = provider(&server)
        .create(&base_request().tools(vec![
            json!({"type": "computer_20250124", "name": "computer"}),
        ]))
        .await;
    assert!(matches!(out.result, Err(ProviderError::InvalidRequest(_))));
    assert!(server.requests().is_empty());
}

/// Unknown / wrong-family model fails before any HTTP request.
#[tokio::test]
async fn claude_model_rejected_by_openai_provider() {
    let server = MockServer::start(vec![]).await;
    let mut req = base_request();
    req.model = "claude-sonnet-5-5".into();
    let out = provider(&server).create(&req).await;
    assert!(matches!(out.result, Err(ProviderError::InvalidRequest(_))));
    assert!(server.requests().is_empty());
}

// ------------------------------------------------------------- responses

#[tokio::test]
async fn text_reply() {
    let server = MockServer::start(vec![MockResponse::sse(stream(
        &[msg_item("你好，世界")],
        usage_json(12, 0, 4),
        None,
    ))])
    .await;
    let out = provider(&server).create(&base_request()).await;
    let resp = out.result.unwrap();
    assert_eq!(resp.text(), "你好，世界");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);
    assert_eq!(resp.tool_uses().count(), 0);
    assert_eq!(out.attempts, vec![resp.usage]);
}

/// "OpenAI 模型使用工具" + "同一輪多個工具呼叫": two function calls become two
/// tool_use blocks keyed by call_id, stop reason ToolUse.
#[tokio::test]
async fn two_tool_calls_in_one_response() {
    let a1 = json!({"command": "view", "path": "/work/notes.md"});
    let a2 = json!({"command": "ls -la"});
    let server = MockServer::start(vec![MockResponse::sse(stream(
        &[
            reasoning_item("enc-opaque-1"),
            call_item("fc_1", "call_A", "str_replace_based_edit_tool", a1.clone()),
            call_item("fc_2", "call_B", "bash", a2.clone()),
        ],
        usage_json(50, 0, 30),
        None,
    ))])
    .await;
    let resp = provider(&server)
        .create(&base_request().tools(tools()))
        .await
        .result
        .unwrap();
    assert_eq!(resp.stop_reason, StopReason::ToolUse);
    let uses: Vec<&Value> = resp.tool_uses().collect();
    assert_eq!(uses.len(), 2);
    assert_eq!(uses[0]["type"], "tool_use");
    assert_eq!(uses[0]["id"], "call_A");
    assert_eq!(uses[0]["name"], "str_replace_based_edit_tool");
    assert_eq!(uses[0]["input"], a1);
    assert_eq!(uses[1]["id"], "call_B");
    assert_eq!(uses[1]["name"], "bash");
    assert_eq!(uses[1]["input"], a2);
    // D1: reasoning item kept as an openai_reasoning block.
    let r: Vec<&Value> = resp
        .content
        .iter()
        .filter(|b| b["type"] == OPENAI_REASONING_BLOCK)
        .collect();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["item"]["encrypted_content"], "enc-opaque-1");
}

/// tool_use / tool_result round trip: function_call + function_call_output
/// with matching call_id; both results of one turn sent together.
#[tokio::test]
async fn tool_round_trip_with_two_results() {
    let server = MockServer::start(vec![MockResponse::sse(stream(
        &[msg_item("Summary done")],
        usage_json(80, 0, 5),
        None,
    ))])
    .await;
    let history = vec![
        json!({"role": "user", "content": "read notes and list files"}),
        json!({"role": "assistant", "content": [
            {"type": "text", "text": "Sure."},
            {"type": "tool_use", "id": "call_A", "name": "str_replace_based_edit_tool",
             "input": {"command": "view", "path": "/work/notes.md"}},
            {"type": "tool_use", "id": "call_B", "name": "bash", "input": {"command": "ls"}}
        ]}),
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_A",
             "content": [{"type": "text", "text": "notes body"}]},
            {"type": "tool_result", "tool_use_id": "call_B", "content": "no such dir",
             "is_error": true}
        ]}),
    ];
    let resp = provider(&server)
        .create(&base_request().messages(history).tools(tools()))
        .await
        .result
        .unwrap();
    assert_eq!(resp.text(), "Summary done");

    let items = input_items(&server.requests()[0].json());
    let calls = items_of(&items, "function_call");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["call_id"], "call_A");
    assert_eq!(calls[0]["name"], "str_replace_based_edit_tool");
    let args: Value = serde_json::from_str(calls[0]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args, json!({"command": "view", "path": "/work/notes.md"}));
    assert_eq!(calls[1]["call_id"], "call_B");
    let outs = items_of(&items, "function_call_output");
    assert_eq!(outs.len(), 2);
    assert_eq!(outs[0]["call_id"], "call_A");
    assert!(outs[0]["output"].as_str().unwrap().contains("notes body"));
    assert_eq!(outs[1]["call_id"], "call_B");
    let o2 = outs[1]["output"].as_str().unwrap();
    assert!(o2.starts_with("Error: "), "is_error prefix: {o2}");
    assert!(o2.contains("no such dir"));

    // Order: user, assistant text, call A, call B, output A, output B.
    let pos = |pred: &dyn Fn(&Value) -> bool| items.iter().position(pred).unwrap();
    let p_call_b = pos(&|i| i["type"] == "function_call" && i["call_id"] == "call_B");
    let p_out_a = pos(&|i| i["type"] == "function_call_output" && i["call_id"] == "call_A");
    assert!(p_call_b < p_out_a);
    // Assistant text is sent back as an assistant message. Design D1 names
    // `[{"type":"output_text"}]` content; the Responses API also accepts the
    // plain-string "easy input" form, so either is accepted here.
    let asst = items
        .iter()
        .find(|i| i["role"] == "assistant")
        .expect("assistant message");
    let text = match &asst["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            assert_eq!(parts[0]["type"], "output_text");
            parts[0]["text"].as_str().unwrap().to_string()
        }
        other => panic!("unexpected assistant content {other}"),
    };
    assert_eq!(text, "Sure.");
}

/// "OpenAI 拒答" / "模型拒答": refusal content → StopReason::Refusal, even when
/// a function call is present in the same response.
#[tokio::test]
async fn refusal_maps_to_refusal() {
    let server = MockServer::start(vec![
        MockResponse::sse(stream(
            &[refusal_item("I can't help with that.")],
            usage_json(10, 0, 3),
            None,
        )),
        MockResponse::sse(stream(
            &[
                refusal_item("No."),
                call_item("fc_9", "call_Z", "bash", json!({"command": "rm -rf /"})),
            ],
            usage_json(10, 0, 3),
            None,
        )),
    ])
    .await;
    let p = provider(&server);
    let r1 = p.create(&base_request()).await.result.unwrap();
    assert_eq!(r1.stop_reason, StopReason::Refusal);
    let r2 = p
        .create(&base_request().tools(tools()))
        .await
        .result
        .unwrap();
    assert_eq!(r2.stop_reason, StopReason::Refusal);
}

/// "OpenAI 回應被截斷": incomplete / max_output_tokens → MaxTokens even with
/// a (partial) function call.
#[tokio::test]
async fn incomplete_max_output_tokens_maps_to_max_tokens() {
    let partial = json!({"type": "function_call", "id": "fc_p", "call_id": "call_P",
        "name": "bash", "arguments": "{\"command\": \"ec", "status": "incomplete"});
    let server = MockServer::start(vec![MockResponse::sse(stream(
        &[msg_item("partial"), partial],
        usage_json(10, 0, 100),
        Some("max_output_tokens"),
    ))])
    .await;
    let resp = provider(&server)
        .create(&base_request().tools(tools()))
        .await
        .result
        .unwrap();
    assert_eq!(resp.stop_reason, StopReason::MaxTokens);
}

/// usage-metering "OpenAI 的 cache 用量" (D8).
#[tokio::test]
async fn usage_cache_conversion() {
    let server = MockServer::start(vec![MockResponse::sse(stream(
        &[msg_item("x")],
        usage_json(1000, 800, 120),
        None,
    ))])
    .await;
    let out = provider(&server).create(&base_request()).await;
    let resp = out.result.unwrap();
    let want = Usage {
        input_tokens: 200,
        output_tokens: 120,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 800,
    };
    assert_eq!(resp.usage, want);
    assert_eq!(out.attempts, vec![want]);
}

// ---------------------------------------------------------------- retries

/// "OpenAI 速率限制" / "速率限制後成功": honors retry-after, then succeeds.
#[tokio::test]
async fn rate_limit_with_retry_after_then_success() {
    let server = MockServer::start(vec![
        openai_error(
            429,
            "requests",
            "rate_limit_exceeded",
            "Rate limit reached for requests",
        )
        .header("retry-after", "1"),
        MockResponse::sse(stream(&[msg_item("final")], usage_json(20, 5, 3), None)),
    ])
    .await;
    let started = Instant::now();
    let out = provider(&server).create(&base_request()).await;
    let elapsed = started.elapsed();
    let resp = out.result.unwrap();
    assert_eq!(resp.text(), "final");
    assert_eq!(server.requests().len(), 2);
    assert!(
        elapsed >= Duration::from_millis(900),
        "retry-after not honored: {elapsed:?}"
    );
    // Every attempt that reported usage is metered; last equals result.
    assert!(!out.attempts.is_empty());
    assert_eq!(*out.attempts.last().unwrap(), resp.usage);
    assert_eq!(resp.usage.input_tokens, 15);
    assert_eq!(resp.usage.cache_read_input_tokens, 5);
}

/// A stream that fails mid-way (response.failed, server_error) after
/// reporting usage is retried and the failed attempt is metered too.
#[tokio::test]
async fn midstream_failure_retried_and_metered() {
    let failed = sse(&[
        json!({"type": "response.created", "sequence_number": 0,
            "response": response_obj("in_progress", &[], Value::Null, None)}),
        json!({"type": "response.failed", "sequence_number": 1,
        "response": {
            "id": "resp_fail", "object": "response", "status": "failed",
            "output": [], "model": "gpt-6.1-sol",
            "error": {"code": "server_error", "message": "The server had an error"},
            "incomplete_details": null,
            "usage": usage_json(40, 0, 7)
        }}),
    ]);
    let server = MockServer::start(vec![
        MockResponse::sse(failed),
        MockResponse::sse(stream(&[msg_item("ok")], usage_json(40, 0, 2), None)),
    ])
    .await;
    let out = provider(&server).create(&base_request()).await;
    let resp = out.result.expect("retried after response.failed");
    assert_eq!(resp.text(), "ok");
    assert_eq!(server.requests().len(), 2);
    assert_eq!(*out.attempts.last().unwrap(), resp.usage);
}

/// "認證失敗不重試"; also the key echoed in the error body is masked
/// ("provider 錯誤內容夾帶 Key").
#[tokio::test]
async fn unauthorized_not_retried_and_key_masked() {
    let server = MockServer::start(vec![openai_error(
        401,
        "invalid_request_error",
        "invalid_api_key",
        &format!("Incorrect API key provided: {KEY}. You can find your API key at ..."),
    )])
    .await;
    let out = provider(&server).create(&base_request()).await;
    assert_eq!(server.requests().len(), 1);
    let err = out.result.unwrap_err();
    assert!(matches!(err, ProviderError::Auth(_)), "{err:?}");
    assert!(!err.is_transient());
    assert_no_key(&err);
}

/// D9: 429 insufficient_quota → QuotaExhausted, not retried.
#[tokio::test]
async fn insufficient_quota_not_retried() {
    let server = MockServer::start(vec![
        openai_error(
            429,
            "insufficient_quota",
            "insufficient_quota",
            "You exceeded your current quota, please check your plan and billing details.",
        )
        .header("retry-after", "0"),
        MockResponse::sse(stream(&[msg_item("never")], usage_json(1, 0, 1), None)),
    ])
    .await;
    let out = provider(&server).create(&base_request()).await;
    assert_eq!(server.requests().len(), 1);
    let err = out.result.unwrap_err();
    assert!(matches!(err, ProviderError::QuotaExhausted(_)), "{err:?}");
}

/// "持續過載": 5xx on every attempt → Transient after max_retries + 1 tries.
#[tokio::test]
async fn server_errors_exhaust_retries() {
    let e = |s| openai_error(s, "server_error", "server_error", "The server had an error");
    let server = MockServer::start(vec![e(500), e(503), e(502), e(500), e(500)]).await;
    let out = provider(&server).create(&base_request()).await;
    let err = out.result.unwrap_err();
    assert!(err.is_transient(), "{err:?}");
    assert_eq!(server.requests().len(), 4);
    assert_no_key(&err);
}

/// "模型憑證不離開平台": the provider's Debug never shows the key.
#[test]
fn provider_debug_redacts_key() {
    let p = OpenAiProvider::new(KEY.to_string());
    let d = format!("{p:?}");
    assert!(!d.contains(KEY), "{d}");
    assert!(!d.contains("0123456789abcdef"), "{d}");
}

/// Streamed `error` event mid-stream with the key in its message: whatever
/// the classification, the key must not appear in the error.
#[tokio::test]
async fn stream_error_event_masks_key() {
    let bad = sse(&[
        json!({"type": "response.created", "sequence_number": 0,
            "response": response_obj("in_progress", &[], Value::Null, None)}),
        json!({"type": "error", "sequence_number": 1, "code": "invalid_api_key",
            "message": format!("bad key {KEY}"), "param": null}),
    ]);
    let server = MockServer::start(vec![MockResponse::sse(bad)]).await;
    let out = OpenAiProvider::new(KEY.to_string())
        .with_base_url(server.base.clone())
        .with_retry_policy(policy(0))
        .create(&base_request())
        .await;
    let err = out.result.unwrap_err();
    assert_no_key(&err);
}

// -------------------------------------------------- cross-family history

fn claude_history_with_thinking() -> Vec<Value> {
    vec![
        json!({"role": "user", "content": "what's in notes.md?"}),
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "SECRET-CHAIN-OF-THOUGHT", "signature": "SIG-claude-xyz"},
            {"type": "redacted_thinking", "data": "REDACTED-BLOB-abc"},
            {"type": "text", "text": "Let me look."},
            {"type": "tool_use", "id": "toolu_01", "name": "str_replace_based_edit_tool",
             "input": {"command": "view", "path": "/work/notes.md"}}
        ]}),
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_01", "content": "buy milk"}
        ]}),
        json!({"role": "assistant", "content": [
            {"type": "text", "text": "It says buy milk."}
        ]}),
        json!({"role": "user", "content": "and then?"}),
    ]
}

/// "從 Claude 換到 OpenAI": thinking blocks dropped, text and tool results kept.
#[tokio::test]
async fn claude_thinking_dropped_when_sending_to_openai() {
    let server = MockServer::start(vec![MockResponse::sse(stream(
        &[msg_item("Nothing else.")],
        usage_json(30, 0, 3),
        None,
    ))])
    .await;
    let resp = provider(&server)
        .create(
            &base_request()
                .messages(claude_history_with_thinking())
                .tools(tools()),
        )
        .await
        .result
        .unwrap();
    assert_eq!(resp.text(), "Nothing else.");
    let r = &server.requests()[0];
    let raw = String::from_utf8_lossy(&r.raw_body);
    for s in [
        "SECRET-CHAIN-OF-THOUGHT",
        "SIG-claude-xyz",
        "REDACTED-BLOB-abc",
        "redacted_thinking",
    ] {
        assert!(!raw.contains(s), "{s} leaked to OpenAI body");
    }
    let items = input_items(&r.json());
    let calls = items_of(&items, "function_call");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["call_id"], "toolu_01");
    let outs = items_of(&items, "function_call_output");
    assert_eq!(outs.len(), 1);
    assert_eq!(outs[0]["call_id"], "toolu_01");
    assert!(outs[0]["output"].as_str().unwrap().contains("buy milk"));
    assert!(raw.contains("Let me look."));
    assert!(raw.contains("It says buy milk."));
    assert!(raw.contains("and then?"));
}

fn openai_history_with_reasoning() -> (Vec<Value>, Value) {
    let item = reasoning_item("gAAAA-enc-round-trip");
    let history = vec![
        json!({"role": "user", "content": "list files"}),
        json!({"role": "assistant", "content": [
            {"type": OPENAI_REASONING_BLOCK, "item": item.clone()},
            {"type": "tool_use", "id": "call_X", "name": "bash", "input": {"command": "ls"}}
        ]}),
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_X", "content": "a.txt"}
        ]}),
        json!({"role": "assistant", "content": [
            {"type": OPENAI_REASONING_BLOCK, "item": reasoning_item("gAAAA-second")}
        ]}),
        json!({"role": "user", "content": "thanks"}),
    ];
    (history, item)
}

/// D1/D5: openai_reasoning blocks are restored unchanged as input items.
#[tokio::test]
async fn openai_reasoning_round_trips_to_openai() {
    let server = MockServer::start(vec![MockResponse::sse(stream(
        &[msg_item("welcome")],
        usage_json(30, 0, 3),
        None,
    ))])
    .await;
    let (history, item) = openai_history_with_reasoning();
    provider(&server)
        .create(&base_request().messages(history).tools(tools()))
        .await
        .result
        .unwrap();
    let items = input_items(&server.requests()[0].json());
    let reasoning = items_of(&items, "reasoning");
    assert_eq!(reasoning.len(), 2);
    assert_eq!(*reasoning[0], item);
    assert_eq!(reasoning[1]["encrypted_content"], "gAAAA-second");
    assert!(items_of(&items, OPENAI_REASONING_BLOCK).is_empty());
    // reasoning precedes its function_call.
    let pr = items.iter().position(|i| *i == item).unwrap();
    let pc = items
        .iter()
        .position(|i| i["type"] == "function_call")
        .unwrap();
    assert!(pr < pc);
}

/// D5: wire_body for Claude providers drops openai_reasoning blocks (and the
/// empty assistant message left behind) while keeping roles alternating.
#[test]
fn wire_body_drops_openai_reasoning_for_claude() {
    let (history, _) = openai_history_with_reasoning();
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let req = MessagesRequest::new("claude-sonnet-5-5")
            .messages(history.clone())
            .tools(tools());
        let body = wire_body(kind, &req).expect("wire body");
        let s = body.to_string();
        assert!(!s.contains(OPENAI_REASONING_BLOCK), "{kind:?}: {s}");
        assert!(!s.contains("gAAAA-"), "{kind:?}: {s}");
        let msgs = body["messages"].as_array().unwrap();
        // tool_use and tool_result preserved.
        assert!(s.contains("\"tool_use\"") && s.contains("call_X"));
        assert!(s.contains("\"tool_result\""));
        for m in msgs {
            let c = &m["content"];
            assert!(
                c.is_string() || c.as_array().is_some_and(|a| !a.is_empty()),
                "{kind:?}: empty message {m}"
            );
        }
        for w in msgs.windows(2) {
            assert_ne!(w[0]["role"], w[1]["role"], "{kind:?}: roles must alternate");
        }
        assert_eq!(msgs.first().unwrap()["role"], "user");
        assert_eq!(msgs.last().unwrap()["role"], "user");
    }
}

/// D5: thinking blocks are kept for Claude (unchanged behavior).
#[test]
fn wire_body_keeps_thinking_for_claude() {
    let req = MessagesRequest::new("claude-sonnet-5-5").messages(claude_history_with_thinking());
    let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
    assert!(body.to_string().contains("SIG-claude-xyz"));
}
