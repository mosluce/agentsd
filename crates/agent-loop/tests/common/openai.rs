//! A local fake of the OpenAI Responses API (axum) for loop tests: serves
//! scripted SSE streams / errors on `POST /v1/responses` (and Anthropic
//! Messages streams on `POST /v1/messages`) and records every request. No
//! network access; keys are obviously fake.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use serde_json::{Value, json};

/// A fake platform OpenAI key.
pub const PLATFORM_OPENAI_KEY: &str = "sk-test-FAKE-platform-0123456789abcdef";
/// A fake tenant OpenAI key.
pub const TENANT_OPENAI_KEY: &str = "sk-test-FAKE-tenant-0123456789abcdef";
/// A fake tenant Anthropic key.
pub const TENANT_ANTHROPIC_KEY: &str = "sk-ant-test-FAKE-tenant-0123456789abcdef";

#[derive(Clone, Debug)]
pub struct Scripted {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

/// A request the fake received.
#[derive(Clone, Debug)]
pub struct Received {
    pub path: String,
    pub authorization: Option<String>,
    pub api_key: Option<String>,
    pub body: Value,
}

#[derive(Default)]
struct Inner {
    queue: Mutex<VecDeque<Scripted>>,
    requests: Mutex<Vec<Received>>,
}

/// The fake server; clones share the script and the requests.
#[derive(Clone)]
pub struct FakeOpenAi {
    pub base: String,
    inner: Arc<Inner>,
}

impl FakeOpenAi {
    pub async fn start() -> Self {
        let inner = Arc::new(Inner::default());
        let app = Router::new()
            .route("/v1/responses", post(handle))
            .route("/v1/messages", post(handle))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base: format!("http://{addr}"),
            inner,
        }
    }

    pub fn push(&self, s: Scripted) {
        self.inner.queue.lock().unwrap().push_back(s);
    }

    /// Queues a completed response with `output` items.
    pub fn push_output(&self, output: Vec<Value>) {
        self.push(Scripted {
            status: 200,
            content_type: "text/event-stream",
            body: stream(&output),
        });
    }

    /// Queues an Anthropic Messages stream with one text block.
    pub fn push_anthropic_text(&self, text: &str) {
        let events = [
            json!({"type": "message_start", "message": {"id": "msg_a", "type": "message",
                "role": "assistant", "model": "claude-opus-5-5", "content": [],
                "stop_reason": null, "usage": {"input_tokens": 10, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ];
        let mut body = String::new();
        for e in events {
            body.push_str(&format!(
                "event: {}\ndata: {e}\n\n",
                e["type"].as_str().unwrap()
            ));
        }
        self.push(Scripted {
            status: 200,
            content_type: "text/event-stream",
            body,
        });
    }

    /// Queues a response with one assistant message.
    pub fn push_text(&self, text: &str) {
        self.push_output(vec![message(text)]);
    }

    /// Queues an API error (`{"error": {...}}`).
    pub fn push_error(&self, status: u16, ty: &str, code: &str, message: &str) {
        self.push(Scripted {
            status,
            content_type: "application/json",
            body: json!({"error": {"message": message, "type": ty, "param": null, "code": code}})
                .to_string(),
        });
    }

    pub fn requests(&self) -> Vec<Received> {
        self.inner.requests.lock().unwrap().clone()
    }

    pub fn remaining(&self) -> usize {
        self.inner.queue.lock().unwrap().len()
    }
}

async fn handle(
    State(inner): State<Arc<Inner>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    inner.requests.lock().unwrap().push(Received {
        path: uri.path().to_owned(),
        api_key: headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        authorization: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        body,
    });
    let next = inner.queue.lock().unwrap().pop_front();
    let s = next.unwrap_or(Scripted {
        status: 500,
        content_type: "application/json",
        body: json!({"error": {"message": "fake: nothing scripted", "type": "server_error", "code": null}})
            .to_string(),
    });
    Response::builder()
        .status(StatusCode::from_u16(s.status).unwrap())
        .header("content-type", s.content_type)
        .body(Body::from(s.body))
        .unwrap()
}

/// An assistant message output item.
pub fn message(text: &str) -> Value {
    json!({"type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
        "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

/// A function call output item.
pub fn function_call(call_id: &str, name: &str, args: Value) -> Value {
    json!({"type": "function_call", "id": format!("fc_{call_id}"), "call_id": call_id,
        "name": name, "arguments": args.to_string(), "status": "completed"})
}

/// A reasoning output item with encrypted content.
pub fn reasoning(encrypted: &str) -> Value {
    json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": encrypted})
}

/// A Responses SSE stream: `response.created`, one `output_item.added` /
/// `.done` pair per item, `response.completed` with usage.
pub fn stream(output: &[Value]) -> String {
    let mut events = vec![json!({"type": "response.created",
        "response": {"id": "resp_1", "model": "gpt-6.1-sol", "status": "in_progress", "output": []}})];
    for (i, item) in output.iter().enumerate() {
        events.push(json!({"type": "response.output_item.added", "output_index": i, "item": item}));
        events.push(json!({"type": "response.output_item.done", "output_index": i, "item": item}));
    }
    events.push(json!({"type": "response.completed", "response": {
        "id": "resp_1", "model": "gpt-6.1-sol", "status": "completed", "output": output,
        "usage": {"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 800},
                  "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 10}}}}));
    let mut s = String::new();
    for e in events {
        s.push_str(&format!(
            "event: {}\ndata: {e}\n\n",
            e["type"].as_str().unwrap()
        ));
    }
    s
}

/// The `input` items of a recorded request.
pub fn input_items(r: &Received) -> Vec<Value> {
    r.body["input"].as_array().cloned().unwrap_or_default()
}

/// `function_call_output` items of a request, as `(call_id, output)`.
pub fn call_outputs(r: &Received) -> Vec<(String, String)> {
    input_items(r)
        .into_iter()
        .filter(|i| i["type"] == "function_call_output")
        .map(|i| {
            (
                i["call_id"].as_str().unwrap_or_default().to_owned(),
                i["output"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}
